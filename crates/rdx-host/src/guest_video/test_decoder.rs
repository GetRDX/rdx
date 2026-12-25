//! Test support for a guest's video on this Mac, shared by the tests of `guest_video` (the library) and of
//! `guest_mac` (the host binary, which reaches the library's code but not its tests): capture-like pictures and a
//! VideoToolbox decoder of the stream, from the Direct encoder's development test helpers (direct_encoder_testing.h).

use std::ffi::c_void;
use std::ptr::NonNull;

extern "C" {
    fn rdx_direct_encoder_test_buffer_from_bgra(
        width: u32,
        height: u32,
        bgra: *const u8,
        stride: usize,
    ) -> *mut c_void;
    fn rdx_direct_encoder_test_decoder_create(codec: u32, output_format: u32) -> *mut c_void;
    fn rdx_direct_encoder_test_decode(
        decoder: *mut c_void,
        data: *const u8,
        length: usize,
        out: *mut u8,
        capacity: usize,
        width: *mut u32,
        height: *mut u32,
    ) -> u32;
    fn rdx_direct_encoder_test_decoder_destroy(decoder: *mut c_void);
    fn CVPixelBufferRelease(pixels: *mut c_void);
}

/// The reddish half of every test picture, as RGB.
pub(crate) const RED: [u8; 3] = [220, 30, 40];

/// A test picture as BGRA rows, its alpha 0 as a capture's may be: its left half [`RED`], its right half fine
/// detail that differs with `seed`.
pub(crate) fn picture(width: u16, height: u16, seed: u32) -> Vec<u8> {
    let (width, height) = (u32::from(width), u32::from(height));
    let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let pixel = if x < width / 2 {
                [RED[2], RED[1], RED[0], 0]
            } else {
                let value = hash(seed.wrapping_mul(0x9e37_79b9) ^ (y / 4 * width + x / 4)) as u8;
                [value, value, value, 0]
            };
            bgra.extend_from_slice(&pixel);
        }
    }
    bgra
}

fn hash(mut value: u32) -> u32 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7feb_352d);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846c_a68b);
    value ^ (value >> 16)
}

/// A capture-like buffer of `bgra` rows: IOSurface-backed BGRA tagged sRGB, as ScreenCaptureKit gives them.
pub(crate) struct TestBuffer(NonNull<c_void>);

impl TestBuffer {
    pub(crate) fn new(width: u16, height: u16, bgra: &[u8]) -> Self {
        assert_eq!(bgra.len(), usize::from(width) * usize::from(height) * 4);
        // SAFETY: `bgra` holds `height` rows of `width * 4` bytes for the call.
        let raw = unsafe {
            rdx_direct_encoder_test_buffer_from_bgra(
                u32::from(width),
                u32::from(height),
                bgra.as_ptr(),
                usize::from(width) * 4,
            )
        };
        Self(NonNull::new(raw).expect("a test buffer"))
    }

    /// The `CVPixelBufferRef`, valid while this lives.
    pub(crate) fn raw(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Drop for TestBuffer {
    fn drop(&mut self) {
        // SAFETY: this owns the +1 its constructor gave.
        unsafe { CVPixelBufferRelease(self.0.as_ptr()) };
    }
}

/// A VideoToolbox decoder of one stream, one access unit after another, which also reads the stream's NAL units.
pub(crate) struct Decoder {
    raw: *mut c_void,
    is_hevc: bool,
}

impl Decoder {
    pub(crate) fn h264() -> Self {
        Self::new(false)
    }

    pub(crate) fn hevc() -> Self {
        Self::new(true)
    }

    fn new(is_hevc: bool) -> Self {
        // SAFETY: plain constructor (codec 1 H.264 or 2 HEVC, BGRA output); NULL is checked below.
        let raw = unsafe { rdx_direct_encoder_test_decoder_create(1 + u32::from(is_hevc), 0) };
        assert!(!raw.is_null());
        Self { raw, is_hevc }
    }

    /// NAL unit types in order, each after a four-byte start code.
    pub(crate) fn nal_types(&self, unit: &[u8]) -> Vec<u8> {
        assert!(unit.starts_with(&[0, 0, 0, 1]), "Annex-B start code first");
        (0..unit.len().saturating_sub(4))
            .filter(|&at| unit[at..at + 4] == [0, 0, 0, 1])
            .map(|at| {
                let header = unit[at + 4];
                if self.is_hevc {
                    header >> 1 & 0x3f
                } else {
                    header & 0x1f
                }
            })
            .collect()
    }

    /// A key frame: its parameter sets first (H.264 SPS, PPS; HEVC VPS, SPS, PPS), then a picture a decoder can
    /// start from (H.264 IDR; HEVC an IRAP picture, types 16 to 21).
    pub(crate) fn assert_key_frame(&self, unit: &[u8]) {
        let types = self.nal_types(unit);
        assert!(
            types.starts_with(self.parameter_sets()),
            "parameter sets first: {types:?}"
        );
        assert!(
            types.iter().any(|&kind| self.is_random_access(kind)),
            "a random-access picture: {types:?}"
        );
    }

    /// A delta frame: slices of a picture that is not a random-access point, and no parameter sets.
    pub(crate) fn assert_delta(&self, unit: &[u8]) {
        let types = self.nal_types(unit);
        let is_delta_slice = |&kind: &u8| if self.is_hevc { kind <= 9 } else { kind == 1 };
        let is_other =
            |kind: &u8| self.is_random_access(*kind) || self.parameter_sets().contains(kind);
        assert!(
            types.iter().any(is_delta_slice) && !types.iter().any(is_other),
            "a delta frame: {types:?}"
        );
    }

    /// The NAL types of a key frame's parameter sets, in order: H.264 SPS, PPS; HEVC VPS, SPS, PPS.
    fn parameter_sets(&self) -> &'static [u8] {
        if self.is_hevc {
            &[32, 33, 34]
        } else {
            &[7, 8]
        }
    }

    /// A picture a decoder can start from: H.264 IDR; HEVC an IRAP picture, types 16 to 21.
    fn is_random_access(&self, kind: u8) -> bool {
        if self.is_hevc {
            (16..=21).contains(&kind)
        } else {
            kind == 5
        }
    }

    /// Decodes the unit: the picture is `width` x `height`, and its red half is red, so the channels kept their
    /// order and the colour its value.
    pub(crate) fn assert_decodes_as(&self, unit: &[u8], width: u16, height: u16) {
        let mut bgra = vec![0u8; usize::from(width) * usize::from(height) * 4];
        let (mut decoded_width, mut decoded_height) = (0, 0);
        // SAFETY: the pointers are valid for their lengths during the call.
        let status = unsafe {
            rdx_direct_encoder_test_decode(
                self.raw,
                unit.as_ptr(),
                unit.len(),
                bgra.as_mut_ptr(),
                bgra.len(),
                &mut decoded_width,
                &mut decoded_height,
            )
        };
        assert_eq!(
            (status, decoded_width, decoded_height),
            (0, u32::from(width), u32::from(height)),
            "the access unit decodes at the size asked"
        );
        let at = (usize::from(height) / 2 * usize::from(width) + usize::from(width) / 4) * 4;
        let [blue, green, red] = [bgra[at], bgra[at + 1], bgra[at + 2]];
        let near = |decoded: u8, wanted: u8| decoded.abs_diff(wanted) <= 16;
        assert!(
            near(red, RED[0]) && near(green, RED[1]) && near(blue, RED[2]),
            "decoded RGB {red} {green} {blue}, wanted {RED:?}"
        );
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created in `new`.
        unsafe { rdx_direct_encoder_test_decoder_destroy(self.raw) };
    }
}
