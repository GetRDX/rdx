//! One application's window on the `control` signal of a `direct` session
//! (`docs/superpowers/specs/2026-10-17-app-stream-design.md`, "Wire"):
//!
//! - APP_OPEN (viewer to host, kind 0x47): the application the session shows, by bundle
//!   identifier, sent once as the session starts.
//! - APP_WINDOW_SIZE (viewer to host, kind 0x48): the size in points the viewer asks the
//!   window to take.
//! - APP_WINDOW_STATE (host to viewer, kind 0x8b): the window's size in points, its scale, its
//!   title bar, its title and whether it is opening, shown or ended.
//! - APP_ICON (host to viewer, kind 0x8c): one chunk of the application's icon, a square PNG,
//!   sent once the window shows and only to a viewer whose APP_OPEN is of version 2
//!   ([`OPEN_ICON_VERSION`]), which says it reads them. A viewer of version 1 is never sent
//!   one: its session would end on a kind it does not know.
//!
//! All start with `RDXI`, wire version 1 and the kind, then `app_window_version`; integers are
//! big-endian. Only a session that settled the feature `app-window` carries them: the session
//! ends for a kind outside the negotiated features.
//!
//! A version-1 message has exactly its length and zero reserved bytes. A later version may
//! only append bytes and raise `app_window_version`: a receiver reads the version-1 bytes,
//! which keep their rules, and ignores every byte past them. Anything else is [`Malformed`]:
//! a malformed APP_OPEN or APP_WINDOW_SIZE ends the session on the host (`app_window_invalid`),
//! a malformed APP_WINDOW_STATE or APP_ICON on the viewer, and so does a chunk of an icon that
//! does not follow the one before it ([`IconAssembly`]).

use std::time::Duration;

pub const KIND_APP_OPEN: u8 = 0x47;
pub const KIND_APP_WINDOW_SIZE: u8 = 0x48;
pub const KIND_APP_WINDOW_STATE: u8 = 0x8b;
pub const KIND_APP_ICON: u8 = 0x8c;
/// `app_window_version` of the layouts below.
pub const APP_WINDOW_VERSION: u8 = 1;
/// `app_window_version` of the APP_OPEN a viewer that reads APP_ICON sends. Its bytes are
/// version 1's: the version alone says it.
pub const OPEN_ICON_VERSION: u8 = 2;
/// The longest bundle identifier APP_OPEN carries.
pub const MAX_APP_LEN: usize = 255;
/// The longest title APP_WINDOW_STATE carries, in bytes of UTF-8.
pub const MAX_TITLE_LEN: usize = 255;
/// APP_OPEN's bytes before the bundle identifier.
pub const OPEN_HEADER_LEN: usize = 8;
pub const SIZE_LEN: usize = 12;
/// APP_WINDOW_STATE's bytes before the title.
pub const STATE_HEADER_LEN: usize = 20;
/// The longest edge, in points, a size may name.
pub const MAX_POINTS: u16 = 16384;
/// APP_ICON's bytes before its part of the picture.
pub const ICON_HEADER_LEN: usize = 20;
/// The most bytes of the picture one APP_ICON carries; every chunk but the last carries
/// exactly this many.
pub const ICON_CHUNK_BYTES: usize = 12 * 1024;
/// The longest picture an icon may be, in bytes of PNG.
pub const MAX_ICON_BYTES: usize = 48 * 1024;
/// The most chunks one icon takes.
pub const MAX_ICON_CHUNKS: usize = MAX_ICON_BYTES.div_ceil(ICON_CHUNK_BYTES);
/// The longest edge, in pixels, of an icon's picture, which is square.
pub const MAX_ICON_PIXELS: u16 = 256;

/// The host sends APP_WINDOW_STATE at most this often, the newest winning.
pub const STATE_INTERVAL: Duration = Duration::from_millis(250);
/// A size the viewer asks for goes once it held still this long.
pub const SIZE_SETTLE: Duration = Duration::from_millis(300);
/// The viewer asks for a size at most this often, and the host applies one at most this often.
pub const SIZE_INTERVAL: Duration = Duration::from_millis(500);

// Kinds below 0x80 flow from the viewer, kinds from 0x81 from the host; none is a kind of
// another feature's.
const _: () = assert!(KIND_APP_OPEN < 0x80 && KIND_APP_WINDOW_SIZE < 0x80);
const _: () = assert!(KIND_APP_WINDOW_STATE > 0x80);
const _: () = assert!(
    KIND_APP_OPEN == crate::displays::KIND_DISPLAY_READY + 1
        && KIND_APP_WINDOW_STATE == crate::displays::KIND_DISPLAY_STATE + 1
        && KIND_APP_ICON == KIND_APP_WINDOW_STATE + 1
);
// The longest chunk fits in one `control` message (12313 bytes, `rdx_session`'s bound).
const _: () = assert!(ICON_HEADER_LEN + ICON_CHUNK_BYTES <= 12313);
const _: () = assert!(MAX_ICON_CHUNKS == 4);

/// The message is not an app-window message this version accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

/// APP_WINDOW_SIZE: a size in points, each edge 1 to [`MAX_POINTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width_pt: u16,
    pub height_pt: u16,
}

/// Why the window's session ended, byte 8 of a state. A number this version does not know is
/// [`Self::Other`], never an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndReason {
    /// 1: the window was closed.
    WindowClosed,
    /// 2: the application quit.
    AppQuit,
    /// 3: the host could not find or open the application.
    OpenFailed,
    /// 4: the application opened and showed no window in time.
    NoWindow,
    /// 5: the host could not capture the window.
    CaptureFailed,
    /// A number this version does not know, never 0.
    Other(u8),
}

/// What the window is doing, bytes 7 and 8 of a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// 0: the host is opening the application and looking for its window.
    Opening,
    /// 1: the window is shown.
    Shown,
    /// 2: the window's session is over; the host ends the session next.
    Ended(EndReason),
}

/// APP_WINDOW_STATE: the window as the host sees it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub phase: Phase,
    /// The window's size in points: each 1 to [`MAX_POINTS`] while shown, else 0 when unknown.
    pub width_pt: u16,
    pub height_pt: u16,
    /// The host display's pixels per point, in hundredths; 0 when unknown.
    pub scale_percent: u16,
    /// The height of the window's title bar in points; 0 when the host does not know it.
    pub title_bar_pt: u16,
    /// At most [`MAX_TITLE_LEN`] bytes.
    pub title: String,
}

const MAGIC: &[u8; 4] = b"RDXI";
const WIRE_VERSION: u8 = 1;
const HEADER_LEN: usize = 6;
const VERSION_AT: usize = 6;
const APP_LEN_AT: usize = 7;
const PHASE_AT: usize = 7;
const REASON_AT: usize = 8;
const TITLE_LEN_AT: usize = 18;
const ICON_INDEX_AT: usize = 7;
const ICON_COUNT_AT: usize = 8;
const ICON_PART_AT: usize = 16;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn header(kind: u8) -> [u8; HEADER_LEN] {
    [MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], WIRE_VERSION, kind]
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

/// The version-1 bytes of a message of `kind` whose version-1 length is `length`, once its
/// header holds `header_len` bytes: version 1 has exactly that length, a later version at
/// least it, and its tail is ignored.
fn versioned(
    bytes: &[u8],
    kind: u8,
    header_len: usize,
    length: impl Fn(&[u8]) -> usize,
) -> Result<&[u8], Malformed> {
    let prefix = bytes.get(..header_len).ok_or(Malformed)?;
    if prefix[..HEADER_LEN] != header(kind) || prefix[VERSION_AT] == 0 {
        return Err(Malformed);
    }
    let length = length(prefix);
    let is_length_right = match prefix[VERSION_AT] {
        APP_WINDOW_VERSION => bytes.len() == length,
        _ => bytes.len() >= length,
    };
    if is_length_right {
        Ok(&bytes[..length])
    } else {
        Err(Malformed)
    }
}

/// A version-1 header of `kind` and `length` bytes with every other byte zero.
fn blank(kind: u8, length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    bytes[..HEADER_LEN].copy_from_slice(&header(kind));
    bytes[VERSION_AT] = APP_WINDOW_VERSION;
    bytes
}

/// Whether `app` is a bundle identifier this layout carries: 1 to [`MAX_APP_LEN`] bytes of
/// ASCII letters, digits, `-` and `.`, the characters Apple allows in one.
pub fn is_bundle_identifier(app: &str) -> bool {
    (1..=MAX_APP_LEN).contains(&app.len())
        && app
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.')
}

/// APP_OPEN: the application the viewer asks for, and whether the viewer reads APP_ICON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub app: String,
    /// The APP_OPEN was of version [`OPEN_ICON_VERSION`] or later.
    pub reads_icon: bool,
}

/// The bytes of APP_OPEN for `app`, of version [`OPEN_ICON_VERSION`], or [`Malformed`] for a
/// name that is no bundle identifier this layout carries ([`is_bundle_identifier`]).
pub fn encode_open(app: &str) -> Result<Vec<u8>, Malformed> {
    if !is_bundle_identifier(app) {
        return Err(Malformed);
    }
    let mut bytes = blank(KIND_APP_OPEN, OPEN_HEADER_LEN);
    bytes[VERSION_AT] = OPEN_ICON_VERSION;
    bytes[APP_LEN_AT] = u8::try_from(app.len()).map_err(|_| Malformed)?;
    bytes.extend_from_slice(app.as_bytes());
    Ok(bytes)
}

/// An APP_OPEN as received, or [`Malformed`]: a wrong header or length, version 0, or a name
/// that is no bundle identifier ([`is_bundle_identifier`]).
pub fn decode_open(bytes: &[u8]) -> Result<Open, Malformed> {
    let length = |prefix: &[u8]| OPEN_HEADER_LEN + usize::from(prefix[APP_LEN_AT]);
    let bytes = versioned(bytes, KIND_APP_OPEN, OPEN_HEADER_LEN, length)?;
    let reads_icon = bytes[VERSION_AT] >= OPEN_ICON_VERSION;
    let app = std::str::from_utf8(&bytes[OPEN_HEADER_LEN..]).map_err(|_| Malformed)?;
    if !is_bundle_identifier(app) {
        return Err(Malformed);
    }
    Ok(Open {
        app: app.to_owned(),
        reads_icon,
    })
}

fn is_edge(points: u16) -> bool {
    (1..=MAX_POINTS).contains(&points)
}

/// The [`SIZE_LEN`] bytes of APP_WINDOW_SIZE, or [`Malformed`] for an edge outside 1 to
/// [`MAX_POINTS`].
pub fn encode_size(size: Size) -> Result<[u8; SIZE_LEN], Malformed> {
    if !is_edge(size.width_pt) || !is_edge(size.height_pt) {
        return Err(Malformed);
    }
    let mut bytes = [0; SIZE_LEN];
    bytes.copy_from_slice(&blank(KIND_APP_WINDOW_SIZE, SIZE_LEN));
    bytes[8..10].copy_from_slice(&size.width_pt.to_be_bytes());
    bytes[10..12].copy_from_slice(&size.height_pt.to_be_bytes());
    Ok(bytes)
}

/// An APP_WINDOW_SIZE as received, or [`Malformed`]: a wrong header or length, version 0, a
/// reserved byte that is not zero, or an edge outside 1 to [`MAX_POINTS`].
pub fn decode_size(bytes: &[u8]) -> Result<Size, Malformed> {
    let bytes = versioned(bytes, KIND_APP_WINDOW_SIZE, SIZE_LEN, |_| SIZE_LEN)?;
    let size = Size {
        width_pt: u16_at(bytes, 8),
        height_pt: u16_at(bytes, 10),
    };
    if bytes[7] != 0 || !is_edge(size.width_pt) || !is_edge(size.height_pt) {
        return Err(Malformed);
    }
    Ok(size)
}

impl EndReason {
    const KNOWN: [Self; 5] = [
        Self::WindowClosed,
        Self::AppQuit,
        Self::OpenFailed,
        Self::NoWindow,
        Self::CaptureFailed,
    ];

    /// The reason of wire number `number`; None for 0, which is no reason.
    pub fn from_wire(number: u8) -> Option<Self> {
        match number {
            0 => None,
            known @ 1..=5 => Some(Self::KNOWN[usize::from(known - 1)]),
            other => Some(Self::Other(other)),
        }
    }

    /// This reason's wire number.
    pub fn wire(self) -> u8 {
        match self {
            Self::Other(number) => number,
            known => Self::KNOWN
                .iter()
                .position(|reason| *reason == known)
                .and_then(|index| u8::try_from(index + 1).ok())
                .expect("a known reason is in the list"),
        }
    }
}

/// The phase and end reason bytes of `phase`.
fn phase_wire(phase: Phase) -> (u8, u8) {
    match phase {
        Phase::Opening => (0, 0),
        Phase::Shown => (1, 0),
        Phase::Ended(reason) => (2, reason.wire()),
    }
}

fn phase_from_wire(phase: u8, reason: u8) -> Result<Phase, Malformed> {
    match (phase, reason) {
        (0, 0) => Ok(Phase::Opening),
        (1, 0) => Ok(Phase::Shown),
        (2, reason) => EndReason::from_wire(reason)
            .map(Phase::Ended)
            .ok_or(Malformed),
        _ => Err(Malformed),
    }
}

/// Whether `state` keeps the layout's rules: a title of at most [`MAX_TITLE_LEN`] bytes, a
/// shown window of 1 to [`MAX_POINTS`] points each way and any other within that bound or 0,
/// and an end reason that reads back as itself.
fn is_carried(state: &State) -> bool {
    let has_size = is_edge(state.width_pt) && is_edge(state.height_pt);
    let is_size_right = match state.phase {
        Phase::Shown => has_size,
        Phase::Opening | Phase::Ended(_) => {
            state.width_pt <= MAX_POINTS && state.height_pt <= MAX_POINTS
        }
    };
    let (phase, reason) = phase_wire(state.phase);
    state.title.len() <= MAX_TITLE_LEN
        && is_size_right
        && phase_from_wire(phase, reason) == Ok(state.phase)
}

/// The bytes of APP_WINDOW_STATE, or [`Malformed`] for a state the layout cannot carry: a title
/// longer than [`MAX_TITLE_LEN`] bytes ([`fit_title`] cuts one), a shown window without a size,
/// an edge above [`MAX_POINTS`], or an [`EndReason::Other`] of 0 or of a known number.
pub fn encode_state(state: &State) -> Result<Vec<u8>, Malformed> {
    if !is_carried(state) {
        return Err(Malformed);
    }
    let mut bytes = blank(KIND_APP_WINDOW_STATE, STATE_HEADER_LEN);
    (bytes[PHASE_AT], bytes[REASON_AT]) = phase_wire(state.phase);
    bytes[10..12].copy_from_slice(&state.width_pt.to_be_bytes());
    bytes[12..14].copy_from_slice(&state.height_pt.to_be_bytes());
    bytes[14..16].copy_from_slice(&state.scale_percent.to_be_bytes());
    bytes[16..18].copy_from_slice(&state.title_bar_pt.to_be_bytes());
    bytes[TITLE_LEN_AT] = u8::try_from(state.title.len()).map_err(|_| Malformed)?;
    bytes.extend_from_slice(state.title.as_bytes());
    Ok(bytes)
}

/// An APP_WINDOW_STATE as received, or [`Malformed`]: a wrong header or length, version 0, a
/// reserved byte that is not zero, a phase this version does not know, an end reason of 0 or
/// a reason on a window that has not ended, a shown window without a size, an edge above
/// [`MAX_POINTS`], or a title that is not UTF-8. An end reason this version does not know is
/// its [`EndReason::Other`].
pub fn decode_state(bytes: &[u8]) -> Result<State, Malformed> {
    let length = |prefix: &[u8]| STATE_HEADER_LEN + usize::from(prefix[TITLE_LEN_AT]);
    let bytes = versioned(bytes, KIND_APP_WINDOW_STATE, STATE_HEADER_LEN, length)?;
    if bytes[9] != 0 || bytes[19] != 0 {
        return Err(Malformed);
    }
    let title = std::str::from_utf8(&bytes[STATE_HEADER_LEN..]).map_err(|_| Malformed)?;
    let state = State {
        phase: phase_from_wire(bytes[PHASE_AT], bytes[REASON_AT])?,
        width_pt: u16_at(bytes, 10),
        height_pt: u16_at(bytes, 12),
        scale_percent: u16_at(bytes, 14),
        title_bar_pt: u16_at(bytes, 16),
        title: title.to_owned(),
    };
    if !is_carried(&state) {
        return Err(Malformed);
    }
    Ok(state)
}

/// `title` cut to at most [`MAX_TITLE_LEN`] bytes at a character's edge.
pub fn fit_title(title: &str) -> &str {
    let mut end = title.len().min(MAX_TITLE_LEN);
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    &title[..end]
}

/// One APP_ICON as received: its place among the icon's chunks and its part of the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IconChunk<'a> {
    /// From 0, below `count`.
    pub index: u8,
    /// How many chunks the icon takes: 1 to [`MAX_ICON_CHUNKS`], as many as `total` needs.
    pub count: u8,
    /// The picture's length in bytes, 1 to [`MAX_ICON_BYTES`].
    pub total: u32,
    /// The picture's edge in pixels, 1 to [`MAX_ICON_PIXELS`].
    pub edge_px: u16,
    /// This chunk's part: [`ICON_CHUNK_BYTES`], or what is left of `total` for the last.
    pub bytes: &'a [u8],
}

/// An application's icon: a PNG of `edge_px` pixels square, as the host made it.
#[derive(Clone, PartialEq, Eq)]
pub struct Icon {
    pub png: Vec<u8>,
    pub edge_px: u16,
}

/// The picture's bytes are left out.
impl std::fmt::Debug for Icon {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "Icon({} px, {} bytes)", self.edge_px, self.png.len())
    }
}

/// The APP_ICON messages of `icon`, in the order they go, or [`Malformed`] for one the layout
/// cannot carry: a picture that is empty, longer than [`MAX_ICON_BYTES`] or no PNG, or an
/// edge outside 1 to [`MAX_ICON_PIXELS`].
pub fn encode_icon(icon: &Icon) -> Result<Vec<Vec<u8>>, Malformed> {
    let is_carried = (1..=MAX_ICON_BYTES).contains(&icon.png.len())
        && icon.png.starts_with(PNG_SIGNATURE)
        && is_icon_edge(icon.edge_px);
    if !is_carried {
        return Err(Malformed);
    }
    let total = u32::try_from(icon.png.len()).map_err(|_| Malformed)?;
    let parts: Vec<&[u8]> = icon.png.chunks(ICON_CHUNK_BYTES).collect();
    let count = u8::try_from(parts.len()).map_err(|_| Malformed)?;
    let mut messages = Vec::with_capacity(parts.len());
    for (index, part) in (0..count).zip(parts) {
        let mut bytes = blank(KIND_APP_ICON, ICON_HEADER_LEN);
        bytes[ICON_INDEX_AT] = index;
        bytes[ICON_COUNT_AT] = count;
        bytes[10..14].copy_from_slice(&total.to_be_bytes());
        bytes[14..16].copy_from_slice(&icon.edge_px.to_be_bytes());
        let length = u16::try_from(part.len()).map_err(|_| Malformed)?;
        bytes[ICON_PART_AT..ICON_PART_AT + 2].copy_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(part);
        messages.push(bytes);
    }
    Ok(messages)
}

fn is_icon_edge(pixels: u16) -> bool {
    (1..=MAX_ICON_PIXELS).contains(&pixels)
}

/// The length of the part of chunk `index` of a picture of `total` bytes: a full chunk, or
/// what is left for the last.
fn icon_part_len(total: usize, index: usize) -> usize {
    total
        .saturating_sub(index * ICON_CHUNK_BYTES)
        .min(ICON_CHUNK_BYTES)
}

/// One APP_ICON as received, or [`Malformed`]: a wrong header or length, version 0, a reserved
/// byte that is not zero, a length, count, index or edge outside its bounds, or a chunk whose
/// part is not the one its index and the total give it.
pub fn decode_icon(bytes: &[u8]) -> Result<IconChunk<'_>, Malformed> {
    let length = |prefix: &[u8]| ICON_HEADER_LEN + usize::from(u16_at(prefix, ICON_PART_AT));
    let bytes = versioned(bytes, KIND_APP_ICON, ICON_HEADER_LEN, length)?;
    let total = u32::from_be_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    let chunk = IconChunk {
        index: bytes[ICON_INDEX_AT],
        count: bytes[ICON_COUNT_AT],
        total,
        edge_px: u16_at(bytes, 14),
        bytes: &bytes[ICON_HEADER_LEN..],
    };
    let total = usize::try_from(total).map_err(|_| Malformed)?;
    let (index, count) = (usize::from(chunk.index), usize::from(chunk.count));
    let is_right = bytes[9] == 0
        && bytes[18] == 0
        && bytes[19] == 0
        && (1..=MAX_ICON_BYTES).contains(&total)
        && count == total.div_ceil(ICON_CHUNK_BYTES)
        && index < count
        && is_icon_edge(chunk.edge_px)
        && chunk.bytes.len() == icon_part_len(total, index);
    if is_right {
        Ok(chunk)
    } else {
        Err(Malformed)
    }
}

/// The viewer's icon, put together from its chunks in order. A pure rule.
#[derive(Debug, Default)]
pub struct IconAssembly {
    /// The icon under way: what its first chunk said, the next index it takes, and its
    /// picture so far.
    under_way: Option<UnderWay>,
}

#[derive(Debug)]
struct UnderWay {
    count: u8,
    total: u32,
    edge_px: u16,
    next: u8,
    png: Vec<u8>,
}

impl IconAssembly {
    /// Takes the next chunk: the icon once its last chunk came, else None. A first chunk
    /// starts an icon and lets go of one that was not finished; any other chunk must follow
    /// the one before it, of the same icon, or it is [`Malformed`].
    pub fn take(&mut self, chunk: IconChunk<'_>) -> Result<Option<Icon>, Malformed> {
        let mut under_way = match self.under_way.take() {
            _ if chunk.index == 0 => UnderWay {
                count: chunk.count,
                total: chunk.total,
                edge_px: chunk.edge_px,
                next: 0,
                // The total is at most MAX_ICON_BYTES, which decode_icon checked.
                png: Vec::with_capacity(usize::try_from(chunk.total).unwrap_or(0)),
            },
            Some(under_way) if under_way.is_followed_by(&chunk) => under_way,
            _ => return Err(Malformed),
        };
        under_way.png.extend_from_slice(chunk.bytes);
        under_way.next = chunk.index + 1;
        if under_way.next < under_way.count {
            self.under_way = Some(under_way);
            return Ok(None);
        }
        Ok(Some(Icon {
            png: under_way.png,
            edge_px: under_way.edge_px,
        }))
    }
}

impl UnderWay {
    fn is_followed_by(&self, chunk: &IconChunk<'_>) -> bool {
        chunk.index == self.next
            && chunk.count == self.count
            && chunk.total == self.total
            && chunk.edge_px == self.edge_px
    }
}

/// The viewer's size requests: the newest size goes once it held still for [`SIZE_SETTLE`],
/// at most once each [`SIZE_INTERVAL`], and a size already asked for is not asked again. A
/// pure rule on any monotonic clock.
#[derive(Debug, Default)]
pub struct SizeRequests {
    /// The newest size asked for and when, until it goes.
    owed: Option<(Size, Duration)>,
    /// The last size that went and when.
    taken: Option<(Size, Duration)>,
}

impl SizeRequests {
    /// The viewer asks for `size` at `now`. The size that went last is owed nothing.
    pub fn offer(&mut self, size: Size, now: Duration) {
        let is_taken = self.taken.is_some_and(|(taken, _)| taken == size);
        self.owed = (!is_taken).then_some((size, now));
    }

    /// When the owed size may go; None when nothing is owed.
    pub fn due_at(&self) -> Option<Duration> {
        let (_, asked_at) = self.owed?;
        let settled = asked_at + SIZE_SETTLE;
        let spaced = self
            .taken
            .map_or(Duration::ZERO, |(_, at)| at + SIZE_INTERVAL);
        Some(settled.max(spaced))
    }

    /// The owed size if it may go at `now`, still owed: a sender takes it once it went.
    pub fn due(&self, now: Duration) -> Option<Size> {
        self.due_at().filter(|at| now >= *at)?;
        self.owed.map(|(size, _)| size)
    }

    /// The owed size if it may go at `now`, which is then no longer owed and starts the
    /// interval.
    pub fn take(&mut self, now: Duration) -> Option<Size> {
        self.due_at().filter(|at| now >= *at)?;
        let (size, _) = self.owed.take()?;
        self.taken = Some((size, now));
        Some(size)
    }
}

#[cfg(test)]
mod tests;
