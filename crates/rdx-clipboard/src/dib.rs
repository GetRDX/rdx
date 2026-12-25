//! A picture between PNG, as it crosses the session, and a device-independent bitmap, as
//! most Windows programs paste one (`CF_DIB`). Pure: nothing here touches a clipboard, so it
//! is tested on every platform.
//!
//! A bitmap holds 24 or 32 bits a pixel, uncompressed or with the usual BGRA bit fields; any
//! other kind is not converted, and the caller keeps to the PNG alone.

use std::io::Cursor;

/// The most pixels converted either way: 32 million, about 128 MiB at four bytes a pixel, so
/// that a picture at the PNG limit cannot make a conversion take gigabytes.
pub const MAX_PIXELS: u64 = 32 * 1024 * 1024;

const HEADER: usize = 40;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;
const RED: u32 = 0x00ff_0000;
const GREEN: u32 = 0x0000_ff00;
const BLUE: u32 = 0x0000_00ff;

/// A `CF_DIB` of `png`: a 40-byte header, then 32-bit BGRA rows from the bottom up. None
/// for a PNG that does not decode or holds more than [`MAX_PIXELS`].
pub fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(png),
        png::Limits {
            bytes: usize::try_from(MAX_PIXELS * 4).ok()?,
        },
    );
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (canvas_width, canvas_height) = {
        let info = reader.info();
        (info.width, info.height)
    };
    if canvas_width == 0
        || canvas_height == 0
        || u64::from(canvas_width) * u64::from(canvas_height) > MAX_PIXELS
    {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    // Reject APNG sub-frames whose dimensions diverge from the IHDR canvas rather than
    // indexing past the decoded frame or producing a corrupted DIB.
    if frame.width != canvas_width || frame.height != canvas_height {
        return None;
    }
    let channels = match frame.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return None,
    };
    let (columns, rows) = (
        usize::try_from(frame.width).ok()?,
        usize::try_from(frame.height).ok()?,
    );
    let row_bytes = columns.checked_mul(channels)?;
    let frame_bytes = frame.buffer_size();
    if row_bytes > frame.line_size
        || frame.line_size.checked_mul(rows)? > frame_bytes
        || frame_bytes > pixels.len()
    {
        return None;
    }
    let dib_pixels = columns.checked_mul(rows)?.checked_mul(4)?;
    let mut dib = Vec::with_capacity(HEADER.checked_add(dib_pixels)?);
    dib.extend_from_slice(&(HEADER as u32).to_le_bytes());
    dib.extend_from_slice(&i32::try_from(frame.width).ok()?.to_le_bytes());
    dib.extend_from_slice(&i32::try_from(frame.height).ok()?.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&BI_RGB.to_le_bytes());
    dib.extend_from_slice(&u32::try_from(dib_pixels).ok()?.to_le_bytes());
    // Resolution, colours used and colours important: none said.
    dib.extend_from_slice(&[0; 16]);
    for row in (0..rows).rev() {
        let line = pixels.get(row * frame.line_size..)?.get(..row_bytes)?;
        for pixel in line.chunks_exact(channels) {
            let (red, green, blue, alpha) = match *pixel {
                [gray] => (gray, gray, gray, 255),
                [gray, alpha] => (gray, gray, gray, alpha),
                [red, green, blue] => (red, green, blue, 255),
                [red, green, blue, alpha] => (red, green, blue, alpha),
                _ => return None,
            };
            dib.extend_from_slice(&[blue, green, red, alpha]);
        }
    }
    Some(dib)
}

/// A PNG of `dib`, a `CF_DIB` or `CF_DIBV5`. None for a bitmap of another kind than 24 or
/// 32 bits a pixel with the usual channels, for one that is cut short, and for one of more
/// than [`MAX_PIXELS`]. A 32-bit bitmap whose alpha is zero everywhere is opaque, as Windows
/// programs that write no alpha mean it.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?))
    };
    let header = usize::try_from(word(0)?).ok()?;
    if header < HEADER {
        return None;
    }
    let width = i32::from_le_bytes(dib.get(4..8)?.try_into().ok()?);
    let height = i32::from_le_bytes(dib.get(8..12)?.try_into().ok()?);
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = word(16)?;
    let (columns, rows) = (usize::try_from(width).ok()?, height.unsigned_abs() as usize);
    if columns == 0 || rows == 0 || (columns as u64) * (rows as u64) > MAX_PIXELS {
        return None;
    }
    let mut start = header;
    match (bits, compression) {
        (24 | 32, BI_RGB) => {}
        (32, BI_BITFIELDS | BI_ALPHABITFIELDS) => {
            // A version 4 or 5 header holds its masks; a plain one has them after it.
            let masks = if header == HEADER {
                start += if compression == BI_ALPHABITFIELDS {
                    16
                } else {
                    12
                };
                HEADER
            } else {
                HEADER
            };
            if (word(masks)?, word(masks + 4)?, word(masks + 8)?) != (RED, GREEN, BLUE) {
                return None;
            }
        }
        _ => return None,
    }
    let bytes_per_pixel = usize::from(bits / 8);
    let stride = (columns * usize::from(bits)).div_ceil(32) * 4;
    let pixels = dib.get(start..start.checked_add(stride.checked_mul(rows)?)?)?;
    let is_top_down = height < 0;
    let has_alpha = bits == 32
        && pixels.chunks_exact(stride).any(|row| {
            row[..columns * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0)
        });
    let mut rgba = Vec::with_capacity(columns * rows * 4);
    for row in 0..rows {
        let source = if is_top_down { row } else { rows - 1 - row };
        let line = &pixels[source * stride..][..columns * bytes_per_pixel];
        for pixel in line.chunks_exact(bytes_per_pixel) {
            let alpha = if has_alpha { pixel[3] } else { 255 };
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
        }
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, columns as u32, rows as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }
    Some(png)
}

/// The length of the PNG at the start of `bytes`, through its `IEND` chunk. A Windows
/// clipboard allocation can be longer than what a program put in it, and the session takes
/// a PNG only with nothing after its end. None where no whole PNG starts there.
pub fn png_length(bytes: &[u8]) -> Option<usize> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.get(..SIGNATURE.len())? != SIGNATURE {
        return None;
    }
    let mut offset = SIGNATURE.len();
    loop {
        let length = u32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
        let name = bytes.get(offset + 4..offset + 8)?;
        let next = offset
            .checked_add(12)?
            .checked_add(usize::try_from(length).ok()?)?;
        if next > bytes.len() {
            return None;
        }
        if name == b"IEND" {
            return Some(next);
        }
        offset = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_of(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
        drop(writer);
        png
    }

    fn rgba_of(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(frame.color_type, png::ColorType::Rgba);
        pixels.truncate(frame.buffer_size());
        (frame.width, frame.height, pixels)
    }

    /// Two pixels across, two down: red, green over blue, half-clear white.
    const RGBA: [u8; 16] = [
        255, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 255, 128,
    ];

    /// A PNG becomes a bottom-up BGRA bitmap and back with every pixel and its alpha.
    #[test]
    fn a_picture_goes_to_a_bitmap_and_back_unchanged() {
        let png = png_of(2, 2, png::ColorType::Rgba, &RGBA);
        let dib = png_to_dib(&png).unwrap();
        assert_eq!(dib.len(), HEADER + 16);
        assert_eq!(&dib[0..4], &40u32.to_le_bytes());
        assert_eq!(&dib[14..16], &32u16.to_le_bytes());
        // The bottom row comes first: blue, then half-clear white.
        assert_eq!(
            &dib[HEADER..HEADER + 8],
            &[255, 0, 0, 255, 255, 255, 255, 128]
        );
        assert_eq!(rgba_of(&dib_to_png(&dib).unwrap()), (2, 2, RGBA.to_vec()));
    }

    /// Gray and RGB pictures are widened to four channels, opaque.
    #[test]
    fn gray_and_rgb_pictures_become_opaque_bgra() {
        let gray = png_of(1, 1, png::ColorType::Grayscale, &[7]);
        assert_eq!(&png_to_dib(&gray).unwrap()[HEADER..], &[7, 7, 7, 255]);
        let rgb = png_of(1, 1, png::ColorType::Rgb, &[1, 2, 3]);
        assert_eq!(&png_to_dib(&rgb).unwrap()[HEADER..], &[3, 2, 1, 255]);
    }

    fn header(width: i32, height: i32, bits: u16, compression: u32) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&width.to_le_bytes());
        dib.extend_from_slice(&height.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&bits.to_le_bytes());
        dib.extend_from_slice(&compression.to_le_bytes());
        dib.extend_from_slice(&[0; 20]);
        dib
    }

    /// A 24-bit bitmap pads its rows to four bytes, and one written top-down keeps its order;
    /// a 32-bit one with no alpha anywhere is opaque.
    #[test]
    fn padded_top_down_and_alpha_free_bitmaps_read_as_drawn() {
        let mut dib = header(1, -2, 24, BI_RGB);
        dib.extend_from_slice(&[3, 2, 1, 0, 6, 5, 4, 0]);
        let (_, _, rgba) = rgba_of(&dib_to_png(&dib).unwrap());
        assert_eq!(rgba, [1, 2, 3, 255, 4, 5, 6, 255]);

        let mut dib = header(1, 1, 32, BI_BITFIELDS);
        for mask in [RED, GREEN, BLUE] {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.extend_from_slice(&[9, 8, 7, 0]);
        let (_, _, rgba) = rgba_of(&dib_to_png(&dib).unwrap());
        assert_eq!(rgba, [7, 8, 9, 255]);
    }

    /// A PNG is cut at the end of its `IEND`, and bytes with no whole PNG give no length.
    #[test]
    fn a_picture_is_cut_where_it_ends() {
        let png = png_of(1, 1, png::ColorType::Rgb, &[1, 2, 3]);
        let mut padded = png.clone();
        padded.extend_from_slice(&[0; 13]);
        assert_eq!(png_length(&padded), Some(png.len()));
        assert_eq!(png_length(&png), Some(png.len()));
        assert_eq!(png_length(&png[..png.len() - 1]), None);
        assert_eq!(png_length(b"not a png at all"), None);
    }

    /// What this cannot convert is refused, never guessed: a palette, other masks, a bitmap
    /// cut short, a header that is too small, a picture above the pixel limit, and bytes that
    /// are not a PNG.
    #[test]
    fn what_cannot_be_converted_is_refused() {
        let mut palette = header(1, 1, 8, BI_RGB);
        palette.extend_from_slice(&[0; 8]);
        assert!(dib_to_png(&palette).is_none());
        let mut masks = header(1, 1, 32, BI_BITFIELDS);
        for mask in [BLUE, GREEN, RED] {
            masks.extend_from_slice(&mask.to_le_bytes());
        }
        masks.extend_from_slice(&[0; 4]);
        assert!(dib_to_png(&masks).is_none());
        let short = header(2, 2, 32, BI_RGB);
        assert!(dib_to_png(&short).is_none());
        assert!(dib_to_png(&[0; 12]).is_none());
        let huge = header(8192, 8192, 32, BI_RGB);
        assert!(dib_to_png(&huge).is_none());
        assert!(png_to_dib(b"not a png").is_none());
    }

    fn crc32(parts: &[&[u8]]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for part in parts {
            for &byte in *part {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
        }
        !crc
    }

    fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&[tag, data]).to_be_bytes());
    }

    fn extract_idat(png: &[u8]) -> Vec<u8> {
        let mut offset = 8;
        while offset + 12 <= png.len() {
            let len = u32::from_be_bytes(png[offset..offset + 4].try_into().unwrap()) as usize;
            let tag = &png[offset + 4..offset + 8];
            let data = &png[offset + 8..offset + 8 + len];
            if tag == b"IDAT" {
                return data.to_vec();
            }
            offset += 12 + len;
        }
        panic!("missing IDAT chunk");
    }

    /// An APNG whose first `fcTL` sub-frame is smaller than its `IHDR` canvas must be rejected
    /// cleanly without panicking or producing a corrupted `CF_DIB`, while a 16-bit PNG
    /// normalized by `normalize_to_color8()` still converts using `OutputInfo`'s dimensions and
    /// `line_size`.
    #[test]
    fn apng_with_subframe_dimension_mismatch_is_rejected() {
        for (color, color_byte, pixel) in [
            (png::ColorType::Rgba, 6u8, &[10u8, 20, 30, 255][..]),
            (png::ColorType::Rgb, 2u8, &[10u8, 20, 30][..]),
        ] {
            let one_by_one = png_of(1, 1, color, pixel);
            let idat = extract_idat(&one_by_one);

            let mut apng = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            let mut ihdr = Vec::new();
            ihdr.extend_from_slice(&4u32.to_be_bytes());
            ihdr.extend_from_slice(&4u32.to_be_bytes());
            ihdr.extend_from_slice(&[8, color_byte, 0, 0, 0]);
            push_chunk(&mut apng, b"IHDR", &ihdr);

            let mut actl = Vec::new();
            actl.extend_from_slice(&1u32.to_be_bytes());
            actl.extend_from_slice(&0u32.to_be_bytes());
            push_chunk(&mut apng, b"acTL", &actl);

            let mut fctl = Vec::new();
            fctl.extend_from_slice(&0u32.to_be_bytes()); // sequence_number
            fctl.extend_from_slice(&1u32.to_be_bytes()); // width (smaller than IHDR 4)
            fctl.extend_from_slice(&1u32.to_be_bytes()); // height (smaller than IHDR 4)
            fctl.extend_from_slice(&0u32.to_be_bytes()); // x_offset
            fctl.extend_from_slice(&0u32.to_be_bytes()); // y_offset
            fctl.extend_from_slice(&1u16.to_be_bytes()); // delay_num
            fctl.extend_from_slice(&10u16.to_be_bytes()); // delay_den
            fctl.extend_from_slice(&[0, 0]); // dispose_op, blend_op
            push_chunk(&mut apng, b"fcTL", &fctl);
            push_chunk(&mut apng, b"IDAT", &idat);
            push_chunk(&mut apng, b"IEND", &[]);

            // Self-check our CRC implementation against png::Encoder's IHDR CRC.
            assert_eq!(
                crc32(&[&one_by_one[12..29]]).to_be_bytes(),
                one_by_one[29..33]
            );
            assert!(png_to_dib(&apng).is_none());
        }

        // Verify 16-bit PNGs normalized to 8-bit via `normalize_to_color8()` convert cleanly
        // using `next_frame()`'s `OutputInfo` (`width`, `height`, `line_size`).
        let mut sixteen_bit = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut sixteen_bit, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[0xaa, 0xaa, 0xbb, 0xbb, 0xcc, 0xcc, 0xff, 0xff])
                .unwrap();
        }
        assert_eq!(
            &png_to_dib(&sixteen_bit).unwrap()[HEADER..],
            &[0xcc, 0xbb, 0xaa, 0xff]
        );
    }
}
