//! BGRA to NV12 on the CPU for the encoder, and the NV12 picture the decoder hands back.
//!
//! The conversion is the one the macOS encoder probe uses (docs/direct.md §8.1): video range,
//! chroma averaged over each 2x2 block. Its matrix follows what the SPS says: BT.709 when the
//! encoder's own SPS (with its colour description) goes out, BT.601 when the driver writes an
//! SPS without one, since a viewer reads an untagged stream as BT.601.

use crate::error::Error;

/// The YCbCr matrix of a conversion, both in video (limited) range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    Bt709,
    Bt601,
}

/// Coefficients scaled by 2^16, video range folded in: Y, then Cb, then Cr, each for R, G, B.
struct Coefficients {
    y: [i32; 3],
    cb: [i32; 3],
    cr: [i32; 3],
}

impl Matrix {
    fn coefficients(self) -> Coefficients {
        match self {
            Matrix::Bt709 => Coefficients {
                y: [11966, 40254, 4064],
                cb: [-6596, -22189, 28785],
                cr: [28785, -26146, -2639],
            },
            Matrix::Bt601 => Coefficients {
                y: [16829, 33039, 6416],
                cb: [-9714, -19071, 28785],
                cr: [28785, -24104, -4681],
            },
        }
    }
}

/// A borrowed picture of 4-byte BGRA pixels (blue first in memory), `stride` bytes a row.
#[derive(Clone, Copy, Debug)]
pub struct BgraFrame<'a> {
    data: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
}

impl<'a> BgraFrame<'a> {
    /// Refuses an empty picture, a stride shorter than a row, or too few bytes.
    pub fn new(data: &'a [u8], width: u32, height: u32, stride: usize) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(Error::Invalid("a BGRA frame has no pixels"));
        }
        let row = width as usize * 4;
        if stride < row {
            return Err(Error::Invalid(
                "a BGRA frame's stride is shorter than its rows",
            ));
        }
        let needed = stride
            .checked_mul(height as usize - 1)
            .and_then(|rows| rows.checked_add(row));
        if needed.is_none_or(|needed| data.len() < needed) {
            return Err(Error::Invalid(
                "a BGRA frame has fewer bytes than its size needs",
            ));
        }
        Ok(Self {
            data,
            width,
            height,
            stride,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

/// Where a conversion writes: the two planes of an NV12 image, as a mapped VA image lays them
/// out. `width` and `height` are even and cover the coded picture, which may be larger than the
/// source; the source's last column and row are repeated into the rest.
pub(crate) struct Nv12Target<'a> {
    pub y: &'a mut [u8],
    pub y_pitch: usize,
    pub uv: &'a mut [u8],
    pub uv_pitch: usize,
    pub width: usize,
    pub height: usize,
}

/// Converts the even-sized top-left part of `source` (its width and height rounded down to
/// even) into `target`.
pub(crate) fn convert(source: &BgraFrame<'_>, target: Nv12Target<'_>, matrix: Matrix) {
    let coefficients = matrix.coefficients();
    let even_w = source.width as usize & !1;
    let even_h = source.height as usize & !1;
    let last_x = even_w.saturating_sub(1);
    let last_y = even_h.saturating_sub(1);
    let fast_pairs_x = (even_w / 2).min(target.width / 2);
    let fast_pairs_y = (even_h / 2).min(target.height / 2);
    let total_pairs_x = target.width / 2;
    let total_pairs_y = target.height / 2;

    let cy0 = coefficients.y[0];
    let cy1 = coefficients.y[1];
    let cy2 = coefficients.y[2];
    let cb0 = coefficients.cb[0];
    let cb1 = coefficients.cb[1];
    let cb2 = coefficients.cb[2];
    let cr0 = coefficients.cr[0];
    let cr1 = coefficients.cr[1];
    let cr2 = coefficients.cr[2];

    let pixel = |x: usize, y: usize| -> [i32; 3] {
        let at = y.min(last_y) * source.stride + x.min(last_x) * 4;
        let bgra = &source.data[at..at + 3];
        [i32::from(bgra[2]), i32::from(bgra[1]), i32::from(bgra[0])]
    };

    // Fast unclamped interior: streams two BGRA rows and two Y rows directly for auto-vectorization.
    for pair in 0..fast_pairs_y {
        let top = pair * 2;
        let bottom = top + 1;
        let top_src = &source.data[top * source.stride..][..fast_pairs_x * 8];
        let bot_src = &source.data[bottom * source.stride..][..fast_pairs_x * 8];
        let (y_top_row, y_rest) = target.y[top * target.y_pitch..].split_at_mut(target.y_pitch);
        let y_top = &mut y_top_row[..fast_pairs_x * 2];
        let y_bot = &mut y_rest[..fast_pairs_x * 2];
        let uv_row = &mut target.uv[pair * target.uv_pitch..][..target.width];
        let uv_fast = &mut uv_row[..fast_pairs_x * 2];

        for ((((t8, b8), yt2), yb2), uv2) in top_src
            .as_chunks::<8>()
            .0
            .iter()
            .zip(bot_src.as_chunks::<8>().0)
            .zip(y_top.as_chunks_mut::<2>().0)
            .zip(y_bot.as_chunks_mut::<2>().0)
            .zip(uv_fast.as_chunks_mut::<2>().0)
        {
            let (b00, g00, r00) = (i32::from(t8[0]), i32::from(t8[1]), i32::from(t8[2]));
            let (b01, g01, r01) = (i32::from(t8[4]), i32::from(t8[5]), i32::from(t8[6]));
            let (b10, g10, r10) = (i32::from(b8[0]), i32::from(b8[1]), i32::from(b8[2]));
            let (b11, g11, r11) = (i32::from(b8[4]), i32::from(b8[5]), i32::from(b8[6]));
            yt2[0] = (16 + ((cy0 * r00 + cy1 * g00 + cy2 * b00 + (1 << 15)) >> 16)) as u8;
            yt2[1] = (16 + ((cy0 * r01 + cy1 * g01 + cy2 * b01 + (1 << 15)) >> 16)) as u8;
            yb2[0] = (16 + ((cy0 * r10 + cy1 * g10 + cy2 * b10 + (1 << 15)) >> 16)) as u8;
            yb2[1] = (16 + ((cy0 * r11 + cy1 * g11 + cy2 * b11 + (1 << 15)) >> 16)) as u8;
            let sr = r00 + r01 + r10 + r11;
            let sg = g00 + g01 + g10 + g11;
            let sb = b00 + b01 + b10 + b11;
            uv2[0] =
                (128 + ((cb0 * sr + cb1 * sg + cb2 * sb + (1 << 17)) >> 18)).clamp(16, 240) as u8;
            uv2[1] =
                (128 + ((cr0 * sr + cr1 * sg + cr2 * sb + (1 << 17)) >> 18)).clamp(16, 240) as u8;
        }

        // Right-edge padding columns (when coded width exceeds even source width).
        for block in fast_pairs_x..total_pairs_x {
            let (left, right) = (block * 2, block * 2 + 1);
            let mut sum = [0i32; 3];
            for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                let rgb = pixel(x, y);
                target.y[y * target.y_pitch + x] = luma(&coefficients, rgb);
                sum[0] += rgb[0];
                sum[1] += rgb[1];
                sum[2] += rgb[2];
            }
            uv_row[left] = chroma(&coefficients.cb, sum);
            uv_row[right] = chroma(&coefficients.cr, sum);
        }
    }

    // Bottom-edge padding rows (when coded height exceeds even source height).
    for pair in fast_pairs_y..total_pairs_y {
        let (top, bottom) = (pair * 2, pair * 2 + 1);
        let uv_row = &mut target.uv[pair * target.uv_pitch..][..target.width];
        for block in 0..total_pairs_x {
            let (left, right) = (block * 2, block * 2 + 1);
            let mut sum = [0i32; 3];
            for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                let rgb = pixel(x, y);
                target.y[y * target.y_pitch + x] = luma(&coefficients, rgb);
                sum[0] += rgb[0];
                sum[1] += rgb[1];
                sum[2] += rgb[2];
            }
            uv_row[left] = chroma(&coefficients.cb, sum);
            uv_row[right] = chroma(&coefficients.cr, sum);
        }
    }
}

/// A picture as tightly packed I420 in video range: `width * height` bytes of luma, then the Cb
/// plane and the Cr plane, each `width / 2 * height / 2` bytes. Both sizes are even.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct I420Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// The even-sized part of `source` (its width and height rounded down to even) as I420, by the
/// same conversion as the encoder's: for an encoder that takes planar 4:2:0 pictures, such as
/// a Linux host's software H.264 encoder (docs/direct.md §23.3). A picture under 2 x 2 pixels
/// has no even part and is refused.
pub fn bgra_to_i420(source: &BgraFrame<'_>, matrix: Matrix) -> Result<I420Picture, Error> {
    let mut data = Vec::new();
    let (width, height) = bgra_to_i420_into(source, matrix, &mut data)?;
    Ok(I420Picture {
        width,
        height,
        data,
    })
}

pub fn bgra_to_i420_into(
    source: &BgraFrame<'_>,
    matrix: Matrix,
    dst: &mut Vec<u8>,
) -> Result<(u32, u32), Error> {
    let (width, height) = (source.width as usize & !1, source.height as usize & !1);
    if width == 0 || height == 0 {
        return Err(Error::Invalid(
            "a BGRA frame under 2 x 2 pixels has no even part",
        ));
    }
    let coefficients = matrix.coefficients();
    let cy0 = coefficients.y[0];
    let cy1 = coefficients.y[1];
    let cy2 = coefficients.y[2];
    let cb0 = coefficients.cb[0];
    let cb1 = coefficients.cb[1];
    let cb2 = coefficients.cb[2];
    let cr0 = coefficients.cr[0];
    let cr1 = coefficients.cr[1];
    let cr2 = coefficients.cr[2];

    let luma_bytes = width * height;
    let chroma_width = width / 2;
    let chroma_bytes = luma_bytes / 4;
    let total_bytes = luma_bytes + 2 * chroma_bytes;
    if dst.len() != total_bytes {
        dst.resize(total_bytes, 0);
    }
    let (y_plane, uv_planes) = dst.split_at_mut(luma_bytes);
    let (cb_plane, cr_plane) = uv_planes.split_at_mut(chroma_bytes);
    for pair in 0..height / 2 {
        let top = pair * 2;
        let bottom = top + 1;
        let top_src = &source.data[top * source.stride..][..width * 4];
        let bottom_src = &source.data[bottom * source.stride..][..width * 4];
        let (y_top, y_bottom) = y_plane[top * width..][..2 * width].split_at_mut(width);
        let cb_row = &mut cb_plane[pair * chroma_width..][..chroma_width];
        let cr_row = &mut cr_plane[pair * chroma_width..][..chroma_width];
        for (((((t8, b8), yt2), yb2), cb_out), cr_out) in top_src
            .as_chunks::<8>()
            .0
            .iter()
            .zip(bottom_src.as_chunks::<8>().0)
            .zip(y_top.as_chunks_mut::<2>().0)
            .zip(y_bottom.as_chunks_mut::<2>().0)
            .zip(cb_row.iter_mut())
            .zip(cr_row.iter_mut())
        {
            let (b00, g00, r00) = (i32::from(t8[0]), i32::from(t8[1]), i32::from(t8[2]));
            let (b01, g01, r01) = (i32::from(t8[4]), i32::from(t8[5]), i32::from(t8[6]));
            let (b10, g10, r10) = (i32::from(b8[0]), i32::from(b8[1]), i32::from(b8[2]));
            let (b11, g11, r11) = (i32::from(b8[4]), i32::from(b8[5]), i32::from(b8[6]));
            yt2[0] = (16 + ((cy0 * r00 + cy1 * g00 + cy2 * b00 + (1 << 15)) >> 16)) as u8;
            yt2[1] = (16 + ((cy0 * r01 + cy1 * g01 + cy2 * b01 + (1 << 15)) >> 16)) as u8;
            yb2[0] = (16 + ((cy0 * r10 + cy1 * g10 + cy2 * b10 + (1 << 15)) >> 16)) as u8;
            yb2[1] = (16 + ((cy0 * r11 + cy1 * g11 + cy2 * b11 + (1 << 15)) >> 16)) as u8;
            let sr = r00 + r01 + r10 + r11;
            let sg = g00 + g01 + g10 + g11;
            let sb = b00 + b01 + b10 + b11;
            *cb_out =
                (128 + ((cb0 * sr + cb1 * sg + cb2 * sb + (1 << 17)) >> 18)).clamp(16, 240) as u8;
            *cr_out =
                (128 + ((cr0 * sr + cr1 * sg + cr2 * sb + (1 << 17)) >> 18)).clamp(16, 240) as u8;
        }
    }
    Ok((width as u32, height as u32))
}

fn dot(coefficients: &[i32; 3], rgb: [i32; 3]) -> i32 {
    coefficients[0] * rgb[0] + coefficients[1] * rgb[1] + coefficients[2] * rgb[2]
}

fn luma(coefficients: &Coefficients, rgb: [i32; 3]) -> u8 {
    (16 + ((dot(&coefficients.y, rgb) + (1 << 15)) >> 16)) as u8
}

/// Cb or Cr of the sum of four pixels.
fn chroma(coefficients: &[i32; 3], sum: [i32; 3]) -> u8 {
    (128 + ((dot(coefficients, sum) + (1 << 17)) >> 18)).clamp(16, 240) as u8
}

/// A decoded picture as tightly packed NV12: `width * height` bytes of luma, then `height / 2`
/// rows of `width` bytes of interleaved Cb and Cr. Both sizes are even.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nv12Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// What the stream's SPS says of its colour, for the presenter's conversion to RGB.
    pub colour: Colour,
}

/// The colour description of a stream's VUI (H.264 E.2.1). A stream without one is
/// [`Colour::UNTAGGED`]: BT.601 matrix, video range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colour {
    pub full_range: bool,
    /// matrix_coefficients: 1 is BT.709, 5 and 6 are BT.601, 2 is unspecified.
    pub matrix: u8,
    pub primaries: u8,
    pub transfer: u8,
}

impl Colour {
    pub const UNTAGGED: Colour = Colour {
        full_range: false,
        matrix: 2,
        primaries: 2,
        transfer: 2,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.repeat((width * height) as usize)
    }

    struct Planes {
        y: Vec<u8>,
        uv: Vec<u8>,
        y_pitch: usize,
    }

    fn converted(source: &BgraFrame<'_>, width: usize, height: usize, matrix: Matrix) -> Planes {
        // Pitches wider than the picture, as a driver's image has.
        let (y_pitch, uv_pitch) = (width + 16, width + 32);
        let mut planes = Planes {
            y: vec![0xaa; y_pitch * height],
            uv: vec![0xaa; uv_pitch * height / 2],
            y_pitch,
        };
        let target = Nv12Target {
            y: &mut planes.y,
            y_pitch,
            uv: &mut planes.uv,
            uv_pitch,
            width,
            height,
        };
        convert(source, target, matrix);
        planes
    }

    /// Published video-range values of the primaries and of black and white
    /// (ITU-R BT.709-6 and BT.601-7, 8 bits): (B, G, R) in, (Y, Cb, Cr) out.
    const BT709: [([u8; 3], [u8; 3]); 5] = [
        ([0, 0, 255], [63, 102, 240]),
        ([0, 255, 0], [173, 42, 26]),
        ([255, 0, 0], [32, 240, 118]),
        ([255, 255, 255], [235, 128, 128]),
        ([0, 0, 0], [16, 128, 128]),
    ];
    const BT601: [([u8; 3], [u8; 3]); 3] = [
        ([0, 0, 255], [81, 90, 240]),
        ([0, 255, 0], [145, 54, 34]),
        ([255, 0, 0], [41, 240, 110]),
    ];

    #[test]
    fn solid_colours_convert_to_the_published_video_range_values() {
        for (matrix, table) in [(Matrix::Bt709, &BT709[..]), (Matrix::Bt601, &BT601[..])] {
            for &([b, g, r], [y, cb, cr]) in table {
                let pixels = solid(4, 2, [b, g, r, 255]);
                let source = BgraFrame::new(&pixels, 4, 2, 16).unwrap();
                let planes = converted(&source, 4, 2, matrix);
                assert_eq!(planes.y[0], y, "{matrix:?} luma of {:?}", [b, g, r]);
                assert_eq!(planes.y[planes.y_pitch + 3], y);
                assert_eq!(
                    &planes.uv[..4],
                    &[cb, cr, cb, cr],
                    "{matrix:?} {:?}",
                    [b, g, r]
                );
            }
        }
    }

    #[test]
    fn chroma_is_the_mean_of_each_two_by_two_block() {
        // Left block: two white and two black pixels; right block all white.
        let white = [255, 255, 255, 255];
        let black = [0, 0, 0, 255];
        let rows = [[white, black, white, white], [black, white, white, white]];
        let pixels: Vec<u8> = rows.iter().flatten().flatten().copied().collect();
        let source = BgraFrame::new(&pixels, 4, 2, 16).unwrap();
        let planes = converted(&source, 4, 2, Matrix::Bt709);
        assert_eq!(&planes.y[..4], &[235, 16, 235, 235]);
        // A grey mean has no colour.
        assert_eq!(&planes.uv[..4], &[128, 128, 128, 128]);
    }

    #[test]
    fn a_padded_target_repeats_the_last_column_and_row_and_odd_edges_are_cropped() {
        // 3x3 source: its even part is 2x2, red on the right column, blue elsewhere.
        let red = [0, 0, 255, 255];
        let blue = [255, 0, 0, 255];
        let row = [blue, red, [0, 255, 0, 255]];
        let mut pixels: Vec<u8> = Vec::new();
        for _ in 0..3 {
            pixels.extend(row.iter().flatten());
            pixels.extend_from_slice(&[9; 4]); // padding to a 16-byte stride
        }
        let source = BgraFrame::new(&pixels, 3, 3, 16).unwrap();
        let planes = converted(&source, 4, 4, Matrix::Bt709);
        let luma = |x: usize, y: usize| planes.y[y * planes.y_pitch + x];
        // Column 2 (green in the source) is outside the even part: it repeats column 1.
        assert_eq!(
            [luma(0, 0), luma(1, 0), luma(2, 0), luma(3, 0)],
            [32, 63, 63, 63]
        );
        // Rows 2 and 3 repeat row 1.
        assert_eq!(luma(1, 3), 63);
        // Bytes past the coded width are not written.
        assert_eq!(planes.y[4], 0xaa);
        assert_eq!(planes.uv[4], 0xaa);
    }

    /// The planar form keeps the conversion's values and puts each chroma plane whole after
    /// the luma, Cb first; odd edges are cropped, and a picture with no even part is refused.
    #[test]
    fn an_i420_picture_holds_the_same_samples_in_three_planes() {
        let red = [0, 0, 255, 255];
        let blue = [255, 0, 0, 255];
        // 5x3: its even part is 4x2, two blocks: red on the left, blue on the right.
        let row = [red, red, blue, blue, [0, 255, 0, 255]];
        let pixels: Vec<u8> = (0..3).flat_map(|_| row.iter().flatten().copied()).collect();
        let source = BgraFrame::new(&pixels, 5, 3, 20).unwrap();
        let picture = bgra_to_i420(&source, Matrix::Bt709).unwrap();
        assert_eq!((picture.width, picture.height), (4, 2));
        assert_eq!(
            picture.data,
            [
                [63, 63, 32, 32, 63, 63, 32, 32].as_slice(),
                &[102, 240],
                &[240, 118],
            ]
            .concat()
        );
        let thin = BgraFrame::new(&pixels[..4 * 3], 1, 3, 4).unwrap();
        assert!(bgra_to_i420(&thin, Matrix::Bt709).is_err());
    }

    #[test]
    fn a_frame_without_enough_bytes_or_with_a_short_stride_is_refused() {
        let pixels = vec![0; 4 * 4 * 2];
        assert!(BgraFrame::new(&pixels, 4, 2, 16).is_ok());
        assert!(BgraFrame::new(&pixels, 4, 3, 16).is_err());
        assert!(BgraFrame::new(&pixels, 4, 2, 12).is_err());
        assert!(BgraFrame::new(&pixels, 0, 2, 16).is_err());
        // The last row needs only its pixels, not a whole stride.
        assert!(BgraFrame::new(&pixels[..16 + 12], 3, 2, 16).is_ok());
    }

    #[test]
    fn bgra_to_i420_into_reuses_buffer_and_matches_allocating_path() {
        let red = [0, 0, 255, 255];
        let blue = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let pixels_a = solid(4, 4, red);
        let source_a = BgraFrame::new(&pixels_a, 4, 4, 16).unwrap();
        let expected_a = bgra_to_i420(&source_a, Matrix::Bt709).unwrap();

        let mut dst = Vec::new();
        let dims_a = bgra_to_i420_into(&source_a, Matrix::Bt709, &mut dst).unwrap();
        assert_eq!(dims_a, (expected_a.width, expected_a.height));
        assert_eq!(dst, expected_a.data);

        let ptr = dst.as_ptr();
        let cap = dst.capacity();

        let pixels_b = solid(4, 4, blue);
        let source_b = BgraFrame::new(&pixels_b, 4, 4, 16).unwrap();
        let expected_b = bgra_to_i420(&source_b, Matrix::Bt601).unwrap();
        let dims_b = bgra_to_i420_into(&source_b, Matrix::Bt601, &mut dst).unwrap();
        assert_eq!(dims_b, (expected_b.width, expected_b.height));
        assert_eq!(dst, expected_b.data);
        assert_eq!(dst.as_ptr(), ptr);
        assert_eq!(dst.capacity(), cap);

        let pixels_small = solid(2, 2, green);
        let source_small = BgraFrame::new(&pixels_small, 2, 2, 8).unwrap();
        let expected_small = bgra_to_i420(&source_small, Matrix::Bt709).unwrap();
        let dims_small = bgra_to_i420_into(&source_small, Matrix::Bt709, &mut dst).unwrap();
        assert_eq!(dims_small, (2, 2));
        assert_eq!(dst, expected_small.data);

        let thin = BgraFrame::new(&pixels_small[..8], 1, 2, 4).unwrap();
        assert!(bgra_to_i420_into(&thin, Matrix::Bt709, &mut dst).is_err());
        assert_eq!(dst, expected_small.data);
    }
}
