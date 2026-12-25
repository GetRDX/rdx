//! The conversion against colours worked out from each standard's forward equations, and the
//! plane layout the presenters' grab hands over.

use super::{to_rgba, Matrix, Nv12};

/// One pixel of the given Y'CbCr, read as `code` and the range says.
fn one_pixel(code: u32, is_full_range: bool, ycbcr: [u8; 3]) -> [u8; 4] {
    let matrix = Matrix::from_code(code).expect("a matrix the presenters number");
    let picture = Nv12 {
        width: 1,
        height: 1,
        y: &ycbcr[..1],
        y_stride: 1,
        uv: &ycbcr[1..],
        uv_stride: 2,
        matrix,
        is_full_range,
    };
    let rgba = to_rgba(&picture).expect("a whole picture");
    rgba.try_into().expect("one pixel")
}

#[test]
fn known_colours_come_back_in_each_matrix_and_range() {
    // (RDX_PRESENTER_MATRIX_*, full range, Y'CbCr, RGB): black, white and the primaries,
    // and the blue encode-frames.exe paints its band with.
    let cases: [(u32, bool, [u8; 3], [u8; 3]); 10] = [
        (1, false, [16, 128, 128], [0, 0, 0]),
        (1, false, [235, 128, 128], [255, 255, 255]),
        (1, false, [63, 102, 240], [255, 0, 0]),
        (1, false, [91, 181, 101], [40, 90, 200]),
        (1, true, [0, 128, 128], [0, 0, 0]),
        (1, true, [54, 99, 255], [255, 0, 0]),
        (0, false, [81, 90, 240], [255, 0, 0]),
        (0, false, [145, 54, 34], [0, 255, 0]),
        (2, false, [74, 97, 240], [255, 0, 0]),
        (3, false, [62, 102, 240], [255, 0, 0]),
    ];
    for (code, is_full_range, ycbcr, rgb) in cases {
        let pixel = one_pixel(code, is_full_range, ycbcr);
        let is_near = pixel[..3]
            .iter()
            .zip(rgb)
            .all(|(&got, want)| got.abs_diff(want) <= 3);
        assert!(
            is_near && pixel[3] == 255,
            "matrix {code}, full range {is_full_range}: {ycbcr:?} gave {pixel:?}, not {rgb:?}"
        );
    }
    // The same bytes are another colour under another matrix.
    assert_ne!(
        one_pixel(0, false, [63, 102, 240]),
        one_pixel(1, false, [63, 102, 240])
    );
    assert_eq!(Matrix::from_code(4), None);
}

#[test]
fn each_two_by_two_block_takes_its_own_chroma_and_padding_is_never_read() {
    // A 3x3 picture: two chroma rows of two pairs, and strides with padding that would show as
    // black or magenta if it were read.
    const PAD: u8 = 0;
    let y = [
        128, 128, 128, PAD, PAD, //
        128, 128, 128, PAD, PAD, //
        128, 128, 128,
    ];
    // Blocks: neutral, strong red; strong blue, neutral.
    let uv = [
        128, 128, 128, 255, 255, 255, //
        255, 128, 128, 128,
    ];
    let picture = Nv12 {
        width: 3,
        height: 3,
        y: &y,
        y_stride: 5,
        uv: &uv,
        uv_stride: 6,
        matrix: Matrix::Bt709,
        is_full_range: true,
    };
    let rgba = to_rgba(&picture).expect("a whole picture");
    assert_eq!(rgba.len(), 3 * 3 * 4);
    let at = |x: usize, y: usize| -> [u8; 4] {
        rgba[(y * 3 + x) * 4..][..4].try_into().expect("four bytes")
    };
    let grey = [128, 128, 128, 255];
    for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1), (2, 2)] {
        assert_eq!(at(x, y), grey, "pixel {x},{y}");
    }
    for (x, y) in [(2, 0), (2, 1)] {
        let [r, g, b, _] = at(x, y);
        assert!(r == 255 && g < 128 && b == 128, "pixel {x},{y} is red");
    }
    for (x, y) in [(0, 2), (1, 2)] {
        let [r, g, b, _] = at(x, y);
        assert!(b == 255 && g < 128 && r == 128, "pixel {x},{y} is blue");
    }
}

#[test]
fn planes_shorter_than_the_size_says_are_refused() {
    let y = [16; 4 * 2];
    let uv = [128; 4];
    let whole = Nv12 {
        width: 4,
        height: 2,
        y: &y,
        y_stride: 4,
        uv: &uv,
        uv_stride: 4,
        matrix: Matrix::Bt709,
        is_full_range: false,
    };
    assert_eq!(to_rgba(&whole), Some([0, 0, 0, 255].repeat(8)));
    let refused = [
        Nv12 {
            y: &y[..7],
            ..whole
        },
        Nv12 {
            uv: &uv[..3],
            ..whole
        },
        Nv12 {
            y_stride: 3,
            ..whole
        },
        Nv12 {
            uv_stride: 3,
            ..whole
        },
        Nv12 { height: 3, ..whole },
        Nv12 { width: 0, ..whole },
    ];
    for picture in refused {
        assert_eq!(to_rgba(&picture), None, "{picture:?}");
    }
}
