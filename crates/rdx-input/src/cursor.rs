//! Cursor messages on the control data channel, shared by every host platform.
//!
//! The viewer draws its own local cursor over the remote image, so pointer motion is shown
//! at display refresh instead of after a capture, encode and network round trip. The host
//! keeps the viewer's cursor looking like its own by sending the current cursor image, and
//! stops drawing its cursor into the video while the viewer asks for the local cursor.
//!
//! Compatibility: earlier hosts end input on any packet their `Packet::decode` rejects, and
//! earlier viewers release input on any message that is not a grant. So:
//! 1. A viewer that understands these messages marks its SDP offer
//!    (`rdx_media::viewer_features::CURSOR_ATTRIBUTE`). A host sends cursor messages only
//!    to such a viewer, starting with `HELLO` once the channel is connected.
//! 2. A viewer sends `MODE` only after it has received a host cursor message.
//! 3. A host that has seen neither keeps its legacy behavior and draws its cursor.
//!
//! Every message starts with `RDXI`, wire version 1 and a kind byte. Kinds below 0x80 flow
//! from the viewer and kinds from 0x81 flow from the host; 0x80 is the input grant.
//!
//! - `MODE` (viewer): 1 byte, 0 = local cursor (host hides its cursor in the video),
//!   1 = remote cursor (host draws it, the legacy behavior).
//! - `HELLO` (host): no body. The host supports this protocol.
//! - `SHAPE` (host): one chunk of a PNG cursor image; see `SHAPE_HEADER_LEN`. Chunks of one
//!   shape are sent in order; a chunk of another id abandons an incomplete shape.
//! - `SELECT` (host): 4-byte id of a shape the viewer completed earlier.
//! - `DEFAULT` (host): no body. Show the viewer's default arrow.
//!
//! Integrators of another host platform feed `CursorRelay` with cursor samples (for Windows,
//! `GetCursorInfo`, `CopyIcon` and `GetIconInfo` rendered to PNG), send what it yields after
//! any pending input grant, pass `MODE` packets to it before the input controller, and apply
//! `draws_cursor` to their capture. Sending `HELLO` tells the viewer that the video carries the
//! cursor in remote mode, so a capture that cannot draw it (today's Windows DXGI/BitBlt and
//! Linux X11 captures) must composite the cursor before announcing support.

use crate::ParseError;
use std::{collections::VecDeque, time::Duration};

const MAGIC: &[u8; 4] = b"RDXI";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 6;
pub const KIND_MODE: u8 = 0x40;
pub const KIND_HELLO: u8 = 0x81;
pub const KIND_SHAPE: u8 = 0x82;
pub const KIND_SELECT: u8 = 0x83;
pub const KIND_DEFAULT: u8 = 0x84;
pub const MODE_MESSAGE_LEN: usize = HEADER_LEN + 1;
/// Header, id, chunk index and count, total PNG length, width, height, hotspot and scale.
pub const SHAPE_HEADER_LEN: usize = HEADER_LEN + 4 + 1 + 1 + 4 + 2 + 2 + 2 + 2 + 1;
pub const MAX_CURSOR_PIXELS: u16 = 256;
/// Chromium ignores cursor images larger than this in CSS pixels.
pub const MAX_CURSOR_CSS_PIXELS: u16 = 128;
pub const MAX_SCALE: u8 = 4;
/// Well under the brief's 128 KiB: the native channel ends the session once more than
/// 64 KiB is buffered, and the host cannot observe the buffered amount.
pub const MAX_PNG_BYTES: usize = 32 * 1024;
pub const CHUNK_BYTES: usize = 12 * 1024;
/// About 25 samples per second.
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(40);
/// Shapes the host may select by id. Viewers keep at least this many, least recently used
/// first, touching a shape when it completes or is selected, so they hold every shape the
/// host believes they hold.
pub const HOST_CACHE_SHAPES: usize = 16;
pub const VIEWER_CACHE_SHAPES: usize = 32;
/// Shape bytes allowed per second, after an initial burst of one largest shape.
const SHAPE_BYTES_PER_SECOND: u64 = 32 * 1024;
const SHAPE_BURST_BYTES: u64 = (MAX_PNG_BYTES + 3 * SHAPE_HEADER_LEN) as u64;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorMode {
    Local,
    Remote,
}

fn header(kind: u8) -> [u8; HEADER_LEN] {
    [MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], VERSION, kind]
}

pub fn encode_mode(mode: CursorMode) -> [u8; MODE_MESSAGE_LEN] {
    let mut bytes = [0; MODE_MESSAGE_LEN];
    bytes[..HEADER_LEN].copy_from_slice(&header(KIND_MODE));
    bytes[HEADER_LEN] = match mode {
        CursorMode::Local => 0,
        CursorMode::Remote => 1,
    };
    bytes
}

/// Returns `None` when `bytes` is not a cursor mode packet and belongs to the input controller.
pub fn decode_mode(bytes: &[u8]) -> Option<Result<CursorMode, ParseError>> {
    if bytes.len() < HEADER_LEN || bytes[..HEADER_LEN] != header(KIND_MODE) {
        return None;
    }
    Some(match bytes {
        [.., 0] if bytes.len() == MODE_MESSAGE_LEN => Ok(CursorMode::Local),
        [.., 1] if bytes.len() == MODE_MESSAGE_LEN => Ok(CursorMode::Remote),
        _ if bytes.len() != MODE_MESSAGE_LEN => Err(ParseError::Length),
        _ => Err(ParseError::Field),
    })
}

/// A cursor image in pixels. The hotspot is measured from the top-left pixel, and `scale` is
/// pixels per point, so the image covers `width / scale` points on the host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorImage {
    pub png: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub scale: u8,
}

impl CursorImage {
    pub fn is_valid(&self) -> bool {
        let fits = |pixels: u16| {
            (1..=MAX_CURSOR_PIXELS).contains(&pixels)
                && pixels.div_ceil(u16::from(self.scale)) <= MAX_CURSOR_CSS_PIXELS
        };
        (1..=MAX_SCALE).contains(&self.scale)
            && fits(self.width)
            && fits(self.height)
            && self.hotspot_x < self.width
            && self.hotspot_y < self.height
            && self.png.len() <= MAX_PNG_BYTES
            && self.png.starts_with(PNG_SIGNATURE)
    }

    fn chunks(&self, id: u32) -> VecDeque<Vec<u8>> {
        let pieces: Vec<&[u8]> = self.png.chunks(CHUNK_BYTES).collect();
        let count = pieces.len() as u8;
        pieces
            .into_iter()
            .enumerate()
            .map(|(index, piece)| {
                let mut bytes = Vec::with_capacity(SHAPE_HEADER_LEN + piece.len());
                bytes.extend_from_slice(&header(KIND_SHAPE));
                bytes.extend_from_slice(&id.to_be_bytes());
                bytes.extend_from_slice(&[index as u8, count]);
                bytes.extend_from_slice(&(self.png.len() as u32).to_be_bytes());
                for value in [self.width, self.height, self.hotspot_x, self.hotspot_y] {
                    bytes.extend_from_slice(&value.to_be_bytes());
                }
                bytes.push(self.scale);
                bytes.extend_from_slice(piece);
                bytes
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Shown {
    Default,
    Shape(u64),
}

enum Pending {
    Default,
    Select(u32),
    Transfer {
        hash: u64,
        id: u32,
        chunks: VecDeque<Vec<u8>>,
    },
}

/// Host-side cursor state for one viewer connection. Times are durations since any fixed
/// origin that never goes backwards.
pub struct CursorRelay {
    active: bool,
    hello: bool,
    mode: Option<CursorMode>,
    shown: Option<Shown>,
    pending: Option<Pending>,
    /// Completed shapes, least recently used first.
    cache: VecDeque<(u64, u32)>,
    next_id: u32,
    next_sample: Duration,
    budget: u64,
    refilled: Duration,
}

impl Default for CursorRelay {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorRelay {
    pub fn new() -> Self {
        Self {
            active: false,
            hello: false,
            mode: None,
            shown: None,
            pending: None,
            cache: VecDeque::new(),
            next_id: 1,
            next_sample: Duration::ZERO,
            budget: SHAPE_BURST_BYTES,
            refilled: Duration::ZERO,
        }
    }

    /// The viewer advertised cursor support and its channel is connected.
    pub fn start(&mut self, now: Duration) {
        *self = Self::new();
        self.active = true;
        self.hello = true;
        self.next_sample = now;
        self.refilled = now;
    }

    /// Forgets the viewer; the host draws its cursor again.
    pub fn stop(&mut self) {
        *self = Self::new();
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Whether the host should draw its cursor into the video. Viewers that never chose a
    /// mode keep the legacy behavior.
    pub fn draws_cursor(&self) -> bool {
        self.mode != Some(CursorMode::Local)
    }

    pub fn receive_mode(&mut self, mode: CursorMode) {
        if self.active {
            self.mode = Some(mode);
        }
    }

    /// Whether a new sample is due; consumes the slot when it is. A viewer showing the
    /// remote cursor needs no shapes.
    pub fn sample_due(&mut self, now: Duration) -> bool {
        if !self.active || self.mode == Some(CursorMode::Remote) || now < self.next_sample {
            return false;
        }
        self.next_sample = now + SAMPLE_INTERVAL;
        true
    }

    /// The hash of the shape last observed, so an unchanged cursor need not be encoded again.
    pub fn known_hash(&self) -> Option<u64> {
        match self.shown {
            Some(Shown::Shape(hash)) => Some(hash),
            _ => None,
        }
    }

    /// Records the current cursor. `None`, or an image outside the limits, shows the
    /// viewer's default arrow.
    pub fn observe(&mut self, hash: u64, image: Option<CursorImage>) {
        let image = image.filter(CursorImage::is_valid);
        let shown = if image.is_some() {
            Shown::Shape(hash)
        } else {
            Shown::Default
        };
        if !self.active || self.shown == Some(shown) {
            return;
        }
        self.shown = Some(shown);
        self.pending = Some(match image {
            None => Pending::Default,
            Some(image) => match self.cache.iter().find(|(cached, _)| *cached == hash) {
                Some(&(_, id)) => Pending::Select(id),
                None => {
                    let id = self.next_id;
                    self.next_id = self.next_id.checked_add(1).unwrap_or(1);
                    Pending::Transfer {
                        hash,
                        id,
                        chunks: image.chunks(id),
                    }
                }
            },
        });
    }

    fn refill(&mut self, now: Duration) {
        let elapsed = now.saturating_sub(self.refilled);
        self.refilled = self.refilled.max(now);
        let earned = elapsed.as_micros() * u128::from(SHAPE_BYTES_PER_SECOND) / 1_000_000;
        self.budget = SHAPE_BURST_BYTES.min(self.budget.saturating_add(earned as u64));
    }

    /// Marks a shape as most recently used, evicting the oldest beyond the host's capacity.
    fn touch(&mut self, hash: u64, id: u32) {
        self.cache.retain(|(cached, _)| *cached != hash);
        self.cache.push_back((hash, id));
        if self.cache.len() > HOST_CACHE_SHAPES {
            self.cache.pop_front();
        }
    }

    /// The next message for the viewer. Send any pending input grant first.
    pub fn next_message(&mut self, now: Duration) -> Option<Vec<u8>> {
        if !self.active {
            return None;
        }
        if std::mem::take(&mut self.hello) {
            return Some(header(KIND_HELLO).to_vec());
        }
        self.refill(now);
        match self.pending.take()? {
            Pending::Default => Some(header(KIND_DEFAULT).to_vec()),
            Pending::Select(id) => {
                if let Some(&(hash, _)) = self.cache.iter().find(|(_, cached)| *cached == id) {
                    self.touch(hash, id);
                }
                let mut bytes = header(KIND_SELECT).to_vec();
                bytes.extend_from_slice(&id.to_be_bytes());
                Some(bytes)
            }
            Pending::Transfer {
                hash,
                id,
                mut chunks,
            } => {
                let size = chunks.front()?.len() as u64;
                if size > self.budget {
                    self.pending = Some(Pending::Transfer { hash, id, chunks });
                    return None;
                }
                self.budget -= size;
                let chunk = chunks.pop_front()?;
                if chunks.is_empty() {
                    self.touch(hash, id);
                } else {
                    self.pending = Some(Pending::Transfer { hash, id, chunks });
                }
                Some(chunk)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(bytes: usize) -> CursorImage {
        let mut png = PNG_SIGNATURE.to_vec();
        png.resize(bytes.max(PNG_SIGNATURE.len()), 7);
        CursorImage {
            png,
            width: 64,
            height: 64,
            hotspot_x: 4,
            hotspot_y: 5,
            scale: 2,
        }
    }

    fn started() -> CursorRelay {
        let mut relay = CursorRelay::new();
        relay.start(Duration::ZERO);
        assert_eq!(
            relay.next_message(Duration::ZERO).unwrap(),
            b"RDXI\x01\x81".to_vec()
        );
        relay
    }

    fn drain(relay: &mut CursorRelay, now: Duration) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| relay.next_message(now)).collect()
    }

    #[test]
    fn mode_packets_round_trip_and_leave_input_packets_alone() {
        assert_eq!(encode_mode(CursorMode::Local), *b"RDXI\x01\x40\x00");
        assert_eq!(encode_mode(CursorMode::Remote), *b"RDXI\x01\x40\x01");
        for mode in [CursorMode::Local, CursorMode::Remote] {
            assert_eq!(decode_mode(&encode_mode(mode)), Some(Ok(mode)));
        }
        assert_eq!(
            decode_mode(b"RDXI\x01\x40\x02"),
            Some(Err(ParseError::Field))
        );
        assert_eq!(decode_mode(b"RDXI\x01\x40"), Some(Err(ParseError::Length)));
        assert_eq!(
            decode_mode(b"RDXI\x01\x40\x00\x00"),
            Some(Err(ParseError::Length))
        );
        assert_eq!(decode_mode(b"RDXI\x01\x04\x00\x00\x00\x00"), None);
        assert_eq!(decode_mode(b"RDXI\x02\x40\x00"), None);
        assert_eq!(decode_mode(b"RDX"), None);
    }

    #[test]
    fn an_inactive_relay_sends_nothing_and_keeps_drawing_the_cursor() {
        let mut relay = CursorRelay::new();
        relay.receive_mode(CursorMode::Local);
        relay.observe(1, Some(image(100)));
        assert!(relay.draws_cursor());
        assert!(!relay.sample_due(Duration::ZERO));
        assert!(relay.next_message(Duration::ZERO).is_none());
    }

    #[test]
    fn mode_controls_drawing_until_the_viewer_goes_away() {
        let mut relay = started();
        assert!(relay.draws_cursor(), "legacy until the viewer chooses");
        relay.receive_mode(CursorMode::Local);
        assert!(!relay.draws_cursor());
        relay.receive_mode(CursorMode::Remote);
        assert!(relay.draws_cursor());
        relay.receive_mode(CursorMode::Local);
        relay.stop();
        assert!(relay.draws_cursor());
        assert!(!relay.is_active());
    }

    #[test]
    fn a_new_shape_is_chunked_with_its_metadata() {
        let mut relay = started();
        let shape = image(CHUNK_BYTES + 10);
        relay.observe(9, Some(shape.clone()));
        let messages = drain(&mut relay, Duration::ZERO);
        assert_eq!(messages.len(), 2);
        let mut png = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            assert!(message.len() <= 16384);
            assert_eq!(&message[..6], b"RDXI\x01\x82");
            assert_eq!(&message[6..10], &1u32.to_be_bytes());
            assert_eq!(message[10..12], [index as u8, 2]);
            assert_eq!(&message[12..16], &(shape.png.len() as u32).to_be_bytes());
            assert_eq!(&message[16..25], b"\x00\x40\x00\x40\x00\x04\x00\x05\x02");
            png.extend_from_slice(&message[SHAPE_HEADER_LEN..]);
        }
        assert_eq!(png, shape.png);
        assert_eq!(relay.known_hash(), Some(9));
    }

    #[test]
    fn repeated_shapes_are_selected_by_id_and_unchanged_ones_send_nothing() {
        let mut relay = started();
        relay.observe(1, Some(image(100)));
        relay.observe(1, Some(image(100)));
        assert_eq!(drain(&mut relay, Duration::ZERO).len(), 1);
        relay.observe(2, Some(image(100)));
        drain(&mut relay, Duration::ZERO);
        relay.observe(1, Some(image(100)));
        assert_eq!(
            drain(&mut relay, Duration::ZERO),
            vec![b"RDXI\x01\x83\x00\x00\x00\x01".to_vec()]
        );
    }

    #[test]
    fn missing_or_oversized_images_fall_back_to_the_default_arrow() {
        let mut relay = started();
        relay.observe(0, None);
        assert_eq!(
            drain(&mut relay, Duration::ZERO),
            vec![b"RDXI\x01\x84".to_vec()]
        );
        relay.observe(3, Some(image(MAX_PNG_BYTES + 1)));
        assert!(
            drain(&mut relay, Duration::ZERO).is_empty(),
            "still default"
        );
        for invalid in [
            CursorImage {
                width: 257,
                ..image(10)
            },
            CursorImage {
                width: 200,
                scale: 1,
                ..image(10)
            },
            CursorImage {
                hotspot_y: 64,
                ..image(10)
            },
            CursorImage {
                scale: 0,
                ..image(10)
            },
            CursorImage {
                png: vec![0; 10],
                ..image(10)
            },
        ] {
            assert!(!invalid.is_valid());
        }
        assert!(image(10).is_valid());
    }

    #[test]
    fn a_newer_shape_abandons_an_incomplete_transfer_and_is_not_cached() {
        let mut relay = started();
        relay.observe(1, Some(image(CHUNK_BYTES * 2)));
        assert!(relay.next_message(Duration::ZERO).is_some());
        relay.observe(2, Some(image(10)));
        let messages = drain(&mut relay, Duration::ZERO);
        assert_eq!(messages.len(), 1);
        assert_eq!(&messages[0][6..10], &2u32.to_be_bytes());
        relay.observe(1, Some(image(CHUNK_BYTES * 2)));
        let messages = drain(&mut relay, Duration::from_secs(5));
        assert_eq!(
            messages.len(),
            2,
            "the abandoned shape is sent in full again"
        );
        assert_eq!(messages[0][5], KIND_SHAPE);
    }

    #[test]
    fn shape_bytes_are_paced_after_one_full_burst() {
        let mut relay = started();
        relay.observe(1, Some(image(MAX_PNG_BYTES)));
        assert_eq!(drain(&mut relay, Duration::ZERO).len(), 3);
        relay.observe(2, Some(image(MAX_PNG_BYTES)));
        assert!(relay.next_message(Duration::ZERO).is_none());
        let chunk = (CHUNK_BYTES + SHAPE_HEADER_LEN) as u64;
        let wait = Duration::from_micros(chunk * 1_000_000 / SHAPE_BYTES_PER_SECOND + 1);
        assert!(relay.next_message(wait).is_some());
        assert!(relay.next_message(wait).is_none());
        assert_eq!(drain(&mut relay, Duration::from_secs(2)).len(), 2);
    }

    #[test]
    fn host_cache_stays_within_what_the_viewer_retains() {
        let mut relay = started();
        for hash in 0..(HOST_CACHE_SHAPES as u64 + 1) {
            relay.observe(hash + 100, Some(image(10)));
            drain(&mut relay, Duration::from_secs(hash + 1));
        }
        assert_eq!(relay.cache.len(), HOST_CACHE_SHAPES);
        relay.observe(100, Some(image(10)));
        let messages = drain(&mut relay, Duration::from_secs(60));
        assert_eq!(messages[0][5], KIND_SHAPE, "the evicted shape is resent");
        const { assert!(VIEWER_CACHE_SHAPES >= HOST_CACHE_SHAPES) };
    }

    #[test]
    fn samples_are_spaced_while_active() {
        let mut relay = started();
        assert!(relay.sample_due(Duration::ZERO));
        assert!(!relay.sample_due(SAMPLE_INTERVAL - Duration::from_millis(1)));
        assert!(relay.sample_due(SAMPLE_INTERVAL));
        relay.receive_mode(CursorMode::Remote);
        assert!(!relay.sample_due(SAMPLE_INTERVAL * 3));
        relay.receive_mode(CursorMode::Local);
        assert!(relay.sample_due(SAMPLE_INTERVAL * 3));
    }

    #[test]
    fn restarting_resends_hello_and_forgets_viewer_state() {
        let mut relay = started();
        relay.observe(1, Some(image(10)));
        relay.receive_mode(CursorMode::Local);
        drain(&mut relay, Duration::ZERO);
        relay.start(Duration::from_secs(1));
        assert!(relay.draws_cursor());
        assert_eq!(relay.known_hash(), None);
        assert_eq!(
            relay.next_message(Duration::from_secs(1)).unwrap(),
            b"RDXI\x01\x81".to_vec()
        );
    }
}
