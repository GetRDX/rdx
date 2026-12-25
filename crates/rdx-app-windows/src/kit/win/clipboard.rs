//! Text put on this computer's clipboard: the session's diagnostics.
//!
//! Another program can hold the clipboard open for a moment, so opening it is tried a few
//! times. A clipboard that stays closed is a false answer, not a wait.

use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

/// `CF_UNICODETEXT`.
const UNICODE_TEXT: u32 = 13;
const TRIES: u32 = 5;
const PAUSE: Duration = Duration::from_millis(10);

/// Opens the clipboard for `owner`, and closes it when dropped.
struct Open;

impl Open {
    fn new(owner: HWND) -> Option<Open> {
        for attempt in 0..TRIES {
            // SAFETY: opens the clipboard for a window of this thread.
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                return Some(Open);
            }
            if attempt + 1 < TRIES {
                std::thread::sleep(PAUSE);
            }
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: closes the clipboard this value opened.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Puts `text` on the clipboard. False when it could not be. The block is made and filled
/// before the clipboard is emptied, so a failed allocation leaves what was on it.
pub fn set_text(owner: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    let Some(_open) = Open::new(owner) else {
        return false;
    };
    // SAFETY: a moveable block of the size of the text and its terminator, filled while it
    // is locked and handed to the clipboard, which owns it once it takes it.
    unsafe {
        let Ok(block) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let target = GlobalLock(block).cast::<u16>();
        if target.is_null() {
            let _ = GlobalFree(Some(block));
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
        let _ = GlobalUnlock(block);
        if EmptyClipboard().is_err() {
            let _ = GlobalFree(Some(block));
            return false;
        }
        // The clipboard owns the block once it took it; if it did not, it is ours to free.
        if SetClipboardData(UNICODE_TEXT, Some(HANDLE(block.0))).is_ok() {
            true
        } else {
            let _ = GlobalFree(Some(block));
            false
        }
    }
}
