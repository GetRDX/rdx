//! One application's window captured by itself (`native/window_capture.cpp`):
//! Windows.Graphics.Capture of the window, whose pictures go to the Direct encoder attached. The
//! picture holds the window alone, so nothing of the desktop, of another window or of another
//! output reaches the viewer, whatever lies in front of the window.

use crate::direct_encoder::DirectEncoder;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const OPENED: i32 = 0;
const UNSUPPORTED: i32 = 1;
const STATUS_CLOSED: u32 = 1 << 0;
const STATUS_FAILED: u32 = 1 << 1;
const STATUS_SHOWS_OWNED: u32 = 1 << 2;

/// `CaptureStatus` in `window_capture.cpp`.
#[repr(C)]
#[derive(Default)]
struct NativeStatus {
    width: u32,
    height: u32,
    frames: u64,
    flags: u32,
}

const _: () = assert!(std::mem::size_of::<NativeStatus>() == 24);

unsafe extern "C" {
    fn rdx_window_capture_supported() -> i32;
    fn rdx_window_capture_open(handle: u64, out: *mut *mut c_void) -> i32;
    fn rdx_window_capture_close(capture: *mut c_void);
    fn rdx_window_capture_attach(capture: *mut c_void, encoder: *mut c_void);
    fn rdx_window_capture_set_hold(capture: *mut c_void, is_held: i32);
    fn rdx_window_capture_set_cursor(capture: *mut c_void, draws: i32);
    fn rdx_window_capture_status(capture: *mut c_void, out: *mut NativeStatus);
}

/// Whether this Windows captures one window by itself (Windows 10 1903 and later), asked once. A
/// host that cannot answers no `app-window`: it never shows a window cut from the desktop.
pub fn can_capture_windows() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    // SAFETY: no arguments; it activates and releases system factories only.
    *CAN.get_or_init(|| unsafe { rdx_window_capture_supported() } == 1)
}

/// Why a window's capture did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// This Windows cannot capture a window by itself.
    Unsupported,
    /// This window could not be captured: gone, or the GPU refused.
    Failed,
}

/// How a window's capture stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStatus {
    /// The size of its newest picture, in pixels; None before the first.
    pub size: Option<(u32, u32)>,
    /// How many pictures it has taken.
    pub frames: u64,
    /// The window is gone, as the system says.
    pub is_closed: bool,
    /// The capture can take no more pictures.
    pub has_failed: bool,
    /// Windows takes the window's own windows (menus, popups, dialogs) into its pictures
    /// (Windows 11 24H2 and later). False whenever Windows did not say so.
    pub shows_owned: bool,
}

/// One window's capture, which runs until dropped. It starts with its pictures held: none goes to
/// an encoder before [`Self::set_hold`] lets them.
pub struct WindowCapture {
    raw: NonNull<c_void>,
    /// The encoder the native side was given, kept alive while it may hand it pictures.
    encoder: Mutex<Option<Arc<DirectEncoder>>>,
}

// SAFETY: every native call takes the capture's own lock.
unsafe impl Send for WindowCapture {}
// SAFETY: as above.
unsafe impl Sync for WindowCapture {}

impl WindowCapture {
    /// Starts capturing the window of `handle`.
    pub fn open(handle: u64) -> Result<Self, OpenError> {
        let mut raw = ptr::null_mut();
        // SAFETY: `raw` is written only on success, with a capture closed once in drop.
        let opened = unsafe { rdx_window_capture_open(handle, &mut raw) };
        match (opened, NonNull::new(raw)) {
            (OPENED, Some(raw)) => Ok(Self {
                raw,
                encoder: Mutex::new(None),
            }),
            (UNSUPPORTED, _) => Err(OpenError::Unsupported),
            _ => Err(OpenError::Failed),
        }
    }

    /// The encoder the window's pictures go to from now on, None for none; one attached gets the
    /// newest picture at once unless pictures are held. Returns the encoder it replaces, which
    /// the caller drops with no lock of its own held.
    pub fn attach(&self, encoder: Option<Arc<DirectEncoder>>) -> Option<Arc<DirectEncoder>> {
        let mut held = self.encoder.lock().unwrap_or_else(PoisonError::into_inner);
        let raw = encoder
            .as_ref()
            .map_or(ptr::null_mut(), |encoder| encoder.raw());
        // SAFETY: the capture is live, and the encoder stays alive in `held` while the native side
        // may use it: it is replaced there only after the native side let go of it.
        unsafe { rdx_window_capture_attach(self.raw.as_ptr(), raw) };
        std::mem::replace(&mut *held, encoder)
    }

    /// Whether the encoder is given no picture: while the window is minimised, cloaked or
    /// unreadable. Released, it gets the newest one at once.
    pub fn set_hold(&self, is_held: bool) {
        // SAFETY: the capture is live.
        unsafe { rdx_window_capture_set_hold(self.raw.as_ptr(), i32::from(is_held)) };
    }

    /// Whether the pointer is drawn into the pictures: while the viewer does not draw it itself,
    /// as on a Mac. A Windows version that cannot leave it out always draws it.
    pub fn set_draws_cursor(&self, draws: bool) {
        // SAFETY: the capture is live.
        unsafe { rdx_window_capture_set_cursor(self.raw.as_ptr(), i32::from(draws)) };
    }

    pub fn status(&self) -> CaptureStatus {
        let mut native = NativeStatus::default();
        // SAFETY: the capture is live, and the call writes only `native`.
        unsafe { rdx_window_capture_status(self.raw.as_ptr(), &mut native) };
        CaptureStatus {
            size: (native.width > 0 && native.height > 0).then_some((native.width, native.height)),
            frames: native.frames,
            is_closed: native.flags & STATUS_CLOSED != 0,
            has_failed: native.flags & STATUS_FAILED != 0,
            shows_owned: native.flags & STATUS_SHOWS_OWNED != 0,
        }
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        // SAFETY: closed once; no picture reaches the encoder after this returns, so it may go.
        unsafe { rdx_window_capture_close(self.raw.as_ptr()) };
    }
}
