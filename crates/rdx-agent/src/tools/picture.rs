//! Pixels: cropping and shrinking a decoded picture, encoding it, and a coarse print of it
//! that tells a real change from encoding noise.

use std::ops::Range;

use crate::driver::Frame;

/// A rectangle of picture pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Rect {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Rect {
    pub(super) fn whole(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

/// RGB pixels, row by row.
pub(super) struct Image {
    pub(super) width: u32,
    pub(super) height: u32,
    rgb: Vec<u8>,
}

/// A driver that hands over a buffer of the wrong size would make every read below wrong.
pub(super) fn check(frame: &Frame) -> Result<(), String> {
    let expected = u64::from(frame.width) * u64::from(frame.height) * 4;
    if frame.width == 0 || frame.height == 0 || frame.rgba.len() as u64 != expected {
        return Err("The session's picture is not readable.".into());
    }
    Ok(())
}

/// Verifies `frame`'s pixel buffer is valid and `rect` lies wholly inside `frame`.
pub(super) fn check_rect(frame: &Frame, rect: Rect) -> Result<(), String> {
    check(frame)?;
    let inside = rect.width > 0
        && rect.height > 0
        && u64::from(rect.x) + u64::from(rect.width) <= u64::from(frame.width)
        && u64::from(rect.y) + u64::from(rect.height) <= u64::from(frame.height);
    if !inside {
        return Err("The host's picture is not the size it declared.".into());
    }
    Ok(())
}

/// The size that fits `width` by `height` inside `max_edge`, never larger than it was.
pub(super) fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_edge {
        return (width, height);
    }
    let factor = f64::from(max_edge) / f64::from(longest);
    let scaled = |side: u32| ((f64::from(side) * factor).round() as u32).max(1);
    (scaled(width), scaled(height))
}

/// The source pixels each of `out` output pixels covers, along a side of `length` pixels
/// that starts at `origin`: never empty, and together they cover the side once.
fn spans(out: u32, length: u32, origin: u32) -> Vec<Range<usize>> {
    (0..out)
        .map(|index| {
            let start = u64::from(index) * u64::from(length) / u64::from(out);
            let end = (u64::from(index + 1) * u64::from(length) / u64::from(out)).max(start + 1);
            (u64::from(origin) + start) as usize..(u64::from(origin) + end) as usize
        })
        .collect()
}

/// `rect` of `frame` averaged down to `size`, as RGB: each output pixel is the mean of the
/// source pixels it covers, which keeps thin text legible where picking pixels would drop it.
/// Each source row is read once, so the cost is one pass over `rect` whatever the size.
fn averaged(frame: &Frame, rect: Rect, size: (u32, u32)) -> Vec<u8> {
    let (out_width, out_height) = size;
    let stride = frame.width as usize * 4;
    let mut rgb = Vec::with_capacity(out_width as usize * out_height as usize * 3);
    if size == (rect.width, rect.height) {
        let columns = rect.x as usize * 4..(rect.x + rect.width) as usize * 4;
        for row in rect.y as usize..(rect.y + rect.height) as usize {
            let line = &frame.rgba[row * stride..][columns.clone()];
            for pixel in line.as_chunks::<4>().0 {
                rgb.extend_from_slice(&pixel[..3]);
            }
        }
        return rgb;
    }
    let columns = spans(out_width, rect.width, rect.x);
    let mut sums = vec![0u64; out_width as usize * 3];
    for rows in spans(out_height, rect.height, rect.y) {
        sums.fill(0);
        for row in rows.clone() {
            let line = &frame.rgba[row * stride..][..stride];
            for (sum, span) in sums.as_chunks_mut::<3>().0.iter_mut().zip(&columns) {
                let pixels = &line[span.start * 4..span.end * 4];
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                let mut at = 0;
                while at < pixels.len() {
                    r += u32::from(pixels[at]);
                    g += u32::from(pixels[at + 1]);
                    b += u32::from(pixels[at + 2]);
                    at += 4;
                }
                sum[0] += u64::from(r);
                sum[1] += u64::from(g);
                sum[2] += u64::from(b);
            }
        }
        for (sum, span) in sums.as_chunks::<3>().0.iter().zip(&columns) {
            let count = (rows.len() * span.len()) as u64;
            rgb.extend(sum.iter().map(|total| (total / count) as u8));
        }
    }
    rgb
}

/// `rect` of `frame`, shrunk to fit `max_edge`. `rect` lies inside the frame.
pub(super) fn scaled(frame: &Frame, rect: Rect, max_edge: u32) -> Image {
    let (width, height) = fit(rect.width, rect.height, max_edge);
    let rgb = averaged(frame, rect, (width, height));
    Image { width, height, rgb }
}

pub(super) fn png(image: &Image) -> Result<Vec<u8>, String> {
    encode_png(image, false)
}

/// The same, naming sRGB: a host's native stills are in it, so what is cut or scaled from
/// one says so too.
pub(super) fn png_srgb(image: &Image) -> Result<Vec<u8>, String> {
    encode_png(image, true)
}

fn encode_png(image: &Image, is_srgb: bool) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width, image.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    if is_srgb {
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    }
    let failed =
        |error: png::EncodingError| format!("The screenshot could not be encoded: {error}");
    let mut writer = encoder.write_header().map_err(failed)?;
    writer.write_image_data(&image.rgb).map_err(failed)?;
    writer.finish().map_err(failed)?;
    Ok(bytes)
}

const JPEG_QUALITY: u8 = 80;

pub(super) fn jpeg(image: &Image) -> Result<Vec<u8>, String> {
    let (Ok(width), Ok(height)) = (u16::try_from(image.width), u16::try_from(image.height)) else {
        return Err("The screenshot is too large for JPEG.".into());
    };
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, JPEG_QUALITY)
        .encode(&image.rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .map_err(|error| format!("The screenshot could not be encoded: {error}"))?;
    Ok(bytes)
}

/// Cells across the longer side of a print.
const PRINT_CELLS: u32 = 32;
/// How far a cell's mean brightness may move before it counts as changed. Re-encoding a
/// still screen moves pixels by a few levels; anything drawn moves a cell by far more.
const CHANGE_THRESHOLD: u8 = 8;

/// The mean brightness of a coarse grid over `rect` of `frame`, with the picture's size,
/// so a picture of another size never matches.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Print {
    size: (u32, u32),
    cells: Vec<u8>,
}

pub(super) fn print(frame: &Frame, rect: Rect) -> Print {
    let grid = (rect.width.min(PRINT_CELLS), rect.height.min(PRINT_CELLS));
    let rgb = averaged(frame, rect, grid);
    let cells = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .map(|&[r, g, b]| {
            let luma = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
            (luma / 1000) as u8
        })
        .collect();
    Print {
        size: (frame.width, frame.height),
        cells,
    }
}

pub(super) fn differs(a: &Print, b: &Print) -> bool {
    a.size != b.size
        || a.cells.len() != b.cells.len()
        || a.cells
            .iter()
            .zip(&b.cells)
            .any(|(x, y)| x.abs_diff(*y) > CHANGE_THRESHOLD)
}
