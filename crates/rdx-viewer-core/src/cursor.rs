//! The host's cursor on a `direct` session: what the host's relay sends as `control`
//! signals, read into the events a shell sets its system cursor from (the viewer shell
//! design, "Cursor"). The wire is `rdx_input::cursor`'s, unchanged.
//!
//! A shape arrives as a PNG in up to three messages. It is put together under the checks
//! the retired Electron viewer made: every field of every chunk within its
//! bounds, chunks of one shape in order, and the picture decoded here, in Rust, to the size
//! its header names. A shape that fails any of them is never shown: the shell is told to
//! show its arrow, and the session goes on.
//!
//! The pixels go to the shell once and are kept there. This side keeps the ids of the 32
//! shapes used last, which is at least the 16 a host may select by id, and tells the shell
//! when it lets one go. A selection is answered only for an id the shell still holds.
//!
//! It is pure, and shared with every shell: no clock, no I/O and no platform code.

use crate::facade::{CursorEvent, CursorShape};
use rdx_input::cursor::{
    CHUNK_BYTES, KIND_DEFAULT, KIND_HELLO, KIND_SELECT, KIND_SHAPE, MAX_CURSOR_CSS_PIXELS,
    MAX_CURSOR_PIXELS, MAX_PNG_BYTES, MAX_SCALE, SHAPE_HEADER_LEN, VIEWER_CACHE_SHAPES,
};
use std::collections::VecDeque;
use std::time::Duration;

/// `RDXI`, wire version 1; the kind byte follows.
const PREFIX: &[u8] = b"RDXI\x01";
const HEADER_LEN: usize = PREFIX.len() + 1;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// What decoding one shape may allocate: its pixels are at most 256 by 256 of four bytes,
/// and the decoder's own buffers are a few rows beside them.
const DECODE_BYTES: usize = 1024 * 1024;

/// How many `control` signals a host may send in a second. Its relay samples the cursor
/// 25 times a second and sends a shape under a byte budget of its own, so a host that
/// keeps the protocol stays below half of this.
pub(crate) const HOST_CONTROLS_PER_SECOND: u32 = 64;
/// The time one signal uses up.
const SIGNAL: Duration = Duration::from_micros(1_000_000 / HOST_CONTROLS_PER_SECOND as u64);
/// How much of that time may be owed at once: what four seconds hold. The session's thread
/// reads what arrived while it did something else in one go, and stamps it as it reads, so
/// the bound has to hold a pause's worth, or a viewer that stalled would take what waited
/// for a flood.
const HELD: Duration = Duration::from_secs(4);

/// The bound on the `control` signals a host sends: 64 a second, and at once no more than
/// four seconds' worth. A host ends a session whose peer sends it more than 32 in a
/// second; the viewer holds its host to a bound as well, so that a host cannot keep the
/// session's thread decoding pictures. What is beyond it is passed over, not answered
/// with the session's end ([`Cursor::pass_over`]).
#[derive(Default)]
pub(crate) struct Arrivals {
    /// The time the signals read so far have used up and that has not passed since.
    owed: Duration,
    /// When a signal was last counted.
    at: Duration,
}

impl Arrivals {
    /// Counts a signal that is read at `now`. False when it is beyond the bound.
    pub(crate) fn admit(&mut self, now: Duration) -> bool {
        let passed = now.saturating_sub(self.at);
        self.at = self.at.max(now);
        self.owed = self.owed.saturating_sub(passed);
        if self.owed + SIGNAL > HELD {
            return false;
        }
        self.owed += SIGNAL;
        true
    }
}

/// What a chunk says of its shape and of itself.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Header {
    id: u32,
    index: u8,
    count: u8,
    total: usize,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    scale: u8,
}

impl Header {
    /// The header of a SHAPE message whose every field is within its bounds and whose
    /// length is what the fields say. None for any other.
    fn read(message: &[u8]) -> Option<Self> {
        if message.len() <= SHAPE_HEADER_LEN {
            return None;
        }
        let pair = |at: usize| u16::from_be_bytes([message[at], message[at + 1]]);
        let quad = |at: usize| {
            u32::from_be_bytes([
                message[at],
                message[at + 1],
                message[at + 2],
                message[at + 3],
            ])
        };
        let header = Self {
            id: quad(6),
            index: message[10],
            count: message[11],
            total: usize::try_from(quad(12)).ok()?,
            width: pair(16),
            height: pair(18),
            hotspot_x: pair(20),
            hotspot_y: pair(22),
            scale: message[24],
        };
        if !(1..=MAX_SCALE).contains(&header.scale) {
            return None;
        }
        let fits = |pixels: u16| {
            (1..=MAX_CURSOR_PIXELS).contains(&pixels)
                && pixels.div_ceil(u16::from(header.scale)) <= MAX_CURSOR_CSS_PIXELS
        };
        let (index, count) = (usize::from(header.index), usize::from(header.count));
        let is_bounded = fits(header.width)
            && fits(header.height)
            && header.hotspot_x < header.width
            && header.hotspot_y < header.height
            && (1..=MAX_PNG_BYTES).contains(&header.total)
            && count == header.total.div_ceil(CHUNK_BYTES)
            && index < count;
        if !is_bounded {
            return None;
        }
        let carried = message.len() - SHAPE_HEADER_LEN;
        let owed = if index + 1 == count {
            header.total - CHUNK_BYTES * (count - 1)
        } else {
            CHUNK_BYTES
        };
        (carried == owed).then_some(header)
    }

    /// Whether `next` is the chunk that follows this one in the same shape.
    fn is_followed_by(&self, next: &Self) -> bool {
        let same_shape = Self {
            index: next.index,
            ..*self
        } == *next;
        same_shape && self.index.checked_add(1) == Some(next.index)
    }
}

/// A shape whose first chunks arrived.
struct Assembly {
    /// The header of the chunk that arrived last.
    header: Header,
    png: Vec<u8>,
}

/// What one message of the host's came to.
pub(crate) struct Heard {
    /// What the shell is told, in order.
    pub events: Vec<CursorEvent>,
    /// The host greeted: it has just started its relay, holds no shape of this viewer's and
    /// does not know who draws the cursor.
    pub is_greeting: bool,
    /// The message held a shape that could not be shown.
    pub is_unreadable: bool,
}

/// The host's cursor for one session.
#[derive(Default)]
pub(crate) struct Cursor {
    /// The ids of the shapes the shell holds, least recently used first.
    held: VecDeque<u32>,
    assembly: Option<Assembly>,
    is_host_aware: bool,
    /// The message before this one was passed over, and the shell was told to show its
    /// arrow for it.
    is_passing_over: bool,
}

impl Cursor {
    /// Whether the host has sent a cursor message: only then is it told who draws the cursor.
    pub(crate) fn is_host_aware(&self) -> bool {
        self.is_host_aware
    }

    /// One `control` message from the host. None when it is no cursor message.
    pub(crate) fn receive(&mut self, message: &[u8]) -> Option<Heard> {
        let kind = *message.strip_prefix(PREFIX)?.first()?;
        if !(KIND_HELLO..=KIND_DEFAULT).contains(&kind) {
            return None;
        }
        let was_aware = std::mem::replace(&mut self.is_host_aware, true);
        self.is_passing_over = false;
        let mut heard = Heard {
            events: Vec::new(),
            is_greeting: kind == KIND_HELLO,
            is_unreadable: false,
        };
        match kind {
            KIND_HELLO => {
                self.assembly = None;
                // A relay that starts again selects nothing it sent before.
                if was_aware {
                    let forgotten = self.held.drain(..).map(|id| CursorEvent::Forget { id });
                    heard.events.extend(forgotten);
                    heard.events.push(CursorEvent::Default);
                }
            }
            KIND_SHAPE => self.chunk(message, &mut heard),
            KIND_SELECT => {
                // Any chunk but the next one of its shape abandons a shape under way.
                self.assembly = None;
                let id = <[u8; 4]>::try_from(&message[HEADER_LEN..])
                    .ok()
                    .map(u32::from_be_bytes)
                    .filter(|id| self.held.contains(id));
                match id {
                    Some(id) => {
                        heard.events.push(CursorEvent::Show { id });
                        heard.events.extend(self.touch(id));
                    }
                    None => heard.events.push(CursorEvent::Default),
                }
            }
            _ => {
                self.assembly = None;
                heard.events.push(CursorEvent::Default);
            }
        }
        Some(heard)
    }

    /// One `control` message from the host that is beyond what the session reads
    /// ([`Arrivals`]): its picture is not decoded and what it selects is not shown. None
    /// when it is no cursor message.
    ///
    /// What the message would have changed is not left half done. A shape whose chunk is
    /// passed over is abandoned whole, so its later chunks show nothing and its id is one
    /// the shell never held, which a selection answers with the arrow. The shell is told
    /// to show its arrow, once for a run of such messages, so it does not go on showing a
    /// cursor the host has left. And a greeting is taken as one: a host that greets holds
    /// no shape of this viewer's and does not know who draws the cursor, whatever else is
    /// passed over.
    pub(crate) fn pass_over(&mut self, message: &[u8]) -> Option<Heard> {
        let kind = *message.strip_prefix(PREFIX)?.first()?;
        if !(KIND_HELLO..=KIND_DEFAULT).contains(&kind) {
            return None;
        }
        self.is_host_aware = true;
        self.assembly = None;
        let mut heard = Heard {
            events: Vec::new(),
            is_greeting: kind == KIND_HELLO,
            is_unreadable: false,
        };
        if heard.is_greeting {
            let forgotten = self.held.drain(..).map(|id| CursorEvent::Forget { id });
            heard.events.extend(forgotten);
        }
        if !std::mem::replace(&mut self.is_passing_over, true) {
            heard.events.push(CursorEvent::Default);
        }
        Some(heard)
    }

    /// One chunk of a shape. The shape is shown once its last chunk arrived and its picture
    /// was read; a chunk outside the bounds, and a picture that cannot be read, show the
    /// arrow; a chunk that does not follow the one before it shows nothing.
    fn chunk(&mut self, message: &[u8], heard: &mut Heard) {
        let before = self.assembly.take();
        let Some(header) = Header::read(message) else {
            heard.is_unreadable = true;
            heard.events.push(CursorEvent::Default);
            return;
        };
        let mut png = match before {
            _ if header.index == 0 => Vec::with_capacity(header.total),
            Some(before) if before.header.is_followed_by(&header) => before.png,
            _ => return,
        };
        png.extend_from_slice(&message[SHAPE_HEADER_LEN..]);
        if header.index + 1 < header.count {
            self.assembly = Some(Assembly { header, png });
            return;
        }
        let id = header.id;
        match decode(&header, &png) {
            Some(shape) => {
                heard.events.push(CursorEvent::Shape { id, shape });
                heard.events.extend(self.touch(id));
            }
            None => {
                // The host now takes this id for the picture that could not be read: what
                // the shell holds under it is another picture, and must not be selected.
                if let Some(at) = self.held.iter().position(|held| *held == id) {
                    self.held.remove(at);
                    heard.events.push(CursorEvent::Forget { id });
                }
                heard.is_unreadable = true;
                heard.events.push(CursorEvent::Default);
            }
        }
    }

    /// Marks `id` as used last. The shape used longest ago is let go of beyond the 32 kept.
    fn touch(&mut self, id: u32) -> Option<CursorEvent> {
        self.held.retain(|held| *held != id);
        self.held.push_back(id);
        if self.held.len() <= VIEWER_CACHE_SHAPES {
            return None;
        }
        let id = self.held.pop_front()?;
        Some(CursorEvent::Forget { id })
    }
}

/// The picture of a shape as RGBA rows. None unless it is a PNG of exactly the size its
/// header names that decodes within [`DECODE_BYTES`].
fn decode(header: &Header, png: &[u8]) -> Option<CursorShape> {
    if !png.starts_with(PNG_SIGNATURE) {
        return None;
    }
    let limits = png::Limits {
        bytes: DECODE_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), limits);
    // Eight bits a sample, a palette looked up, and an alpha channel whatever the file has.
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let size = (u32::from(header.width), u32::from(header.height));
    // Before anything is allocated for the pixels: the header's size is within the bounds.
    if reader.info().size() != size {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    if (frame.width, frame.height) != size || frame.bit_depth != png::BitDepth::Eight {
        return None;
    }
    pixels.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[grey, alpha]| [grey, grey, grey, alpha])
            .collect(),
        _ => return None,
    };
    let expected = usize::from(header.width) * usize::from(header.height) * 4;
    (rgba.len() == expected).then_some(CursorShape {
        width: header.width,
        height: header.height,
        hotspot_x: header.hotspot_x,
        hotspot_y: header.hotspot_y,
        scale: header.scale,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_input::cursor::{CursorImage, CursorRelay, HOST_CACHE_SHAPES};
    use std::collections::HashMap;

    /// A PNG of `width` by `height` RGBA pixels.
    fn png_of(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
        writer.finish().unwrap();
        bytes
    }

    /// The pixels of the host's cursor number `number`: one flat colour, or for every fifth
    /// one noise, which no PNG makes small, so that the shape takes more than one message.
    fn pixels_of(number: u64) -> (u16, Vec<u8>) {
        if !number.is_multiple_of(5) {
            let colour = [number as u8, 0x40, 0x80, 0xff];
            return (32, colour.repeat(32 * 32));
        }
        let mut state = number.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let noise = std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        });
        (72, noise.take(72 * 72 * 4).collect())
    }

    fn image_of(number: u64) -> CursorImage {
        let (edge, rgba) = pixels_of(number);
        CursorImage {
            png: png_of(u32::from(edge), u32::from(edge), &rgba),
            width: edge,
            height: edge,
            hotspot_x: 3,
            hotspot_y: 4,
            scale: 2,
        }
    }

    /// What a shell does with the events: it keeps each shape it is given until it is told
    /// to forget it, and shows what it is told to show.
    #[derive(Default)]
    struct ShellCursor {
        held: HashMap<u32, CursorShape>,
        /// None is the platform's arrow.
        shown: Option<CursorShape>,
    }

    impl ShellCursor {
        fn apply(&mut self, event: CursorEvent) {
            match event {
                CursorEvent::Shape { id, shape } => {
                    self.held.insert(id, shape.clone());
                    self.shown = Some(shape);
                }
                CursorEvent::Show { id } => {
                    let held = self.held.get(&id).expect("a shape the shell does not hold");
                    self.shown = Some(held.clone());
                }
                CursorEvent::Default => self.shown = None,
                CursorEvent::Forget { id } => {
                    assert!(self.held.remove(&id).is_some(), "forgot a shape twice");
                }
            }
        }

        fn hear(&mut self, cursor: &mut Cursor, message: &[u8]) {
            let heard = cursor.receive(message).expect("a cursor message");
            heard.events.into_iter().for_each(|event| self.apply(event));
        }
    }

    /// The host's own relay against the core, over more cursors than either side keeps: the
    /// host sends each new shape in chunks, selects by id what it believes the viewer holds,
    /// and sends again what it let go of. Whatever the host's cursor is, the shell shows
    /// those pixels. A core that kept fewer shapes than the host selects from would answer
    /// a selection with the arrow, and one that mixed up chunks would show another picture.
    #[test]
    fn the_shell_shows_the_pixels_of_whatever_cursor_the_hosts_relay_reports() {
        let mut relay = CursorRelay::new();
        relay.start(Duration::ZERO);
        let (mut cursor, mut shell) = (Cursor::default(), ShellCursor::default());
        let distinct = 40u64;
        let recent = (distinct - HOST_CACHE_SHAPES as u64..distinct).rev();
        let jumping = (0..distinct).map(|step| step * 7 % distinct);
        let order = (0..distinct)
            .chain(recent)
            .chain(0..distinct)
            .chain(jumping);
        let (mut selections, mut in_several, mut now) = (0, 0, Duration::ZERO);
        for number in order {
            // Long enough for the relay's byte budget to hold a whole shape again.
            now += Duration::from_secs(2);
            relay.observe(number, Some(image_of(number)));
            while let Some(message) = relay.next_message(now) {
                selections += usize::from(message[5] == KIND_SELECT);
                in_several += usize::from(message[5] == KIND_SHAPE && message[10] == 1);
                shell.hear(&mut cursor, &message);
            }
            let (edge, rgba) = pixels_of(number);
            let shown = shell.shown.as_ref().expect("a shape, not the arrow");
            assert_eq!((shown.width, shown.height), (edge, edge), "cursor {number}");
            assert_eq!((shown.hotspot_x, shown.hotspot_y, shown.scale), (3, 4, 2));
            assert!(shown.rgba == rgba, "cursor {number} shows other pixels");
            assert!(shell.held.len() <= VIEWER_CACHE_SHAPES);
        }
        assert!(selections >= 10, "{selections} selections");
        assert!(in_several > 0, "no shape took more than one message");
        // The host's cursor goes away: the arrow.
        relay.observe(0, None);
        let message = relay.next_message(now).unwrap();
        shell.hear(&mut cursor, &message);
        assert!(shell.shown.is_none());
    }

    /// One SHAPE message, as the host's relay lays it out.
    struct Chunk<'a> {
        id: u32,
        index: u8,
        count: u8,
        total: u32,
        edge: (u16, u16),
        hotspot: (u16, u16),
        scale: u8,
        data: &'a [u8],
    }

    impl Chunk<'_> {
        fn message(&self) -> Vec<u8> {
            let mut bytes = b"RDXI\x01\x82".to_vec();
            bytes.extend_from_slice(&self.id.to_be_bytes());
            bytes.extend_from_slice(&[self.index, self.count]);
            bytes.extend_from_slice(&self.total.to_be_bytes());
            for value in [self.edge.0, self.edge.1, self.hotspot.0, self.hotspot.1] {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            bytes.push(self.scale);
            bytes.extend_from_slice(self.data);
            bytes
        }
    }

    /// A whole shape of 32 by 32 in one message.
    fn whole(id: u32, png: &[u8]) -> Chunk<'_> {
        Chunk {
            id,
            index: 0,
            count: 1,
            total: png.len() as u32,
            edge: (32, 32),
            hotspot: (0, 0),
            scale: 1,
            data: png,
        }
    }

    fn select(id: u32) -> Vec<u8> {
        [b"RDXI\x01\x83".as_slice(), &id.to_be_bytes()].concat()
    }

    /// What a host's messages may not be: each is told to the shell as the arrow, or as
    /// nothing where it is a chunk out of its order, is never shown as a shape, and leaves
    /// the next good shape as showable as before. The session crate bounds a message's
    /// length and kind and nothing else, so these checks are the only ones a shape gets.
    #[test]
    fn a_shape_outside_the_bounds_is_never_shown_and_the_next_good_one_is() {
        let good = png_of(32, 32, &[0x11, 0x22, 0x33, 0xff].repeat(32 * 32));
        let larger = png_of(64, 64, &[9; 64 * 64 * 4]);
        let cut = &good[..good.len() / 2];
        let zeros = vec![0u8; CHUNK_BYTES];
        let two_chunks = (CHUNK_BYTES + 10) as u32;
        let first_of_two = |id| Chunk {
            count: 2,
            total: two_chunks,
            data: &zeros,
            ..whole(id, &[])
        };
        let last_of_two = |id| Chunk {
            index: 1,
            data: &zeros[..10],
            ..first_of_two(id)
        };
        let arrow = vec![CursorEvent::Default];
        type Case = (&'static str, Vec<Vec<u8>>, Vec<CursorEvent>);
        let cases: Vec<Case> = vec![
            (
                "an edge past 256 pixels",
                vec![Chunk {
                    edge: (257, 32),
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "a scale past 4",
                vec![Chunk {
                    scale: 5,
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "a hotspot outside the picture",
                vec![Chunk {
                    hotspot: (32, 0),
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "no bytes",
                vec![Chunk {
                    total: 0,
                    data: &[],
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "a total past 32 KiB",
                vec![Chunk {
                    count: 3,
                    total: MAX_PNG_BYTES as u32 + 1,
                    data: &zeros,
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "a count the total does not give",
                vec![Chunk {
                    count: 2,
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "an index past the count",
                vec![Chunk {
                    index: 1,
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "fewer bytes than the total",
                vec![Chunk {
                    data: &good[..good.len() - 1],
                    ..whole(1, &good)
                }
                .message()],
                arrow.clone(),
            ),
            (
                "a picture of another size than its header",
                vec![whole(1, &larger).message()],
                arrow.clone(),
            ),
            (
                "bytes that are no PNG",
                vec![whole(1, &zeros[..200]).message()],
                arrow.clone(),
            ),
            (
                "a PNG cut short",
                vec![whole(1, cut).message()],
                arrow.clone(),
            ),
            (
                "a last chunk with no first",
                vec![last_of_two(1).message()],
                vec![],
            ),
            (
                "the last chunk of another shape",
                vec![first_of_two(1).message(), last_of_two(2).message()],
                vec![],
            ),
            (
                "a selection between a shape's chunks",
                vec![
                    first_of_two(1).message(),
                    select(7),
                    last_of_two(1).message(),
                ],
                vec![],
            ),
            (
                "a selection of a shape never sent",
                vec![select(99)],
                arrow.clone(),
            ),
            (
                "a selection without its id",
                vec![b"RDXI\x01\x83\x00\x00\x01".to_vec()],
                arrow.clone(),
            ),
        ];
        for (name, messages, expected) in cases {
            let (mut cursor, mut shell) = (Cursor::default(), ShellCursor::default());
            shell.hear(&mut cursor, b"RDXI\x01\x81");
            shell.hear(&mut cursor, &whole(7, &good).message());
            let (last, before) = messages.split_last().unwrap();
            for message in before {
                shell.hear(&mut cursor, message);
            }
            let heard = cursor.receive(last).expect(name);
            assert_eq!(heard.events, expected, "{name}");
            heard
                .events
                .into_iter()
                .for_each(|event| shell.apply(event));
            assert_eq!(shell.held.len(), 1, "{name}: nothing of it is kept");
            shell.hear(&mut cursor, &select(7));
            assert_eq!(shell.shown.as_ref().map(|shape| shape.width), Some(32));
        }

        // A picture that cannot be read under an id the shell holds: the host now means the
        // new picture by that id, so the old one is let go of and is not selected again.
        let (mut cursor, mut shell) = (Cursor::default(), ShellCursor::default());
        shell.hear(&mut cursor, &whole(7, &good).message());
        let heard = cursor.receive(&whole(7, cut).message()).unwrap();
        let forgotten = vec![CursorEvent::Forget { id: 7 }, CursorEvent::Default];
        assert_eq!(heard.events, forgotten);
        assert!(heard.is_unreadable);
        heard
            .events
            .into_iter()
            .for_each(|event| shell.apply(event));
        shell.hear(&mut cursor, &select(7));
        assert!(shell.shown.is_none());

        // What is no cursor message is not the cursor's: a size report's kind, a kind past
        // the cursor's, and bytes that are no RDXI message.
        for other in [
            &b"RDXI\x01\x41\x00"[..],
            b"RDXI\x01\x85",
            b"RDXI\x02\x84",
            b"",
        ] {
            assert!(cursor.receive(other).is_none());
        }
    }

    /// A host greets when its relay starts, and a relay that starts again holds nothing of
    /// this viewer's: it numbers its shapes from 1 again. So a second greeting lets go of
    /// every shape, or an id of the new run would show a picture of the old one.
    #[test]
    fn a_host_that_greets_again_selects_nothing_it_sent_before() {
        let good = png_of(32, 32, &[0x55; 32 * 32 * 4]);
        let (mut cursor, mut shell) = (Cursor::default(), ShellCursor::default());
        assert!(!cursor.is_host_aware());
        let first = cursor.receive(b"RDXI\x01\x81").unwrap();
        assert!(first.is_greeting && first.events.is_empty());
        assert!(cursor.is_host_aware());
        shell.hear(&mut cursor, &whole(1, &good).message());
        shell.hear(&mut cursor, &whole(2, &good).message());

        let again = cursor.receive(b"RDXI\x01\x81").unwrap();
        assert!(again.is_greeting);
        let forgotten = vec![
            CursorEvent::Forget { id: 1 },
            CursorEvent::Forget { id: 2 },
            CursorEvent::Default,
        ];
        assert_eq!(again.events, forgotten);
        again
            .events
            .into_iter()
            .for_each(|event| shell.apply(event));
        let selected = cursor.receive(&select(1)).unwrap();
        assert_eq!(selected.events, [CursorEvent::Default]);
    }

    /// The bound on a host's `control` signals: 64 a second, counted so that a viewer that
    /// read nothing for a while may read what arrived meanwhile. A host that keeps the
    /// protocol sends fewer than 30 a second, so what waits after 2.6 s without a read is
    /// well within the 166 that are let through then; a session that counted them all into
    /// the second it read them in would take its own pause for the host's flood. Room
    /// never grows past what four seconds hold, and comes back at 64 a second.
    #[test]
    fn a_host_is_held_to_64_signals_a_second_and_a_pause_in_reading_is_no_flood() {
        let mut arrivals = Arrivals::default();
        let at = |millis: u64| Duration::from_millis(5000 + millis);
        let let_through = |arrivals: &mut Arrivals, now: Duration| {
            (0..1000).take_while(|_| arrivals.admit(now)).count()
        };
        assert_eq!(let_through(&mut arrivals, at(0)), 256, "all at once");
        assert!(!arrivals.admit(at(15)), "a 64th of a second is not over");
        assert!(arrivals.admit(at(16)));
        assert_eq!(let_through(&mut arrivals, at(1016)), 64, "a second on");
        assert_eq!(let_through(&mut arrivals, at(3616)), 166, "2.6 s unread");
        assert_eq!(let_through(&mut arrivals, at(60_000)), 256, "a minute on");
    }

    /// A message the session has no room for is passed over, and the cursor stays right: a
    /// shape that lost a chunk is never shown, the shell shows its arrow, told once and
    /// not for every message, and the shapes it holds, a later selection and the next
    /// shape are as good as before. A greeting counts even then: the host that sent it
    /// holds no shape of this viewer's, so an id of its new run must not show an old one.
    #[test]
    fn a_message_passed_over_loses_its_own_shape_and_nothing_else() {
        let good = png_of(32, 32, &[0x11, 0x22, 0x33, 0xff].repeat(32 * 32));
        let large = png_of(72, 72, &pixels_of(0).1);
        let count = large.len().div_ceil(CHUNK_BYTES) as u8;
        assert!(count >= 2, "a shape of several messages");
        let part = |(index, data): (usize, &[u8])| {
            Chunk {
                id: 2,
                index: index as u8,
                count,
                total: large.len() as u32,
                edge: (72, 72),
                hotspot: (0, 0),
                scale: 1,
                data,
            }
            .message()
        };
        let parts: Vec<Vec<u8>> = large.chunks(CHUNK_BYTES).enumerate().map(part).collect();
        let (mut cursor, mut shell) = (Cursor::default(), ShellCursor::default());
        shell.hear(&mut cursor, b"RDXI\x01\x81");
        shell.hear(&mut cursor, &whole(1, &good).message());

        shell.hear(&mut cursor, &parts[0]);
        let passed = cursor.pass_over(&parts[1]).expect("a cursor message");
        assert_eq!(passed.events, [CursorEvent::Default]);
        passed
            .events
            .into_iter()
            .for_each(|event| shell.apply(event));
        let again = cursor.pass_over(&select(1)).expect("a cursor message");
        assert!(again.events.is_empty(), "the arrow is told once");
        for part in &parts[1..] {
            let heard = cursor.receive(part).unwrap();
            assert!(heard.events.is_empty(), "no part of the shape is shown");
        }
        shell.hear(&mut cursor, &select(2));
        assert!(shell.shown.is_none(), "the shape never arrived whole");
        shell.hear(&mut cursor, &select(1));
        assert_eq!(shell.shown.as_ref().map(|shape| shape.width), Some(32));
        for part in &parts {
            shell.hear(&mut cursor, part);
        }
        assert_eq!(shell.shown.as_ref().map(|shape| shape.width), Some(72));

        let greeted = cursor.pass_over(b"RDXI\x01\x81").expect("a cursor message");
        assert!(greeted.is_greeting);
        let let_go = [
            CursorEvent::Forget { id: 1 },
            CursorEvent::Forget { id: 2 },
            CursorEvent::Default,
        ];
        assert_eq!(greeted.events, let_go);
        let other = cursor.pass_over(b"RDXI\x01\x41\x00");
        assert!(other.is_none(), "not the cursor's");
    }
}
