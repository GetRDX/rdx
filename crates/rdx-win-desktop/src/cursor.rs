//! The Windows host pointer. DXGI duplication and BitBlt both capture the desktop without it,
//! so a viewer showing its local cursor needs nothing removed. For a viewer that asks for the
//! remote cursor (or never chose, the legacy behavior) the host composites the pointer into
//! each frame, and it sends cursor-aware viewers the pointer image so their local cursor
//! matches.

use rdx_input::cursor::{
    CursorImage, MAX_CURSOR_CSS_PIXELS, MAX_CURSOR_PIXELS, MAX_PNG_BYTES, MAX_SCALE,
};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BASE_DPI: u32 = 96;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// The system pointer in physical screen pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pointer {
    pub x: i32,
    pub y: i32,
    /// Identifies the current cursor image; it changes whenever the cursor changes.
    pub handle: u64,
    pub visible: bool,
}

/// A cursor image in straight-alpha BGRA rows, with its hotspot in pixels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorBitmap {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    /// Dots per inch the image was rendered for (96 at 100% scaling).
    pub dpi: u32,
    pub bgra: Vec<u8>,
}

/// Whether `length` bytes hold exactly `width` x `height` BGRA pixels.
fn holds_bgra(width: u32, height: u32, length: usize) -> bool {
    u64::from(width) * u64::from(height) * 4 == length as u64
}

impl CursorBitmap {
    fn is_complete(&self) -> bool {
        holds_bgra(self.width, self.height, self.bgra.len())
    }

    /// FNV-1a over everything the viewer sees, so an unchanged cursor is never re-sent.
    pub fn fingerprint(&self) -> u64 {
        let header = [
            self.width,
            self.height,
            self.hotspot_x,
            self.hotspot_y,
            self.dpi,
        ];
        header
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .chain(self.bgra.iter().copied())
            .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            })
    }

    /// Pixels per viewer point: the display scaling rounded to a whole factor, raised until
    /// the image fits the viewer's cursor size limit.
    pub fn scale(&self) -> u8 {
        let rounded = (self.dpi + BASE_DPI / 2) / BASE_DPI;
        let mut scale = rounded.clamp(1, u32::from(MAX_SCALE));
        let largest = self.width.max(self.height);
        while scale < u32::from(MAX_SCALE)
            && largest.div_ceil(scale) > u32::from(MAX_CURSOR_CSS_PIXELS)
        {
            scale += 1;
        }
        scale as u8
    }

    /// The image for a cursor-aware viewer, or `None` when it is outside the wire limits and
    /// the viewer should show its default arrow instead.
    pub fn image(&self) -> Option<CursorImage> {
        let pixels = |value: u32| {
            u16::try_from(value)
                .ok()
                .filter(|pixels| (1..=MAX_CURSOR_PIXELS).contains(pixels))
        };
        if !self.is_complete() {
            return None;
        }
        let image = CursorImage {
            width: pixels(self.width)?,
            height: pixels(self.height)?,
            hotspot_x: u16::try_from(self.hotspot_x).ok()?,
            hotspot_y: u16::try_from(self.hotspot_y).ok()?,
            scale: self.scale(),
            png: encode_png_within(self.width, self.height, &self.bgra, MAX_PNG_BYTES)?,
        };
        image.is_valid().then_some(image)
    }
}

/// `bgra`, `width` x `height` straight-alpha BGRA rows, as an RGBA PNG of at most `limit`
/// bytes; None when it would be longer.
pub(crate) fn encode_png_within(
    width: u32,
    height: u32,
    bgra: &[u8],
    limit: usize,
) -> Option<Vec<u8>> {
    let mut rows = Vec::with_capacity(bgra.len() + height as usize);
    for row in bgra.chunks_exact(width as usize * 4) {
        rows.push(0);
        for pixel in row.as_chunks::<4>().0 {
            rows.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&rows).ok()?;
    let compressed = encoder.finish().ok()?;
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = PNG_SIGNATURE.to_vec();
    for (kind, data) in [
        (b"IHDR", header.as_slice()),
        (b"IDAT", compressed.as_slice()),
        (b"IEND", &[][..]),
    ] {
        png.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(data);
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        png.extend_from_slice(&crc.sum().to_be_bytes());
        if png.len() > limit {
            return None;
        }
    }
    Some(png)
}

/// The pointer to draw into a frame: `x`/`y` is the hotspot in frame pixels.
#[derive(Clone, Debug)]
pub struct Overlay {
    pub cursor: Arc<CursorBitmap>,
    pub x: i32,
    pub y: i32,
}

impl PartialEq for Overlay {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cursor, &other.cursor) && self.x == other.x && self.y == other.y
    }
}

fn blend(source: u8, alpha: u8, target: u8) -> u8 {
    let alpha = u32::from(alpha);
    ((u32::from(source) * alpha + u32::from(target) * (255 - alpha) + 127) / 255) as u8
}

/// Blends the cursor into an opaque BGRA frame, clipped to the frame.
pub fn composite(frame: &mut [u8], width: u32, height: u32, overlay: &Overlay) {
    let cursor = &*overlay.cursor;
    if !holds_bgra(width, height, frame.len()) || !cursor.is_complete() {
        return;
    }
    let left = i64::from(overlay.x) - i64::from(cursor.hotspot_x);
    let top = i64::from(overlay.y) - i64::from(cursor.hotspot_y);
    for row in 0..cursor.height {
        let y = top + i64::from(row);
        if !(0..i64::from(height)).contains(&y) {
            continue;
        }
        for column in 0..cursor.width {
            let x = left + i64::from(column);
            if !(0..i64::from(width)).contains(&x) {
                continue;
            }
            let from = ((row * cursor.width + column) * 4) as usize;
            let source = &cursor.bgra[from..from + 4];
            let to = ((y as usize) * width as usize + x as usize) * 4;
            for channel in 0..3 {
                frame[to + channel] = blend(source[channel], source[3], frame[to + channel]);
            }
        }
    }
}

/// Minimum spacing of frames redrawn only because the pointer moved: the capture rate.
pub const REDRAW_INTERVAL: Duration = Duration::from_millis(33);

/// Draws the pointer into outgoing frames. Duplication reports pointer-only changes as no new
/// frame, so the last captured frame is kept clean and redrawn when the pointer moves, changes,
/// or disappears; a frame the viewer already holds never keeps a stale pointer.
#[derive(Default)]
pub struct Composer {
    clean: Option<Vec<u8>>,
    drawn: Option<Overlay>,
    drawn_at: Option<Instant>,
}

impl Composer {
    /// Draws the overlay into a newly captured frame, keeping a clean copy.
    pub fn frame(
        &mut self,
        bytes: &mut [u8],
        width: u32,
        height: u32,
        overlay: Option<&Overlay>,
        now: Instant,
    ) {
        // Reuse the clean buffer: a copy is taken of every captured frame.
        let clean = self.clean.get_or_insert_with(Vec::new);
        clean.clear();
        clean.extend_from_slice(bytes);
        if let Some(overlay) = overlay {
            composite(bytes, width, height, overlay);
        }
        self.drawn = overlay.cloned();
        self.drawn_at = Some(now);
    }

    /// A copy of the last captured frame with the current overlay, when it differs from the
    /// one last sent and the capture rate allows another frame.
    pub fn redraw(
        &mut self,
        width: u32,
        height: u32,
        overlay: Option<&Overlay>,
        now: Instant,
    ) -> Option<Vec<u8>> {
        if self.drawn.as_ref() == overlay
            || self
                .drawn_at
                .is_some_and(|drawn| now.saturating_duration_since(drawn) < REDRAW_INTERVAL)
        {
            return None;
        }
        let clean = self.clean.as_ref()?;
        if !holds_bgra(width, height, clean.len()) {
            return None;
        }
        let mut bytes = clean.clone();
        if let Some(overlay) = overlay {
            composite(&mut bytes, width, height, overlay);
        }
        self.drawn = overlay.cloned();
        self.drawn_at = Some(now);
        Some(bytes)
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct NativePointer {
    x: i32,
    y: i32,
    handle: u64,
    visible: i32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct NativeShape {
    width: u32,
    height: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    dpi: u32,
}

#[cfg(windows)]
unsafe extern "C" {
    fn rdx_cursor_pointer(pointer: *mut NativePointer) -> i32;
    fn rdx_cursor_shape(
        handle: u64,
        bgra: *mut u8,
        capacity: usize,
        shape: *mut NativeShape,
    ) -> i32;
}

/// The pointer, or `None` when Windows will not report it (for example on the secure desktop).
#[cfg(windows)]
pub fn pointer() -> Option<Pointer> {
    let mut native = NativePointer::default();
    // SAFETY: the native call writes only the provided struct.
    if unsafe { rdx_cursor_pointer(&mut native) } != 1 {
        return None;
    }
    Some(Pointer {
        x: native.x,
        y: native.y,
        handle: native.handle,
        visible: native.visible != 0,
    })
}

/// Renders the cursor `handle` names, or `None` when it is gone or larger than the wire allows.
#[cfg(windows)]
pub fn shape(handle: u64) -> Option<CursorBitmap> {
    let side = usize::from(MAX_CURSOR_PIXELS);
    let mut bgra = vec![0; side * side * 4];
    let mut native = NativeShape::default();
    // SAFETY: the native call writes at most `capacity` bytes and the provided struct.
    if unsafe { rdx_cursor_shape(handle, bgra.as_mut_ptr(), bgra.len(), &mut native) } != 1 {
        return None;
    }
    bgra.truncate(native.width as usize * native.height as usize * 4);
    Some(CursorBitmap {
        width: native.width,
        height: native.height,
        hotspot_x: native.hotspot_x,
        hotspot_y: native.hotspot_y,
        dpi: native.dpi,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_input::cursor::{MAX_PNG_BYTES, MAX_SCALE};
    use std::io::Read;

    const RED: [u8; 4] = [0, 0, 255, 255];
    const HALF_WHITE: [u8; 4] = [255, 255, 255, 128];
    const CLEAR: [u8; 4] = [9, 9, 9, 0];

    fn bitmap(width: u32, height: u32, pixel: [u8; 4]) -> CursorBitmap {
        CursorBitmap {
            width,
            height,
            hotspot_x: 0,
            hotspot_y: 0,
            dpi: 96,
            bgra: pixel.repeat((width * height) as usize),
        }
    }

    fn overlay(cursor: CursorBitmap, x: i32, y: i32) -> Overlay {
        Overlay {
            cursor: Arc::new(cursor),
            x,
            y,
        }
    }

    fn frame(width: u32, height: u32) -> Vec<u8> {
        [10, 20, 30, 255].repeat((width * height) as usize)
    }

    fn pixel(bytes: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * width + x) * 4) as usize;
        bytes[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn composite_blends_at_the_hotspot_and_clips_to_the_frame() {
        let mut cursor = bitmap(2, 2, RED);
        cursor.hotspot_x = 1;
        cursor.hotspot_y = 1;
        cursor.bgra[4..8].copy_from_slice(&HALF_WHITE);
        cursor.bgra[8..12].copy_from_slice(&CLEAR);
        let mut bytes = frame(3, 3);
        composite(&mut bytes, 3, 3, &overlay(cursor.clone(), 1, 1));
        assert_eq!(pixel(&bytes, 3, 0, 0), RED);
        assert_eq!(pixel(&bytes, 3, 1, 0), [133, 138, 143, 255]);
        assert_eq!(pixel(&bytes, 3, 0, 1), [10, 20, 30, 255]);
        assert_eq!(pixel(&bytes, 3, 2, 2), [10, 20, 30, 255]);

        let mut edge = frame(3, 3);
        composite(&mut edge, 3, 3, &overlay(cursor.clone(), 0, 0));
        let mut expected = frame(3, 3);
        expected[..4].copy_from_slice(&RED);
        assert_eq!(
            edge, expected,
            "only the bottom-right cursor pixel is on screen"
        );
        composite(&mut edge, 3, 3, &overlay(cursor.clone(), -5, 40));
        composite(&mut edge, 3, 3, &overlay(cursor, i32::MIN, i32::MAX));
        assert_eq!(edge, expected);
    }

    #[test]
    fn composite_ignores_mismatched_buffers() {
        let mut short = vec![0; 7];
        composite(&mut short, 3, 3, &overlay(bitmap(1, 1, RED), 0, 0));
        assert_eq!(short, vec![0; 7]);
        let mut cursor = bitmap(2, 2, RED);
        cursor.bgra.truncate(3);
        let mut bytes = frame(2, 2);
        composite(&mut bytes, 2, 2, &overlay(cursor, 0, 0));
        assert_eq!(bytes, frame(2, 2));
    }

    #[test]
    fn png_carries_rgba_rows_and_valid_chunks() {
        let mut cursor = bitmap(2, 1, RED);
        cursor.bgra[4..8].copy_from_slice(&HALF_WHITE);
        cursor.hotspot_x = 1;
        let image = cursor.image().expect("small cursor fits");
        assert_eq!(
            (image.width, image.height, image.hotspot_x, image.scale),
            (2, 1, 1, 1)
        );
        let png = &image.png;
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let ihdr = &png[8..8 + 25];
        assert_eq!(&ihdr[4..8], b"IHDR");
        assert_eq!(&ihdr[8..21], &[0, 0, 0, 2, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        let mut crc = flate2::Crc::new();
        crc.update(&ihdr[4..21]);
        assert_eq!(&ihdr[21..25], &crc.sum().to_be_bytes());
        let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&png[41..41 + idat_len])
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(raw, [0, 255, 0, 0, 255, 255, 255, 255, 128]);
        assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82]));
        assert!(image.is_valid());
    }

    #[test]
    fn scale_follows_display_scaling_within_wire_limits() {
        for (dpi, scale) in [(96, 1), (120, 1), (144, 2), (192, 2), (288, 3), (480, 4)] {
            let mut cursor = bitmap(32, 32, RED);
            cursor.dpi = dpi;
            assert_eq!(cursor.scale(), scale, "{dpi}");
        }
        let mut large = bitmap(256, 256, RED);
        large.dpi = 96;
        assert_eq!(
            large.scale(),
            2,
            "raised until the image fits 128 CSS pixels"
        );
        assert!(large.scale() <= MAX_SCALE);
    }

    #[test]
    fn images_outside_the_wire_limits_are_withheld() {
        assert!(bitmap(257, 1, RED).image().is_none());
        let mut noisy = bitmap(256, 256, RED);
        let mut state = 1u32;
        for byte in &mut noisy.bgra {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *byte = (state >> 16) as u8;
        }
        assert!(
            noisy.image().is_none(),
            "incompressible PNG over {MAX_PNG_BYTES} bytes"
        );
        let mut hotspot = bitmap(4, 4, RED);
        hotspot.hotspot_x = 4;
        assert!(hotspot.image().is_none());
    }

    #[test]
    fn fingerprint_changes_with_pixels_and_hotspot() {
        let cursor = bitmap(2, 2, RED);
        assert_eq!(cursor.fingerprint(), bitmap(2, 2, RED).fingerprint());
        let mut moved = cursor.clone();
        moved.hotspot_x = 1;
        assert_ne!(cursor.fingerprint(), moved.fingerprint());
        let mut recolored = cursor.clone();
        recolored.bgra[0] = 1;
        assert_ne!(cursor.fingerprint(), recolored.fingerprint());
    }

    #[test]
    fn composer_redraws_a_still_screen_only_when_the_overlay_changes() {
        let start = Instant::now();
        let later = |ms| start + Duration::from_millis(ms);
        let mut composer = Composer::default();
        let first = overlay(bitmap(1, 1, RED), 0, 0);
        let mut bytes = frame(2, 1);
        composer.frame(&mut bytes, 2, 1, Some(&first), start);
        assert_eq!(pixel(&bytes, 2, 0, 0), RED);
        assert_eq!(composer.redraw(2, 1, Some(&first), later(100)), None);

        let moved = Overlay {
            x: 1,
            ..first.clone()
        };
        assert_eq!(
            composer.redraw(2, 1, Some(&moved), later(10)),
            None,
            "redraws are paced to the capture rate"
        );
        let redrawn = composer.redraw(2, 1, Some(&moved), later(40)).unwrap();
        assert_eq!(
            pixel(&redrawn, 2, 0, 0),
            [10, 20, 30, 255],
            "drawn over the clean frame"
        );
        assert_eq!(pixel(&redrawn, 2, 1, 0), RED);

        let clean = composer
            .redraw(2, 1, None, later(80))
            .expect("hiding the cursor re-sends a clean frame");
        assert_eq!(clean, frame(2, 1));
        assert_eq!(composer.redraw(2, 1, None, later(200)), None);
        assert!(composer.redraw(2, 1, Some(&first), later(240)).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn the_standard_arrow_renders_within_wire_limits() {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn LoadCursorW(
                instance: *mut std::ffi::c_void,
                name: *const u16,
            ) -> *mut std::ffi::c_void;
        }
        const IDC_ARROW: usize = 32512;
        // SAFETY: a null instance with a predefined resource id loads a shared system cursor.
        let handle = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16) };
        assert!(!handle.is_null());
        let arrow = shape(handle as u64).expect("system arrow renders");
        assert!(arrow.width >= 16 && arrow.height >= 16);
        assert!(arrow.hotspot_x < arrow.width && arrow.hotspot_y < arrow.height);
        let alphas: Vec<u8> = arrow
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[3])
            .collect();
        assert!(alphas.contains(&255) && alphas.contains(&0));
        assert!(arrow.image().is_some());
        assert!(shape(0).is_none());
        let _ = pointer();
    }

    #[test]
    fn composer_without_a_frame_or_with_a_resized_one_draws_nothing() {
        let mut composer = Composer::default();
        let cursor = overlay(bitmap(1, 1, RED), 0, 0);
        assert_eq!(composer.redraw(2, 1, Some(&cursor), Instant::now()), None);
        let mut bytes = frame(2, 1);
        composer.frame(&mut bytes, 2, 1, None, Instant::now());
        assert_eq!(bytes, frame(2, 1));
        let later = Instant::now() + Duration::from_secs(1);
        assert_eq!(composer.redraw(3, 1, Some(&cursor), later), None);
    }
}

/// The native pointer painter on a software Direct3D device, which needs no display and runs
/// in session 0. The painter draws the duplication's pointer shapes into the Direct picture,
/// because duplication frames carry no pointer.
#[cfg(all(test, windows, feature = "test-input"))]
mod painter_tests {
    use std::ffi::c_void;

    /// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE_*`.
    const MONOCHROME: u32 = 1;
    const COLOR: u32 = 2;
    const MASKED_COLOR: u32 = 4;

    unsafe extern "C" {
        fn rdx_fixture_warp_device() -> *mut c_void;
        fn rdx_fixture_texture(
            device: *mut c_void,
            width: u32,
            height: u32,
            bgra: *const u8,
        ) -> *mut c_void;
        fn rdx_fixture_read(texture: *mut c_void, out: *mut u8, length: usize) -> i32;
        fn rdx_fixture_release(object: *mut c_void);
        fn rdx_pointer_painter_create(device: *mut c_void) -> *mut c_void;
        fn rdx_pointer_painter_set_shape(
            painter: *mut c_void,
            kind: u32,
            width: u32,
            height: u32,
            pitch: u32,
            bits: *const u8,
            length: usize,
        ) -> i32;
        fn rdx_pointer_painter_draw(
            painter: *mut c_void,
            target: *mut c_void,
            x: i32,
            y: i32,
        ) -> i32;
        fn rdx_pointer_painter_destroy(painter: *mut c_void);
    }

    const WIDTH: u32 = 10;
    const HEIGHT: u32 = 6;

    /// A picture whose every pixel differs, so a drawing at a wrong place or in a wrong
    /// channel order cannot match by accident. Pixels are B, G, R, A.
    fn background(x: u32, y: u32) -> [u8; 4] {
        [
            (x * 20 + 5) as u8,
            (y * 30 + 7) as u8,
            (100 + x + y) as u8,
            255,
        ]
    }

    struct Scene {
        device: *mut c_void,
        target: *mut c_void,
        painter: *mut c_void,
    }

    impl Scene {
        fn new() -> Self {
            let pixels: Vec<u8> = (0..HEIGHT)
                .flat_map(|y| (0..WIDTH).flat_map(move |x| background(x, y)))
                .collect();
            // SAFETY: plain creation calls; the results are checked before use.
            unsafe {
                let device = rdx_fixture_warp_device();
                assert!(!device.is_null(), "a software Direct3D device");
                let target = rdx_fixture_texture(device, WIDTH, HEIGHT, pixels.as_ptr());
                assert!(!target.is_null());
                let painter = rdx_pointer_painter_create(device);
                assert!(!painter.is_null(), "the painter opens on a software device");
                Self {
                    device,
                    target,
                    painter,
                }
            }
        }

        fn shape(&self, kind: u32, width: u32, height: u32, pitch: u32, bits: &[u8]) -> bool {
            // SAFETY: the painter is live and `bits` is a valid slice.
            unsafe {
                rdx_pointer_painter_set_shape(
                    self.painter,
                    kind,
                    width,
                    height,
                    pitch,
                    bits.as_ptr(),
                    bits.len(),
                ) == 1
            }
        }

        fn draw(&self, x: i32, y: i32) -> bool {
            // SAFETY: the painter and the target are live.
            unsafe { rdx_pointer_painter_draw(self.painter, self.target, x, y) == 1 }
        }

        fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
            let mut bytes = vec![0; (WIDTH * HEIGHT * 4) as usize];
            // SAFETY: the target is live and `bytes` has exactly its size.
            assert_eq!(
                unsafe { rdx_fixture_read(self.target, bytes.as_mut_ptr(), bytes.len()) },
                1
            );
            let at = ((y * WIDTH + x) * 4) as usize;
            bytes[at..at + 4].try_into().unwrap()
        }

        /// Every pixel that is not `drawn` still holds the background.
        fn assert_untouched_except(&self, drawn: &[(u32, u32)]) {
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    if !drawn.contains(&(x, y)) {
                        assert_eq!(self.pixel(x, y), background(x, y), "pixel {x},{y}");
                    }
                }
            }
        }
    }

    impl Drop for Scene {
        fn drop(&mut self) {
            // SAFETY: each object is released once.
            unsafe {
                rdx_pointer_painter_destroy(self.painter);
                rdx_fixture_release(self.target);
                rdx_fixture_release(self.device);
            }
        }
    }

    fn close(actual: [u8; 4], expected: [u8; 4], pixel: &str) {
        for channel in 0..4 {
            assert!(
                actual[channel].abs_diff(expected[channel]) <= 1,
                "{pixel}: {actual:?} against {expected:?}"
            );
        }
    }

    /// Straight alpha over the background: what a colour pointer means.
    fn over(background: [u8; 4], color: [u8; 3], alpha: u8) -> [u8; 4] {
        let mix = |under: u8, over: u8| {
            let alpha = f64::from(alpha) / 255.0;
            (f64::from(under) * (1.0 - alpha) + f64::from(over) * alpha).round() as u8
        };
        [
            mix(background[0], color[0]),
            mix(background[1], color[1]),
            mix(background[2], color[2]),
            255,
        ]
    }

    const COLOR_SHAPE: [u8; 24] = [
        // Row 0: opaque red, half white, fully transparent.
        0, 0, 255, 255, 255, 255, 255, 128, 9, 9, 9, 0, //
        // Row 1: opaque green, opaque blue, quarter black.
        0, 255, 0, 255, 255, 0, 0, 255, 0, 0, 0, 64,
    ];

    #[test]
    fn a_colour_pointer_blends_by_its_alpha_and_touches_nothing_else() {
        let scene = Scene::new();
        assert!(scene.shape(COLOR, 3, 2, 12, &COLOR_SHAPE));
        assert!(scene.draw(2, 1));
        assert_eq!(scene.pixel(2, 1), [0, 0, 255, 255]);
        close(
            scene.pixel(3, 1),
            over(background(3, 1), [255, 255, 255], 128),
            "half white",
        );
        assert_eq!(
            scene.pixel(4, 1),
            background(4, 1),
            "alpha 0 changes nothing"
        );
        assert_eq!(scene.pixel(2, 2), [0, 255, 0, 255]);
        assert_eq!(scene.pixel(3, 2), [255, 0, 0, 255]);
        close(
            scene.pixel(4, 2),
            over(background(4, 2), [0, 0, 0], 64),
            "quarter black",
        );
        scene.assert_untouched_except(&[(2, 1), (3, 1), (4, 1), (2, 2), (3, 2), (4, 2)]);
    }

    #[test]
    fn a_pointer_partly_off_the_picture_is_clipped_and_one_wholly_off_it_draws_nothing() {
        let scene = Scene::new();
        assert!(scene.shape(COLOR, 3, 2, 12, &COLOR_SHAPE));
        assert!(scene.draw(-1, -1));
        assert_eq!(scene.pixel(0, 0), [255, 0, 0, 255], "the shape's pixel 1,1");
        close(
            scene.pixel(1, 0),
            over(background(1, 0), [0, 0, 0], 64),
            "the shape's pixel 2,1",
        );
        scene.assert_untouched_except(&[(0, 0), (1, 0)]);

        assert!(scene.draw(WIDTH as i32 - 1, HEIGHT as i32 - 1));
        assert_eq!(scene.pixel(WIDTH - 1, HEIGHT - 1), [0, 0, 255, 255]);
        scene.assert_untouched_except(&[(0, 0), (1, 0), (WIDTH - 1, HEIGHT - 1)]);

        for (x, y) in [
            (50, 50),
            (-50, 2),
            (i32::MIN, i32::MAX),
            (i32::MAX, i32::MIN),
        ] {
            assert!(scene.draw(x, y), "{x},{y} is not a failure");
        }
        scene.assert_untouched_except(&[(0, 0), (1, 0), (WIDTH - 1, HEIGHT - 1)]);
    }

    #[test]
    fn a_monochrome_pointer_ands_then_xors_the_picture() {
        let scene = Scene::new();
        // Height 8 is the AND mask's four rows above the XOR mask's four: pixels 0 to 3 of row 0
        // are (AND, XOR) = (0, 0), (0, 1), (1, 0), (1, 1); every other pixel is (1, 0).
        let bits = [0x3f, 0xff, 0xff, 0xff, 0x50, 0x00, 0x00, 0x00];
        assert!(scene.shape(MONOCHROME, 8, 8, 1, &bits));
        assert!(scene.draw(1, 1));
        assert_eq!(scene.pixel(1, 1), [0, 0, 0, 255], "AND 0, XOR 0 is black");
        assert_eq!(
            scene.pixel(2, 1),
            [255, 255, 255, 255],
            "AND 0, XOR 1 is white"
        );
        assert_eq!(
            scene.pixel(3, 1),
            background(3, 1),
            "AND 1, XOR 0 leaves the picture"
        );
        let under = background(4, 1);
        assert_eq!(
            scene.pixel(4, 1),
            [!under[0], !under[1], !under[2], 255],
            "AND 1, XOR 1 inverts the picture"
        );
        scene.assert_untouched_except(&[(1, 1), (2, 1), (3, 1), (4, 1)]);
    }

    #[test]
    fn a_masked_colour_pointer_replaces_where_alpha_is_zero_and_xors_where_it_is_full() {
        let scene = Scene::new();
        let bits = [0x10, 0x20, 0x30, 0x00, 0xf0, 0x0f, 0xaa, 0xff];
        assert!(scene.shape(MASKED_COLOR, 2, 1, 8, &bits));
        assert!(scene.draw(3, 2));
        assert_eq!(scene.pixel(3, 2), [0x10, 0x20, 0x30, 255]);
        let under = background(4, 2);
        assert_eq!(
            scene.pixel(4, 2),
            [under[0] ^ 0xf0, under[1] ^ 0x0f, under[2] ^ 0xaa, 255]
        );
        scene.assert_untouched_except(&[(3, 2), (4, 2)]);
    }

    #[test]
    fn a_shape_that_does_not_fit_is_refused_and_the_previous_one_stays() {
        let scene = Scene::new();
        assert!(!scene.draw(0, 0), "nothing to draw before a shape arrives");
        scene.assert_untouched_except(&[]);

        let red = [0, 0, 255, 255];
        assert!(scene.shape(COLOR, 1, 1, 4, &red));
        let refused: [(u32, u32, u32, u32, &[u8]); 7] = [
            (COLOR, 0, 1, 4, &red),
            (COLOR, 257, 1, 1028, &[0; 1028]),
            (COLOR, 1, 0, 4, &red),
            (COLOR, 1, 1, 3, &red),
            (COLOR, 2, 2, 8, &[0; 15]),
            (3, 1, 1, 4, &red),
            (MONOCHROME, 8, 3, 1, &[0; 3]),
        ];
        for (kind, width, height, pitch, bits) in refused {
            assert!(
                !scene.shape(kind, width, height, pitch, bits),
                "kind {kind}, {width}x{height}, pitch {pitch}, {} bytes",
                bits.len()
            );
        }
        assert!(scene.draw(5, 3));
        assert_eq!(scene.pixel(5, 3), red, "the red pixel is still the shape");
    }

    #[test]
    fn a_new_shape_replaces_the_old_one() {
        let scene = Scene::new();
        assert!(scene.shape(COLOR, 1, 1, 4, &[0, 0, 255, 255]));
        assert!(scene.draw(0, 0));
        assert!(scene.shape(COLOR, 1, 1, 4, &[0, 255, 0, 255]));
        assert!(scene.draw(1, 0));
        assert_eq!(scene.pixel(0, 0), [0, 0, 255, 255]);
        assert_eq!(scene.pixel(1, 0), [0, 255, 0, 255]);
    }
}
