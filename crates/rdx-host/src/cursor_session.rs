//! Keeps a cursor-aware viewer's local cursor in step with the host cursor.

#[cfg(target_os = "macos")]
use rdx_input::cursor::MAX_PNG_BYTES;
use rdx_input::cursor::{decode_mode, CursorImage, CursorRelay};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, &'static str>;

/// A cursor sample: `None` when unchanged since the known hash, otherwise the new hash and
/// image, where a missing image means the viewer's default arrow.
pub type Sample = Option<(u64, Option<CursorImage>)>;

/// How long after a new shape its transfer may still wait for the relay's send budget.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
const TRANSFER_WINDOW: Duration = Duration::from_millis(1100);
/// How often an event-driven sender retries a transfer waiting for budget.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
const TRANSFER_POLL: Duration = Duration::from_millis(20);

#[derive(Default)]
pub struct HostCursor {
    /// The viewer's first offer advertised cursor messages.
    supported: bool,
    relay: CursorRelay,
    origin: Option<Instant>,
    /// When the latest new shape was observed.
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    changed_at: Option<Duration>,
}

impl HostCursor {
    fn now(&mut self) -> Duration {
        self.origin.get_or_insert_with(Instant::now).elapsed()
    }

    pub fn viewer_support(&mut self, supported: bool) {
        self.supported = supported;
    }

    pub fn connection_changed(&mut self, connected: bool) {
        if !connected {
            self.relay.stop();
        } else if self.supported && !self.relay.is_active() {
            let now = self.now();
            self.relay.start(now);
        }
    }

    #[cfg(target_os = "macos")]
    pub fn stop(&mut self) {
        self.supported = false;
        self.relay.stop();
    }

    /// Consumes a cursor mode packet from a cursor-aware viewer. Everything else, including
    /// such a packet from a viewer that never advertised support, belongs to input.
    pub fn intercept(&mut self, bytes: &[u8]) -> Result<bool> {
        if !self.supported {
            return Ok(false);
        }
        match decode_mode(bytes) {
            None => Ok(false),
            Some(Ok(mode)) => {
                self.relay.receive_mode(mode);
                Ok(true)
            }
            Some(Err(_)) => Err("cursor_mode_invalid"),
        }
    }

    pub fn next_message(&mut self) -> Option<Vec<u8>> {
        let now = self.now();
        self.relay.next_message(now)
    }

    /// Samples the cursor when due and reports whether the capture should draw it.
    pub fn tick(&mut self, sample: impl FnOnce(Option<u64>) -> Sample) -> bool {
        let now = self.now();
        if self.relay.sample_due(now) {
            if let Some((hash, image)) = sample(self.relay.known_hash()) {
                #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
                {
                    self.changed_at = Some(now);
                }
                self.relay.observe(hash, image);
            }
        }
        self.relay.draws_cursor()
    }

    /// Whether the capture should draw the host pointer into frames right now, without sampling.
    #[cfg(target_os = "linux")]
    pub fn draws_cursor(&self) -> bool {
        self.relay.draws_cursor()
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
impl HostCursor {
    /// How soon an event-driven sender must ask for messages again: the relay paces
    /// shape transfers by a byte budget, and nothing signals when budget returns.
    pub fn poll_within(&mut self) -> Option<Duration> {
        let now = self.now();
        self.poll_within_at(now)
    }

    fn poll_within_at(&self, now: Duration) -> Option<Duration> {
        self.changed_at
            .filter(|changed| self.relay.is_active() && now < *changed + TRANSFER_WINDOW)
            .map(|_| TRANSFER_POLL)
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct NativeImage {
    hash: u64,
    width: u32,
    height: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    scale: u32,
    png_length: usize,
}

#[cfg(target_os = "macos")]
const CURSOR_UNCHANGED: u32 = 0;
#[cfg(target_os = "macos")]
const CURSOR_CHANGED: u32 = 1;

#[cfg(target_os = "macos")]
extern "C" {
    #[cfg(test)]
    fn rdx_cursor_is_blank(rgba: *const u8, pixels: usize) -> i32;
    fn rdx_cursor_sample(
        has_known: i32,
        known_hash: u64,
        png: *mut u8,
        capacity: usize,
        image: *mut NativeImage,
    ) -> u32;
}

#[cfg(target_os = "macos")]
fn image(native: &NativeImage, mut png: Vec<u8>) -> Option<CursorImage> {
    png.truncate(native.png_length);
    let pixels = |value: u32| u16::try_from(value).ok();
    Some(CursorImage {
        png,
        width: pixels(native.width)?,
        height: pixels(native.height)?,
        hotspot_x: pixels(native.hotspot_x)?,
        hotspot_y: pixels(native.hotspot_y)?,
        scale: u8::try_from(native.scale).ok()?,
    })
}

#[cfg(target_os = "macos")]
/// Reads the system cursor. Must run on the main thread.
pub fn sample_system_cursor(known: Option<u64>) -> Sample {
    let mut png = vec![0; MAX_PNG_BYTES];
    let mut native = NativeImage::default();
    let status = unsafe {
        rdx_cursor_sample(
            i32::from(known.is_some()),
            known.unwrap_or(0),
            png.as_mut_ptr(),
            png.len(),
            &mut native,
        )
    };
    match status {
        CURSOR_UNCHANGED => None,
        CURSOR_CHANGED if native.png_length <= png.len() => {
            Some((native.hash, image(&native, png)))
        }
        _ => Some((0, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_input::cursor::{encode_mode, CursorMode};

    const HELLO: &[u8] = b"RDXI\x01\x81";

    fn shape() -> CursorImage {
        CursorImage {
            png: b"\x89PNG\r\n\x1a\nbody".to_vec(),
            width: 32,
            height: 32,
            hotspot_x: 1,
            hotspot_y: 2,
            scale: 2,
        }
    }

    fn connected() -> HostCursor {
        let mut cursor = HostCursor::default();
        cursor.viewer_support(true);
        cursor.connection_changed(true);
        assert_eq!(cursor.next_message().as_deref(), Some(HELLO));
        cursor
    }

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    #[test]
    fn a_new_shape_asks_for_short_polls_while_its_transfer_may_wait_for_budget() {
        let mut cursor = connected();
        assert_eq!(cursor.poll_within_at(Duration::ZERO), None);
        assert!(cursor.tick(|_| Some((7, Some(shape())))));
        let changed = cursor.changed_at.expect("change observed");
        assert_eq!(cursor.poll_within_at(changed), Some(TRANSFER_POLL));
        assert_eq!(cursor.poll_within_at(changed + TRANSFER_WINDOW), None);
        cursor.connection_changed(false);
        assert_eq!(
            cursor.poll_within_at(changed),
            None,
            "no viewer, no transfer"
        );
    }

    #[test]
    fn a_viewer_without_the_offer_marker_never_receives_cursor_messages() {
        let mut cursor = HostCursor::default();
        cursor.viewer_support(false);
        cursor.connection_changed(true);
        assert!(cursor.tick(|_| Some((1, Some(shape())))));
        assert!(cursor.next_message().is_none());
        assert_eq!(cursor.intercept(&encode_mode(CursorMode::Local)), Ok(false));
    }

    #[test]
    fn mode_packets_are_consumed_before_input_and_hide_the_captured_cursor() {
        let mut cursor = connected();
        assert!(cursor.tick(|_| None), "legacy drawing until a mode arrives");
        assert_eq!(cursor.intercept(&encode_mode(CursorMode::Local)), Ok(true));
        assert!(!cursor.tick(|_| None));
        assert_eq!(cursor.intercept(b"RDXI\x01\x04\x00\x01\x00\x01"), Ok(false));
        assert_eq!(
            cursor.intercept(b"RDXI\x01\x40\x07"),
            Err("cursor_mode_invalid")
        );
        cursor.connection_changed(false);
        assert!(cursor.tick(|_| None), "a lost viewer restores drawing");
    }

    #[test]
    fn samples_carry_the_known_hash_and_yield_shapes() {
        let mut cursor = connected();
        let mut seen = None;
        cursor.tick(|known| {
            seen = Some(known);
            Some((5, Some(shape())))
        });
        assert_eq!(seen, Some(None));
        let message = cursor.next_message().expect("shape chunk");
        assert_eq!(&message[..6], b"RDXI\x01\x82");
        cursor.tick(|_| panic!("the next sample waits for the interval"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_images_outside_wire_ranges_are_rejected() {
        let native = NativeImage {
            width: 70_000,
            height: 1,
            scale: 1,
            png_length: 2,
            ..NativeImage::default()
        };
        assert!(image(&native, vec![1, 2, 3]).is_none());
        let native = NativeImage {
            width: 1,
            height: 1,
            scale: 1,
            png_length: 2,
            ..NativeImage::default()
        };
        assert_eq!(image(&native, vec![1, 2, 3]).unwrap().png, vec![1, 2]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_fully_transparent_cursor_image_counts_as_blank() {
        let blank =
            |rgba: &[u8]| unsafe { rdx_cursor_is_blank(rgba.as_ptr(), rgba.len() / 4) } != 0;
        let mut rgba = vec![0u8; 4 * 16];
        assert!(
            blank(&rgba),
            "no visible pixel leaves the viewer its default arrow"
        );
        rgba[4 * 15 + 3] = 1;
        assert!(!blank(&rgba), "one faint pixel is still the host's shape");
        rgba[4 * 15 + 3] = 0;
        rgba[0] = 0xff;
        assert!(blank(&rgba), "colour without alpha is invisible");
        assert!(unsafe { rdx_cursor_is_blank(std::ptr::null(), 4) } != 0);
    }
}
