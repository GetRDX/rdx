//! The X11 pointer in a Linux host's Direct session (docs/direct.md §23.7). `GetImage` captures
//! the screen without the pointer, so the capture reads it through XFixes with each frame
//! (`rdx_x11::CursorSample`). A viewer that settled `cursor` draws its own local pointer and is
//! sent the pointer's image to draw it with; while it asks for the remote pointer, and for a
//! viewer that did not settle `cursor`, the host draws the pointer into the picture.
//!
//! The PNG and the blend follow the Windows host's (`rdx_win_desktop::cursor`).

use rdx_input::cursor::{CursorImage, MAX_CURSOR_CSS_PIXELS, MAX_PNG_BYTES, MAX_SCALE};
use rdx_x11::CursorSample;
use std::io::Write;

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// The relay's key for a pointer image: its X serial, kept apart from 0, which stands for no
/// image (the viewer's default arrow).
pub(crate) fn key(sample: Option<&CursorSample>) -> u64 {
    sample.map_or(0, |sample| (1 << 32) | u64::from(sample.serial()))
}

/// What the relay is told of the pointer when it asks with the key it knows: None when that is
/// still the pointer, else the new key and the image a viewer draws, None for its default arrow
/// (no pointer, or one outside the wire's limits).
pub(crate) fn sample(
    known: Option<u64>,
    sample: Option<&CursorSample>,
) -> Option<(u64, Option<CursorImage>)> {
    let key = key(sample);
    if known == Some(key) {
        return None;
    }
    Some((key, sample.and_then(image)))
}

/// The pointer as a viewer's cursor image, or None when it is outside the wire's limits.
fn image(sample: &CursorSample) -> Option<CursorImage> {
    let (width, height) = sample.dimensions();
    let (hotspot_x, hotspot_y) = sample.hotspot();
    let largest = width.max(height);
    let scale = (1..=MAX_SCALE)
        .find(|scale| largest.div_ceil(u16::from(*scale)) <= MAX_CURSOR_CSS_PIXELS)?;
    let image = CursorImage {
        png: png_within(
            u32::from(width),
            u32::from(height),
            sample.bgra(),
            MAX_PNG_BYTES,
        )?,
        width,
        height,
        hotspot_x,
        hotspot_y,
        scale,
    };
    image.is_valid().then_some(image)
}

/// `bgra`, straight-alpha BGRA rows, as an RGBA PNG of at most `limit` bytes.
fn png_within(width: u32, height: u32, bgra: &[u8], limit: usize) -> Option<Vec<u8>> {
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

fn blend(source: u8, alpha: u8, target: u8) -> u8 {
    let alpha = u32::from(alpha);
    ((u32::from(source) * alpha + u32::from(target) * (255 - alpha) + 127) / 255) as u8
}

/// Blends the pointer into an opaque BGRA picture of `width` x `height`, its hotspot at the
/// sample's position, clipped to the picture.
pub(crate) fn composite(frame: &mut [u8], width: u32, height: u32, sample: &CursorSample) {
    if frame.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return;
    }
    let (cursor_width, cursor_height) = sample.dimensions();
    let (hotspot_x, hotspot_y) = sample.hotspot();
    let (x, y) = sample.position();
    let left = i64::from(x) - i64::from(hotspot_x);
    let top = i64::from(y) - i64::from(hotspot_y);
    let bgra = sample.bgra();
    for row in 0..i64::from(cursor_height) {
        let target_y = top + row;
        if !(0..i64::from(height)).contains(&target_y) {
            continue;
        }
        for column in 0..i64::from(cursor_width) {
            let target_x = left + column;
            if !(0..i64::from(width)).contains(&target_x) {
                continue;
            }
            let from = ((row * i64::from(cursor_width) + column) * 4) as usize;
            let source = &bgra[from..from + 4];
            let to = ((target_y as usize) * width as usize + target_x as usize) * 4;
            for channel in 0..3 {
                frame[to + channel] = blend(source[channel], source[3], frame[to + channel]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2x2 pointer: opaque red at its top left, the rest clear, hotspot at its top left.
    fn pointer(serial: u32, position: (i16, i16)) -> CursorSample {
        let mut bgra = vec![0u8; 16];
        bgra[..4].copy_from_slice(&[0, 0, 255, 255]);
        CursorSample::from_bgra(serial, position, 2, 2, (0, 0), bgra).unwrap()
    }

    /// The relay is told of a new pointer once, by its serial; the same serial again is no
    /// change wherever the pointer is, and no pointer is the default arrow.
    #[test]
    fn the_relay_hears_of_each_pointer_image_once() {
        let first = pointer(7, (1, 1));
        let (key_first, image) = sample(None, Some(&first)).unwrap();
        let image = image.unwrap();
        assert!(image.is_valid());
        assert_eq!((image.width, image.height, image.scale), (2, 2, 1));
        assert!(sample(Some(key_first), Some(&pointer(7, (5, 5)))).is_none());
        let (key_second, _) = sample(Some(key_first), Some(&pointer(8, (1, 1)))).unwrap();
        assert_ne!(key_second, key_first);
        assert_eq!(sample(Some(key_second), None), Some((0, None)));
        assert!(sample(Some(0), None).is_none());
    }

    /// The pointer is blended at its hotspot and clipped to the picture; a picture of
    /// another size is left alone.
    #[test]
    fn the_pointer_is_drawn_at_its_hotspot_and_clipped() {
        let mut frame = vec![9u8; 3 * 2 * 4];
        composite(&mut frame, 3, 2, &pointer(1, (2, 1)));
        let pixel = |frame: &[u8], x: usize, y: usize| frame[(y * 3 + x) * 4..][..3].to_vec();
        assert_eq!(pixel(&frame, 2, 1), [0, 0, 255]);
        assert_eq!(pixel(&frame, 1, 1), [9, 9, 9]);
        assert_eq!(pixel(&frame, 2, 0), [9, 9, 9]);
        let mut wrong = vec![9u8; 5];
        composite(&mut wrong, 3, 2, &pointer(1, (0, 0)));
        assert_eq!(wrong, [9; 5]);
        let mut off = vec![9u8; 3 * 2 * 4];
        composite(&mut off, 3, 2, &pointer(1, (-5, 9)));
        assert_eq!(off, vec![9u8; 3 * 2 * 4]);
    }

    /// A pointer larger than a viewer's cursor at one pixel per point is sent at a scale that
    /// fits.
    #[test]
    fn a_large_pointer_is_sent_at_a_scale_that_fits() {
        let side = 200;
        let bgra = vec![255u8; usize::from(side) * usize::from(side) * 4];
        let large = CursorSample::from_bgra(1, (0, 0), side, side, (0, 0), bgra).unwrap();
        let image = image(&large).unwrap();
        assert_eq!(image.scale, 2);
        assert!(image.is_valid());
    }
}
