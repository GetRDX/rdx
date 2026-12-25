//! Harness support for the Direct media encoder: synthetic BGRA textures on the adapter
//! that drives the primary display, and a Media Foundation H.264 decode check. The encoder tests
//! and the encoder probe use them; the host never does.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

const STATUS_OK: u32 = 0;

unsafe extern "C" {
    fn rdx_win_test_source_create(width: u32, height: u32, out: *mut *mut c_void) -> u32;
    fn rdx_win_test_source_draw(source: *mut c_void, pattern: u32, argument: u32) -> u32;
    fn rdx_win_test_source_texture(source: *mut c_void) -> *mut c_void;
    fn rdx_win_test_source_destroy(source: *mut c_void);
    fn rdx_win_decoder_create(out: *mut *mut c_void) -> u32;
    fn rdx_win_decoder_decode(
        decoder: *mut c_void,
        data: *const u8,
        length: usize,
        time_us: i64,
        frames: *mut u32,
        width: *mut u32,
        height: *mut u32,
    ) -> u32;
    fn rdx_win_decoder_luma_mean(
        decoder: *mut c_void,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        mean: *mut f64,
    ) -> u32;
    fn rdx_win_decoder_chroma_mean(
        decoder: *mut c_void,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        cb: *mut f64,
        cr: *mut f64,
    ) -> u32;
    fn rdx_win_decoder_destroy(decoder: *mut c_void);
}

/// What a synthetic texture shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// One colour, 0xRRGGBB.
    Solid(u32),
    /// A still page of dark text on white.
    Text,
    /// The page with this many characters typed at the end of one line.
    Typing(u32),
    /// The page scrolled by this many pixels: every pixel changes.
    Scroll(u32),
    /// Page number n of different text, which motion search cannot predict.
    Page(u32),
    /// The left half one colour, 0xRRGGBB, and the right half its complement.
    Halves(u32),
}

impl Pattern {
    fn native(self) -> (u32, u32) {
        match self {
            Self::Solid(colour) => (0, colour & 0x00ff_ffff),
            Self::Text => (1, 0),
            Self::Typing(characters) => (2, characters),
            Self::Scroll(pixels) => (3, pixels),
            Self::Page(page) => (4, page),
            Self::Halves(colour) => (5, colour & 0x00ff_ffff),
        }
    }
}

/// A BGRA texture on its own D3D11 device (multithread protected, video support).
pub struct TestSource {
    raw: NonNull<c_void>,
}

impl TestSource {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        let mut raw = ptr::null_mut();
        // SAFETY: `raw` is a valid out pointer.
        let status = unsafe { rdx_win_test_source_create(width, height, &mut raw) };
        (status == STATUS_OK)
            .then_some(())
            .and(NonNull::new(raw))
            .map(|raw| Self { raw })
    }

    /// Draws `pattern` into the texture.
    pub fn draw(&mut self, pattern: Pattern) -> Option<()> {
        let (pattern, argument) = pattern.native();
        // SAFETY: the source is live.
        (unsafe { rdx_win_test_source_draw(self.raw.as_ptr(), pattern, argument) } == STATUS_OK)
            .then_some(())
    }

    /// The `ID3D11Texture2D`, borrowed for as long as the source lives.
    pub fn texture(&self) -> *mut c_void {
        // SAFETY: the source is live.
        unsafe { rdx_win_test_source_texture(self.raw.as_ptr()) }
    }
}

impl Drop for TestSource {
    fn drop(&mut self) {
        // SAFETY: destroyed once.
        unsafe { rdx_win_test_source_destroy(self.raw.as_ptr()) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// Pictures that came out for this access unit.
    pub frames: u32,
    pub width: u32,
    pub height: u32,
}

/// The Microsoft H.264 decoder transform in low-latency mode. It holds the COM
/// initialization of the thread that created it, so it stays on that thread.
pub struct Decoder {
    raw: NonNull<c_void>,
    _thread_bound: std::marker::PhantomData<*const ()>,
}

impl Decoder {
    pub fn new() -> Option<Self> {
        let mut raw = ptr::null_mut();
        // SAFETY: `raw` is a valid out pointer.
        let status = unsafe { rdx_win_decoder_create(&mut raw) };
        (status == STATUS_OK)
            .then_some(())
            .and(NonNull::new(raw))
            .map(|raw| Self {
                raw,
                _thread_bound: std::marker::PhantomData,
            })
    }

    /// Decodes one Annex-B access unit.
    pub fn decode(&mut self, access_unit: &[u8], time_us: i64) -> Option<Decoded> {
        let (mut frames, mut width, mut height) = (0, 0, 0);
        // SAFETY: the slice and out pointers are valid for the call.
        let status = unsafe {
            rdx_win_decoder_decode(
                self.raw.as_ptr(),
                access_unit.as_ptr(),
                access_unit.len(),
                time_us,
                &mut frames,
                &mut width,
                &mut height,
            )
        };
        (status == STATUS_OK).then_some(Decoded {
            frames,
            width,
            height,
        })
    }

    /// Mean luma of the last decoded picture inside a rectangle.
    pub fn luma_mean(&self, x: u32, y: u32, width: u32, height: u32) -> Option<f64> {
        let mut mean = 0.0;
        // SAFETY: the decoder is live and `mean` a valid out pointer.
        let status =
            unsafe { rdx_win_decoder_luma_mean(self.raw.as_ptr(), x, y, width, height, &mut mean) };
        (status == STATUS_OK).then_some(mean)
    }

    /// Mean Cb and Cr of the last decoded picture inside a rectangle, its edges taken to even
    /// positions.
    pub fn chroma_mean(&self, x: u32, y: u32, width: u32, height: u32) -> Option<(f64, f64)> {
        let (mut cb, mut cr) = (0.0, 0.0);
        // SAFETY: the decoder is live and `cb` and `cr` valid out pointers.
        let status = unsafe {
            rdx_win_decoder_chroma_mean(self.raw.as_ptr(), x, y, width, height, &mut cb, &mut cr)
        };
        (status == STATUS_OK).then_some((cb, cr))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: destroyed once, on the thread that created it.
        unsafe { rdx_win_decoder_destroy(self.raw.as_ptr()) };
    }
}
