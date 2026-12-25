//! From a decoded picture's Y'CbCr to the RGB the presenter draws: which matrix and range a
//! stream's VUI names, and the numbers the NV12 shader multiplies with.
//!
//! A host tags its stream BT.709 in video range (`docs/direct.md` §8.1, `docs/linux-vaapi.md`);
//! a stream that names no matrix, or another one, is read as BT.601, as viewers read an
//! untagged stream. The range is video (limited) unless the stream says full.

/// The Y'CbCr matrix of a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    Bt709,
    Bt601,
}

/// What a picture's samples mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colour {
    pub matrix: Matrix,
    pub is_full_range: bool,
}

/// `matrix_coefficients` of H.264's VUI that is BT.709.
const MATRIX_BT709: u8 = 1;

impl Colour {
    /// The colour a stream's VUI describes: its `matrix_coefficients` and `video_full_range_flag`.
    pub fn from_stream(matrix_coefficients: u8, is_full_range: bool) -> Colour {
        let matrix = if matrix_coefficients == MATRIX_BT709 {
            Matrix::Bt709
        } else {
            Matrix::Bt601
        };
        Colour {
            matrix,
            is_full_range,
        }
    }
}

/// The shader's numbers: `rgb = rows · (yuv − offset)`, with each sample read from its texture
/// as 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Conversion {
    pub rows: [[f32; 3]; 3],
    pub offset: [f32; 3],
}

pub fn conversion(colour: Colour) -> Conversion {
    // The luma weights of red and blue; green's is what is left.
    let (kr, kb) = match colour.matrix {
        Matrix::Bt709 => (0.2126, 0.0722),
        Matrix::Bt601 => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;
    // Video range spans 16-235 for luma and 16-240 for chroma of 0-255.
    let (luma_scale, chroma_scale, luma_offset) = if colour.is_full_range {
        (1.0, 1.0, 0.0)
    } else {
        (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0)
    };
    let cr_to_r = 2.0 * (1.0 - kr);
    let cb_to_b = 2.0 * (1.0 - kb);
    let cb_to_g = -cb_to_b * kb / kg;
    let cr_to_g = -cr_to_r * kr / kg;
    let row = |cb: f64, cr: f64| {
        [
            luma_scale as f32,
            (cb * chroma_scale) as f32,
            (cr * chroma_scale) as f32,
        ]
    };
    Conversion {
        rows: [row(0.0, cr_to_r), row(cb_to_g, cr_to_g), row(cb_to_b, 0.0)],
        offset: [luma_offset as f32, 128.0 / 255.0, 128.0 / 255.0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(conversion: Conversion, yuv: [u8; 3]) -> [f32; 3] {
        let centred: Vec<f32> = yuv
            .iter()
            .zip(conversion.offset)
            .map(|(&sample, offset)| f32::from(sample) / 255.0 - offset)
            .collect();
        conversion
            .rows
            .map(|row| row.iter().zip(&centred).map(|(a, b)| a * b).sum())
    }

    fn assert_near(found: [f32; 3], expected: [f32; 3], what: &str) {
        // Within a code value of 8-bit RGB, which the published samples are rounded to.
        let is_near = found
            .iter()
            .zip(expected)
            .all(|(found, expected)| (found - expected).abs() <= 1.5 / 255.0 + 0.01);
        assert!(is_near, "{what}: {found:?}, not {expected:?}");
    }

    #[test]
    fn only_a_stream_tagged_bt709_is_read_as_bt709() {
        assert_eq!(Colour::from_stream(1, false).matrix, Matrix::Bt709);
        // Unspecified, BT.601 (625 and 525 lines), FCC, BT.2020 and a reserved value.
        for other in [2, 5, 6, 4, 9, 255] {
            assert_eq!(
                Colour::from_stream(other, false).matrix,
                Matrix::Bt601,
                "{other}"
            );
        }
        assert!(Colour::from_stream(1, true).is_full_range);
        assert!(!Colour::from_stream(1, false).is_full_range);
    }

    /// The published 8-bit values of white, black and the primaries (ITU-R BT.709-6 and
    /// BT.601-7 in video range, and JPEG's full-range BT.601) come back as their RGB.
    #[test]
    fn published_samples_convert_to_their_colours() {
        let video_709 = conversion(Colour::from_stream(1, false));
        let video_601 = conversion(Colour::from_stream(6, false));
        let full_601 = conversion(Colour::from_stream(6, true));
        let cases: [(Conversion, [u8; 3], [f32; 3], &str); 10] = [
            (video_709, [235, 128, 128], [1.0, 1.0, 1.0], "709 white"),
            (video_709, [16, 128, 128], [0.0, 0.0, 0.0], "709 black"),
            (video_709, [63, 102, 240], [1.0, 0.0, 0.0], "709 red"),
            (video_709, [173, 42, 26], [0.0, 1.0, 0.0], "709 green"),
            (video_709, [32, 240, 118], [0.0, 0.0, 1.0], "709 blue"),
            (video_601, [81, 90, 240], [1.0, 0.0, 0.0], "601 red"),
            (video_601, [145, 54, 34], [0.0, 1.0, 0.0], "601 green"),
            (video_601, [41, 240, 110], [0.0, 0.0, 1.0], "601 blue"),
            (full_601, [255, 128, 128], [1.0, 1.0, 1.0], "full white"),
            (full_601, [76, 85, 255], [1.0, 0.0, 0.0], "full red"),
        ];
        for (conversion, yuv, expected, what) in cases {
            assert_near(rgb(conversion, yuv), expected, what);
        }
    }
}
