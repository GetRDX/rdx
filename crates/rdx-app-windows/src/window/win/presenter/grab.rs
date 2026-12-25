//! The agent's frame grab (`rdx_presenter_windows_grab_shown` of the header): the frame on
//! the surface, copied as it was decoded. `rdx_agent::nv12` turns it into RGBA.

use std::ptr::{null_mut, NonNull};

use super::{Presenter, Raw, OK};

/// `rdx_presenter_windows_grab` of the header.
#[repr(C)]
struct RawGrab {
    /// Set by the library for a reader of another header; this one is built from the same.
    _struct_size: u32,
    frame_id: u32,
    width: u32,
    height: u32,
    y: *const u8,
    uv: *const u8,
    y_stride: u32,
    uv_stride: u32,
    matrix: u32,
    full_range: i32,
}

extern "C" {
    fn rdx_presenter_windows_grab_shown(
        presenter: *mut Raw,
        timeout_ms: u32,
        out_grab: *mut *mut RawGrab,
    ) -> i32;
    fn rdx_presenter_windows_grab_free(grab: *mut RawGrab);
}

/// A frame as decoded, NV12, in the copy the library made, which is freed when this is
/// dropped: `height` rows of `width` luma bytes, then `(height + 1) / 2` rows of
/// `(width + 1) / 2` Cb, Cr pairs.
pub struct Grab {
    raw: NonNull<RawGrab>,
}

// SAFETY: the copy belongs to this value alone; the library frees it on any thread.
unsafe impl Send for Grab {}

impl Grab {
    fn raw(&self) -> &RawGrab {
        // SAFETY: the library's copy, alive until `drop`.
        unsafe { self.raw.as_ref() }
    }

    pub fn frame_id(&self) -> u32 {
        self.raw().frame_id
    }

    pub fn size(&self) -> (u32, u32) {
        (self.raw().width, self.raw().height)
    }

    /// The luma rows and the bytes from one row's start to the next.
    pub fn luma(&self) -> (&[u8], usize) {
        let raw = self.raw();
        let stride = raw.y_stride as usize;
        // SAFETY: the header's layout: `height` rows `y_stride` apart, the last `width` long.
        let rows = unsafe { plane(raw.y, raw.height as usize, raw.width as usize, stride) };
        (rows, stride)
    }

    /// The chroma rows and the bytes from one row's start to the next.
    pub fn chroma(&self) -> (&[u8], usize) {
        let raw = self.raw();
        let stride = raw.uv_stride as usize;
        let (rows, row_bytes) = (
            (raw.height as usize).div_ceil(2),
            (raw.width as usize).div_ceil(2) * 2,
        );
        // SAFETY: as in `luma`, for the chroma rows.
        let rows = unsafe { plane(raw.uv, rows, row_bytes, stride) };
        (rows, stride)
    }

    /// The header's `RDX_PRESENTER_WINDOWS_MATRIX_*`, which
    /// `rdx_agent::nv12::Matrix::from_code` reads.
    pub fn matrix(&self) -> u32 {
        self.raw().matrix
    }

    pub fn is_full_range(&self) -> bool {
        self.raw().full_range != 0
    }
}

impl Drop for Grab {
    fn drop(&mut self) {
        // SAFETY: the copy the library made, freed once.
        unsafe { rdx_presenter_windows_grab_free(self.raw.as_ptr()) };
    }
}

/// The bytes of `rows` rows `stride` apart, the last `row_bytes` long; empty with no rows.
///
/// # Safety
/// `base` must point at that many rows, alive for the returned borrow.
unsafe fn plane<'a>(base: *const u8, rows: usize, row_bytes: usize, stride: usize) -> &'a [u8] {
    if rows == 0 || base.is_null() {
        return &[];
    }
    // SAFETY: the caller's promise.
    unsafe { std::slice::from_raw_parts(base, (rows - 1) * stride + row_bytes) }
}

impl Presenter {
    /// Waits up to `timeout_ms` for the render thread to copy the frame the surface shows, or
    /// the first one drawn. The error is the library's status: UNAVAILABLE when nothing was
    /// drawn in time, INVALID_STATE while another grab waits or once the presenter is closed.
    /// Any thread but the window's, which it would block; never after `destroy`.
    pub fn grab(self, timeout_ms: u32) -> Result<Grab, i32> {
        let mut raw = null_mut();
        // SAFETY: a live presenter, and a pointer for the library to set.
        let status = unsafe { rdx_presenter_windows_grab_shown(self.raw, timeout_ms, &mut raw) };
        match NonNull::new(raw) {
            Some(raw) if status == OK => Ok(Grab { raw }),
            _ => Err(status),
        }
    }
}
