//! NV12 to RGBA on the CPU, for the headed driver's screenshots: the presenters' frame grab
//! (`rdx_presenter_grab_next`, `rdx_presenter_windows_grab_shown`) hands over a picture as it
//! was decoded, and it is read with the stream's own matrix and range, as the presenters'
//! shaders read it (`ConversionFor` in `native/presenter/src/decoder-state.h`).

#[cfg(test)]
mod tests;

/// The Y'CbCr matrix of a stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
    Smpte240,
}

impl Matrix {
    /// The presenters' `RDX_PRESENTER_MATRIX_*` number; None for one this build does not
    /// know.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Bt601),
            1 => Some(Self::Bt709),
            2 => Some(Self::Bt2020),
            3 => Some(Self::Smpte240),
            _ => None,
        }
    }

    /// Kr and Kb.
    fn weights(self) -> (f32, f32) {
        match self {
            Self::Bt601 => (0.299, 0.114),
            Self::Bt709 => (0.2126, 0.0722),
            Self::Bt2020 => (0.2627, 0.0593),
            Self::Smpte240 => (0.212, 0.087),
        }
    }
}

/// rgb = luma + the chroma terms, all in 8-bit code values.
struct Conversion {
    luma_offset: f32,
    luma_scale: f32,
    red_cr: f32,
    green_cb: f32,
    green_cr: f32,
    blue_cb: f32,
}

impl Conversion {
    fn new(matrix: Matrix, is_full_range: bool) -> Self {
        let (kr, kb) = matrix.weights();
        let kg = 1.0 - kr - kb;
        // Video range: luma 16-235, chroma 16-240 about 128.
        let (luma_offset, luma_scale, chroma_scale) = if is_full_range {
            (0.0, 1.0, 1.0)
        } else {
            (16.0, 255.0 / 219.0, 255.0 / 224.0)
        };
        Self {
            luma_offset,
            luma_scale,
            red_cr: chroma_scale * 2.0 * (1.0 - kr),
            green_cb: -chroma_scale * 2.0 * kb * (1.0 - kb) / kg,
            green_cr: -chroma_scale * 2.0 * kr * (1.0 - kr) / kg,
            blue_cb: chroma_scale * 2.0 * (1.0 - kb),
        }
    }

    fn rgba(&self, y: u8, cb: u8, cr: u8) -> [u8; 4] {
        let luma = (f32::from(y) - self.luma_offset) * self.luma_scale;
        let (cb, cr) = (f32::from(cb) - 128.0, f32::from(cr) - 128.0);
        let channel = |value: f32| value.round().clamp(0.0, 255.0) as u8;
        [
            channel(luma + self.red_cr * cr),
            channel(luma + self.green_cb * cb + self.green_cr * cr),
            channel(luma + self.blue_cb * cb),
            255,
        ]
    }
}

/// Whether a plane of `rows` rows of `row_bytes`, `stride` apart, fits in `plane`.
fn holds(plane: &[u8], rows: usize, row_bytes: usize, stride: usize) -> bool {
    stride >= row_bytes
        && rows
            .checked_sub(1)
            .and_then(|last| last.checked_mul(stride))
            .and_then(|start| start.checked_add(row_bytes))
            .is_some_and(|needed| needed <= plane.len())
}

/// A picture as a presenter copied it: `height` rows of `width` luma bytes, row `r` at
/// `r * y_stride`, then `(height + 1) / 2` rows of `(width + 1) / 2` Cb, Cr byte pairs, row
/// `r` at `r * uv_stride`.
#[derive(Clone, Copy, Debug)]
pub struct Nv12<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub y_stride: usize,
    pub uv: &'a [u8],
    pub uv_stride: usize,
    pub matrix: Matrix,
    /// Luma 0-255 and chroma about 128; otherwise luma 16-235 and chroma 16-240.
    pub is_full_range: bool,
}

/// `width * height` opaque RGBA pixels, row by row, each with the chroma of its 2x2 block.
/// None for an empty picture, or planes shorter than its size and strides say.
pub fn to_rgba(picture: &Nv12<'_>) -> Option<Vec<u8>> {
    let (width, height) = (picture.width as usize, picture.height as usize);
    let chroma_row = width.div_ceil(2) * 2;
    let is_whole = width > 0
        && height > 0
        && holds(picture.y, height, width, picture.y_stride)
        && holds(
            picture.uv,
            height.div_ceil(2),
            chroma_row,
            picture.uv_stride,
        );
    if !is_whole {
        return None;
    }
    let conversion = Conversion::new(picture.matrix, picture.is_full_range);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let luma = &picture.y[row * picture.y_stride..][..width];
        let chroma = &picture.uv[row / 2 * picture.uv_stride..][..chroma_row];
        for (x, &y) in luma.iter().enumerate() {
            let pair = x / 2 * 2;
            rgba.extend_from_slice(&conversion.rgba(y, chroma[pair], chroma[pair + 1]));
        }
    }
    Some(rgba)
}
