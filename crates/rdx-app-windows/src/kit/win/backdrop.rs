//! What a window asks of the Desktop Window Manager for Windows 11's look: a frame that
//! follows the light or dark scheme.
//!
//! Every request is answered by the system or ignored.

use std::ffi::c_void;
use std::mem::size_of;

use windows::core::BOOL;
use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE,
};

use crate::kit::Rgba;

fn set<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: &T) -> bool {
    // SAFETY: `value` is a live value of the size the call is told, and `hwnd` is a window of
    // the caller's thread.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute,
            std::ptr::from_ref(value).cast::<c_void>(),
            size_of::<T>() as u32,
        )
    }
    .is_ok()
}

/// Asks for a dark or a light frame (the caption and its buttons, and the window's border),
/// to match what the window draws. Windows before 10 version 2004 ignore it.
pub fn set_dark_frame(hwnd: HWND, is_dark: bool) {
    let value = BOOL::from(is_dark);
    let _ = set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &value);
}

/// Colours the caption, for a window whose content is one colour of its own (a session's
/// letterbox). Windows 11 only; Windows 10 ignores it.
pub fn set_caption_color(hwnd: HWND, color: Rgba) {
    let value =
        COLORREF(u32::from(color.r) | (u32::from(color.g) << 8) | (u32::from(color.b) << 16));
    let _ = set(hwnd, DWMWA_CAPTION_COLOR, &value);
}
