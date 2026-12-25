//! `native_screenshot`: the host's own pixels as lossless PNGs
//! (`docs/superpowers/specs/2026-11-03-native-screenshot-design.md`). Without a `region` or
//! a reduction by `max_edge`, a still goes to the agent byte for byte as the host sent it;
//! with either, it is decoded, cut or averaged down, and written again.

use std::io::Cursor;
use std::ops::RangeInclusive;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use super::picture::{self, Rect};
use super::{Content, ToolOutput, ToolResult, Tools};
use crate::driver::{Frame, Still, StillTarget};

const MAX_EDGE_RANGE: RangeInclusive<u32> = 64..=16384;
/// The most RGBA a still may decode to, to be cut or scaled: 512 MiB, which a 5K or 8K
/// display fits in. It is checked against the declared size and the PNG's header before
/// anything is allocated, and decoding then holds this one buffer and no second full-size
/// copy; the cut or scaled picture is a further, smaller one. A tiny solid-colour PNG can
/// declare far more than this, so the size of the PNG itself bounds nothing.
const MAX_DECODED_BYTES: u64 = 512 * 1024 * 1024;
const TOO_LARGE: &str =
    "The host's picture is too large to cut or scale: take it without region or max_edge.";

/// What a picture of `width` by `height` is as RGBA.
fn rgba_bytes(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height) * 4
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Target {
    App,
    Display,
    All,
}

/// A rectangle in pixels of the native image.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Region {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeArgs {
    target: Option<Target>,
    display: Option<u32>,
    region: Option<Region>,
    max_edge: Option<u32>,
}

impl Region {
    /// The pixels of a `native` sized image this region covers.
    fn within(self, native: (u32, u32)) -> Result<Rect, String> {
        let is_inside = self.w >= 1
            && self.h >= 1
            && u64::from(self.x) + u64::from(self.w) <= u64::from(native.0)
            && u64::from(self.y) + u64::from(self.h) <= u64::from(native.1);
        if !is_inside {
            return Err(format!(
                "The region lies outside the image, which is {} by {} pixels: x and y count \
                 from its top left corner.",
                native.0, native.1
            ));
        }
        Ok(Rect {
            x: self.x,
            y: self.y,
            width: self.w,
            height: self.h,
        })
    }
}

/// One still as the agent gets it.
struct Delivered {
    png: Vec<u8>,
    width: u32,
    height: u32,
    /// False once the pixels were averaged down.
    is_exact: bool,
}

impl Tools {
    pub(super) fn native_screenshot(&mut self, args: NativeArgs) -> ToolResult {
        let target = match args.target {
            Some(target) => target,
            None if self.driver.info().app.is_some() => Target::App,
            None => Target::Display,
        };
        check_arguments(target, &args)?;
        let asked = match target {
            Target::App => StillTarget::App,
            Target::Display => StillTarget::Display(args.display),
            Target::All => StillTarget::AllDisplays,
        };
        let stills = self.driver.stills(asked).map_err(|error| error.message)?;
        if stills.images.is_empty() {
            return Err("The host sent no picture.".into());
        }
        let mut content = Vec::new();
        let mut described = Vec::new();
        for still in stills.images {
            let (display, native) = (still.display, (still.width, still.height));
            let delivered = deliver(still, args.region, args.max_edge)?;
            let mut image = json!({
                "target": if target == Target::App { "app" } else { "display" },
                "width": delivered.width,
                "height": delivered.height,
                "native_width": native.0,
                "native_height": native.1,
                "bytes": delivered.png.len(),
                "exact": delivered.is_exact,
            });
            if let Some(display) = display {
                image["display"] = json!(display);
            }
            described.push(image);
            content.push(Content::Image {
                data: delivered.png,
                mime_type: "image/png",
            });
        }
        let elapsed_ms = u64::try_from(stills.elapsed.as_millis()).unwrap_or(u64::MAX);
        let text = json!({"images": described, "elapsed_ms": elapsed_ms});
        content.push(Content::Text(text.to_string()));
        Ok(ToolOutput {
            content,
            is_error: false,
        })
    }
}

/// The arguments that cannot be right whatever the host shows.
fn check_arguments(target: Target, args: &NativeArgs) -> Result<(), String> {
    if let Some(max_edge) = args.max_edge {
        if !MAX_EDGE_RANGE.contains(&max_edge) {
            return Err(format!(
                "max_edge is from {} to {} pixels",
                MAX_EDGE_RANGE.start(),
                MAX_EDGE_RANGE.end()
            ));
        }
    }
    if args.display.is_some() && target != Target::Display {
        return Err("display goes only with target display: name target display.".into());
    }
    if let Some(region) = args.region {
        if target == Target::All {
            return Err(
                "region does not go with target all: ask for one display, or take all without \
                 a region."
                    .into(),
            );
        }
        if region.w == 0 || region.h == 0 {
            return Err("A region is at least one pixel each way.".into());
        }
    }
    Ok(())
}

fn deliver(
    still: Still,
    region: Option<Region>,
    max_edge: Option<u32>,
) -> Result<Delivered, String> {
    let native = (still.width, still.height);
    let area = match region {
        Some(region) => region.within(native)?,
        None => Rect::whole(native.0, native.1),
    };
    let (width, height) = picture::fit(area.width, area.height, max_edge.unwrap_or(u32::MAX));
    let is_scaled = (width, height) != (area.width, area.height);
    if region.is_none() && !is_scaled {
        return Ok(Delivered {
            png: still.png,
            width,
            height,
            is_exact: true,
        });
    }
    let frame = decode(&still)?;
    picture::check_rect(&frame, area)?;
    let image = picture::scaled(&frame, area, max_edge.unwrap_or(u32::MAX));
    Ok(Delivered {
        png: picture::png_srgb(&image)?,
        width: image.width,
        height: image.height,
        is_exact: !is_scaled,
    })
}

/// The still's pixels, which must be the size the host declared.
fn decode(still: &Still) -> Result<Frame, String> {
    let unreadable =
        |error: png::DecodingError| format!("The host's picture could not be read: {error}");
    if still.width == 0 || still.height == 0 {
        return Err("The host's picture is not the size it declared.".into());
    }
    if rgba_bytes(still.width, still.height) > MAX_DECODED_BYTES {
        return Err(TOO_LARGE.into());
    }
    let mut decoder = png::Decoder::new(Cursor::new(&still.png));
    decoder.set_limits(png::Limits {
        bytes: MAX_DECODED_BYTES as usize,
    });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(unreadable)?;
    let (width, height) = reader.info().size();
    if rgba_bytes(width, height) > MAX_DECODED_BYTES {
        return Err(TOO_LARGE.into());
    }
    if (width, height) != (still.width, still.height) {
        return Err("The host's picture is not the size it declared.".into());
    }
    let size = reader
        .output_buffer_size()
        .ok_or("The host's picture is too large to read.")?;
    if size as u64 > MAX_DECODED_BYTES {
        return Err(TOO_LARGE.into());
    }
    // One allocation with room for the RGBA the samples are widened to in place.
    let rgba_len = rgba_bytes(width, height) as usize;
    let mut pixels = Vec::with_capacity(rgba_len.max(size));
    pixels.resize(size, 0);
    let info = reader.next_frame(&mut pixels).map_err(unreadable)?;
    if (info.width, info.height) != (still.width, still.height) {
        return Err("The host's picture is not the size it declared.".into());
    }
    if info.bit_depth != png::BitDepth::Eight {
        return Err("The host's picture could not be read.".into());
    }
    let step = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Indexed => return Err("The host's picture could not be read.".into()),
    };
    let expected_line = usize::try_from(still.width)
        .ok()
        .and_then(|w| w.checked_mul(step))
        .ok_or_else(|| TOO_LARGE.to_string())?;
    let expected_bytes = expected_line
        .checked_mul(usize::try_from(still.height).map_err(|_| TOO_LARGE.to_string())?)
        .ok_or_else(|| TOO_LARGE.to_string())?;
    if info.line_size != expected_line || info.buffer_size() != expected_bytes {
        return Err("The host's picture is not the size it declared.".into());
    }
    pixels.truncate(expected_bytes);
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::Rgb => widen(pixels, 3, rgba_len, |sample| {
            [sample[0], sample[1], sample[2], 255]
        }),
        png::ColorType::Grayscale => widen(pixels, 1, rgba_len, |sample| {
            [sample[0], sample[0], sample[0], 255]
        }),
        png::ColorType::GrayscaleAlpha => widen(pixels, 2, rgba_len, |sample| {
            [sample[0], sample[0], sample[0], sample[1]]
        }),
        png::ColorType::Indexed => unreachable!(),
    };
    Ok(Frame {
        id: 0,
        width: info.width,
        height: info.height,
        rgba: Arc::new(rgba),
    })
}

/// `pixels` of `step` samples a pixel as RGBA, in the same buffer: from the last pixel back,
/// so that no pixel is written over before it is read.
fn widen(
    mut pixels: Vec<u8>,
    step: usize,
    rgba_len: usize,
    to_rgba: impl Fn(&[u8]) -> [u8; 4],
) -> Vec<u8> {
    let count = pixels.len() / step;
    debug_assert_eq!(count * step, pixels.len());
    debug_assert_eq!(count * 4, rgba_len);
    pixels.resize(rgba_len, 0);
    for index in (0..count).rev() {
        let rgba = to_rgba(&pixels[index * step..(index + 1) * step]);
        pixels[index * 4..index * 4 + 4].copy_from_slice(&rgba);
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn push_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    fn raw_png(width: u32, height: u32, color: png::ColorType) -> Vec<u8> {
        let channels = match color {
            png::ColorType::Rgba => 4usize,
            png::ColorType::Rgb => 3,
            _ => unreachable!(),
        };
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![128u8; width as usize * height as usize * channels])
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    /// Builds a valid APNG whose IHDR declares `(full_w, full_h)` while its `fcTL` + `IDAT`
    /// decode a smaller `(sub_w, sub_h)` sub-frame.
    fn apng_with_smaller_subframe(
        full_w: u32,
        full_h: u32,
        sub_w: u32,
        sub_h: u32,
        color: png::ColorType,
    ) -> Vec<u8> {
        let base = raw_png(full_w, full_h, color);
        let sub = raw_png(sub_w, sub_h, color);
        let mut out = Vec::new();
        // PNG signature (8 bytes) + IHDR chunk (4 len + 4 type + 13 data + 4 crc = 25 bytes).
        out.extend_from_slice(&base[..33]);
        // Self-check our CRC implementation against png::Encoder's IHDR CRC.
        assert_eq!(
            crc32(&base[12..29]).to_be_bytes(),
            base[29..33],
            "CRC32 must match PNG standard"
        );
        // acTL: num_frames = 1, num_plays = 0.
        let mut actl = Vec::with_capacity(8);
        actl.extend_from_slice(&1u32.to_be_bytes());
        actl.extend_from_slice(&0u32.to_be_bytes());
        push_chunk(&mut out, *b"acTL", &actl);
        // fcTL: seq=0, width=sub_w, height=sub_h, x=0, y=0, delay=1/10, dispose=0, blend=0.
        let mut fctl = Vec::with_capacity(26);
        fctl.extend_from_slice(&0u32.to_be_bytes());
        fctl.extend_from_slice(&sub_w.to_be_bytes());
        fctl.extend_from_slice(&sub_h.to_be_bytes());
        fctl.extend_from_slice(&0u32.to_be_bytes());
        fctl.extend_from_slice(&0u32.to_be_bytes());
        fctl.extend_from_slice(&1u16.to_be_bytes());
        fctl.extend_from_slice(&10u16.to_be_bytes());
        fctl.push(0);
        fctl.push(0);
        push_chunk(&mut out, *b"fcTL", &fctl);
        // Copy IDAT chunk(s) from the sub-frame PNG, then IEND.
        let mut pos = 8;
        while pos + 12 <= sub.len() {
            let len = u32::from_be_bytes(sub[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &sub[pos + 4..pos + 8];
            let end = pos + 12 + len;
            if kind == b"IDAT" {
                out.extend_from_slice(&sub[pos..end]);
            }
            pos = end;
        }
        push_chunk(&mut out, *b"IEND", &[]);
        out
    }

    #[test]
    fn apng_subframe_smaller_than_ihdr_is_refused_without_panicking() {
        for color in [png::ColorType::Rgba, png::ColorType::Rgb] {
            let apng = apng_with_smaller_subframe(100, 100, 10, 10, color);

            let still_for_region = Still {
                display: Some(1),
                width: 100,
                height: 100,
                png: apng.clone(),
            };
            let region = Region {
                x: 0,
                y: 0,
                w: 80,
                h: 80,
            };
            assert!(
                deliver(still_for_region, Some(region), None).is_err(),
                "APNG sub-frame mismatch must be refused cleanly"
            );

            let still_for_scale = Still {
                display: Some(1),
                width: 100,
                height: 100,
                png: apng,
            };
            assert!(
                deliver(still_for_scale, None, Some(64)).is_err(),
                "APNG sub-frame mismatch must be refused cleanly on scale"
            );
        }
    }

    #[test]
    fn declared_size_mismatch_and_undersized_frame_rect_are_refused() {
        let small_png = raw_png(10, 10, png::ColorType::Rgba);
        let mismatched = Still {
            display: Some(1),
            width: 100,
            height: 100,
            png: small_png,
        };
        let err = deliver(mismatched, None, Some(64))
            .err()
            .expect("IHDR size mismatch must be refused");
        assert_eq!(err, "The host's picture is not the size it declared.");

        // Defense-in-depth: even if a decoded frame is smaller than the requested area or has a
        // short RGBA buffer, `picture::check_rect` must reject it before `picture::scaled`.
        let small_frame = Frame {
            id: 0,
            width: 10,
            height: 10,
            rgba: Arc::new(vec![0u8; 10 * 10 * 4]),
        };
        assert!(picture::check_rect(&small_frame, Rect::whole(100, 100)).is_err());

        let short_buffer_frame = Frame {
            id: 0,
            width: 100,
            height: 100,
            rgba: Arc::new(vec![0u8; 10 * 10 * 4]),
        };
        assert!(picture::check_rect(&short_buffer_frame, Rect::whole(100, 100)).is_err());
    }
}
