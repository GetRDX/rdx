//! Viewer viewport messages on the control data channel.
//!
//! The viewer shows the remote desktop in an area often a fraction of the host display's
//! native pixels, and scaling down throws the rest away. A viewer that reports its display
//! area lets the host capture and encode at that size, which cuts encode, pacing and decode
//! time and gives the viewer one pixel per displayed pixel.
//!
//! Compatibility, following `cursor`: earlier hosts end input on any packet their
//! `Packet::decode` rejects. So:
//! 1. A viewer that can send this message adds `a=x-rdx-viewport:1` at session level to
//!    every offer (`rdx_media::viewer_features::VIEWPORT_ATTRIBUTE`).
//! 2. A host that implements viewport sizing and saw that line in the viewer's first offer
//!    adds the same line to every answer it sends. Other hosts never add it.
//! 3. The viewer sends `VIEWPORT` only after it applied an answer carrying the line.
//!
//! `VIEWPORT` (viewer, kind 0x41, next to the cursor `MODE` kind 0x40): exactly 10 bytes,
//! `RDXI`, wire version 1, the kind, then width and height as big-endian `u16`. They are the
//! viewer's video display area in device pixels, each 1..=16384; both 0 asks for the
//! display's native size. Any other value, and any other length, is a protocol error that
//! ends the session.
//!
//! The viewer sends once the channel is open and the capability is latched, then only when
//! the rounded size changes, after 250 ms without further change and at most four times a
//! second, again on a new peer or channel, never while the element has no size, and within
//! the input path's 16 KiB buffered-amount guard.
//!
//! The host fits the display's native pixels into the requested box without upscaling,
//! never below a 960-pixel long edge (or the native one if smaller), and applies requests
//! through `ViewportPolicy`, because every change costs a keyframe. A viewport never
//! changes input geometry: pointer coordinates stay normalized to the displayed image.

use crate::ParseError;
use std::time::Duration;

const MAGIC: &[u8; 4] = b"RDXI";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 6;
pub const KIND_VIEWPORT: u8 = 0x41;
pub const VIEWPORT_MESSAGE_LEN: usize = HEADER_LEN + 4;
pub const MAX_VIEWPORT_EDGE: u16 = 16384;
/// A new box must stay unchanged this long before the host applies it.
pub const SETTLE: Duration = Duration::from_millis(300);
/// Minimum time between applied changes after the first.
pub const MIN_INTERVAL: Duration = Duration::from_millis(500);

/// The viewer's requested capture box.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Viewport {
    /// No preference: capture at the display's native size.
    Native,
    /// The display area in device pixels, each edge 1..=`MAX_VIEWPORT_EDGE`.
    Pixels { width: u16, height: u16 },
}

impl Viewport {
    /// Width and height as sent, with 0 x 0 meaning native.
    pub fn edges(self) -> (u16, u16) {
        match self {
            Self::Native => (0, 0),
            Self::Pixels { width, height } => (width, height),
        }
    }
}

fn header() -> [u8; HEADER_LEN] {
    [
        MAGIC[0],
        MAGIC[1],
        MAGIC[2],
        MAGIC[3],
        VERSION,
        KIND_VIEWPORT,
    ]
}

pub fn encode(viewport: Viewport) -> [u8; VIEWPORT_MESSAGE_LEN] {
    let mut bytes = [0; VIEWPORT_MESSAGE_LEN];
    bytes[..HEADER_LEN].copy_from_slice(&header());
    let (width, height) = viewport.edges();
    bytes[HEADER_LEN..HEADER_LEN + 2].copy_from_slice(&width.to_be_bytes());
    bytes[HEADER_LEN + 2..].copy_from_slice(&height.to_be_bytes());
    bytes
}

/// Returns `None` when `bytes` is not a viewport packet and belongs to another consumer.
pub fn decode(bytes: &[u8]) -> Option<Result<Viewport, ParseError>> {
    if bytes.len() < HEADER_LEN || bytes[..HEADER_LEN] != header() {
        return None;
    }
    if bytes.len() != VIEWPORT_MESSAGE_LEN {
        return Some(Err(ParseError::Length));
    }
    let width = u16::from_be_bytes([bytes[HEADER_LEN], bytes[HEADER_LEN + 1]]);
    let height = u16::from_be_bytes([bytes[HEADER_LEN + 2], bytes[HEADER_LEN + 3]]);
    let edge = |value: u16| (1..=MAX_VIEWPORT_EDGE).contains(&value);
    Some(match (width, height) {
        (0, 0) => Ok(Viewport::Native),
        _ if edge(width) && edge(height) => Ok(Viewport::Pixels { width, height }),
        _ => Err(ParseError::Field),
    })
}

/// Decides when the host applies a requested viewport. The first request applies at once.
/// A later one applies after it stayed unchanged for `SETTLE`, and at least `MIN_INTERVAL`
/// after the previous applied change. Times are any monotonic clock.
#[derive(Default)]
pub struct ViewportPolicy {
    pending: Option<(Viewport, Duration)>,
    applied: Option<(Viewport, Duration)>,
}

impl ViewportPolicy {
    pub fn request(&mut self, viewport: Viewport, now: Duration) {
        let current = self.pending.or(self.applied).map(|(viewport, _)| viewport);
        if current != Some(viewport) {
            self.pending = Some((viewport, now));
        }
    }

    /// Returns the viewport to apply now, if any. Each is returned once.
    pub fn due(&mut self, now: Duration) -> Option<Viewport> {
        let (viewport, requested_at) = self.pending?;
        if let Some((applied, applied_at)) = self.applied {
            if applied == viewport {
                self.pending = None;
                return None;
            }
            if now < requested_at + SETTLE || now < applied_at + MIN_INTERVAL {
                return None;
            }
        }
        self.pending = None;
        self.applied = Some((viewport, now));
        Some(viewport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Viewport = Viewport::Pixels {
        width: 1236,
        height: 800,
    };

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn viewport_packets_round_trip_and_leave_other_packets_alone() {
        let bytes = encode(WINDOW);
        assert_eq!(bytes, *b"RDXI\x01\x41\x04\xd4\x03\x20");
        assert_eq!(decode(&bytes), Some(Ok(WINDOW)));
        assert_eq!(
            decode(&encode(Viewport::Native)),
            Some(Ok(Viewport::Native))
        );
        let largest = Viewport::Pixels {
            width: MAX_VIEWPORT_EDGE,
            height: 1,
        };
        assert_eq!(decode(&encode(largest)), Some(Ok(largest)));
        assert_eq!(decode(b"RDXI\x01\x40\x00"), None, "cursor mode");
        assert_eq!(decode(b"RDXI\x01\x02"), None, "input heartbeat");
        assert_eq!(decode(b"RDXI\x02\x41\x00\x01\x00\x01"), None);
        assert_eq!(decode(b"RDXI"), None);
    }

    #[test]
    fn malformed_viewport_packets_are_errors() {
        assert_eq!(decode(b"RDXI\x01\x41"), Some(Err(ParseError::Length)));
        assert_eq!(
            decode(b"RDXI\x01\x41\x04\xd4\x03"),
            Some(Err(ParseError::Length))
        );
        assert_eq!(
            decode(b"RDXI\x01\x41\x04\xd4\x03\x20\x00"),
            Some(Err(ParseError::Length))
        );
        for (width, height) in [(0u16, 800u16), (1236, 0), (16385, 800), (1236, u16::MAX)] {
            let mut bytes = encode(Viewport::Native);
            bytes[6..8].copy_from_slice(&width.to_be_bytes());
            bytes[8..].copy_from_slice(&height.to_be_bytes());
            assert_eq!(decode(&bytes), Some(Err(ParseError::Field)));
        }
    }

    #[test]
    fn the_first_request_applies_at_once_and_repeats_do_nothing() {
        let mut policy = ViewportPolicy::default();
        assert_eq!(policy.due(ms(0)), None);
        policy.request(WINDOW, ms(10));
        assert_eq!(policy.due(ms(10)), Some(WINDOW));
        assert_eq!(policy.due(ms(20)), None);
        policy.request(WINDOW, ms(2000));
        assert_eq!(policy.due(ms(5000)), None);
    }

    #[test]
    fn later_requests_wait_until_settled_and_rate_limited() {
        let mut policy = ViewportPolicy::default();
        policy.request(Viewport::Native, ms(0));
        assert_eq!(policy.due(ms(0)), Some(Viewport::Native));
        policy.request(WINDOW, ms(100));
        assert_eq!(policy.due(ms(399)), None, "unchanged for less than 300 ms");
        assert_eq!(
            policy.due(ms(499)),
            None,
            "under 500 ms since the last change"
        );
        assert_eq!(policy.due(ms(500)), Some(WINDOW));
        let smaller = Viewport::Pixels {
            width: 1000,
            height: 700,
        };
        policy.request(smaller, ms(550));
        assert_eq!(policy.due(ms(849)), None);
        assert_eq!(policy.due(ms(850)), None, "settled, but under 500 ms");
        assert_eq!(policy.due(ms(1000)), Some(smaller));
    }

    #[test]
    fn a_changing_request_restarts_the_settle_time() {
        let mut policy = ViewportPolicy::default();
        policy.request(Viewport::Native, ms(0));
        policy.due(ms(0));
        policy.request(WINDOW, ms(1000));
        policy.request(WINDOW, ms(1200));
        let resized = Viewport::Pixels {
            width: 1300,
            height: 800,
        };
        policy.request(resized, ms(1250));
        assert_eq!(policy.due(ms(1300)), None);
        assert_eq!(policy.due(ms(1549)), None);
        assert_eq!(policy.due(ms(1550)), Some(resized));
    }

    #[test]
    fn returning_to_the_applied_viewport_cancels_the_pending_change() {
        let mut policy = ViewportPolicy::default();
        policy.request(WINDOW, ms(0));
        policy.due(ms(0));
        policy.request(Viewport::Native, ms(1000));
        policy.request(WINDOW, ms(1100));
        assert_eq!(policy.due(ms(5000)), None);
    }
}
