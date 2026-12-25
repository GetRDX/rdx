use rdx_session::clipboard::{MAX_IMAGE_BYTES, MAX_TEXT_BYTES};
use rdx_viewer_core::facade::{ClipboardFailure, ClipboardRead, PlatformClipboard};

mod native;

/// The deadline stops accepting a result and starts cleanup; it does not bound reaping.
/// Windows cleanup polls for up to 100 ms, in 10 ms intervals, after cancellation.
/// macOS joins the child supervisor to reap its process, with no finite reap-time bound.
/// Linux's worker is a thread of this process on the X11 selection: cleanup waits up to
/// 100 ms for it and then leaves it, and the X server holds no text, so what was written
/// stays on the clipboard while this process lives or until another program takes it.
/// OS scheduling can also delay return. Concurrent calls queue up to their deadline; only an
/// unfinished worker closes the slot.
#[derive(Default)]
pub(super) struct Clipboard {
    slot: native::Slot,
}

impl PlatformClipboard for Clipboard {
    fn read_text(&self, deadline_ms: u32) -> ClipboardRead {
        if deadline_ms == 0 {
            return ClipboardRead::Failed {
                reason: ClipboardFailure::TimedOut,
            };
        }
        native::read(&self.slot, false, deadline_ms)
    }

    fn read_any(&self, deadline_ms: u32) -> ClipboardRead {
        if deadline_ms == 0 {
            return ClipboardRead::Failed {
                reason: ClipboardFailure::TimedOut,
            };
        }
        native::read(&self.slot, rdx_clipboard::PICTURES, deadline_ms)
    }

    fn write_text(&self, text: String, deadline_ms: u32) -> Option<ClipboardFailure> {
        if deadline_ms == 0 {
            return Some(ClipboardFailure::TimedOut);
        }
        if text.len() > MAX_TEXT_BYTES {
            return Some(ClipboardFailure::TooLarge);
        }
        // Win32 uses a NUL terminator; accepting one would silently truncate the transfer.
        if text.contains('\0') {
            return Some(ClipboardFailure::Failed);
        }
        native::write(&self.slot, text, deadline_ms)
    }

    fn write_picture(&self, png: Vec<u8>, deadline_ms: u32) -> Option<ClipboardFailure> {
        if deadline_ms == 0 {
            return Some(ClipboardFailure::TimedOut);
        }
        if !rdx_clipboard::PICTURES {
            return Some(ClipboardFailure::Failed);
        }
        if png.len() > MAX_IMAGE_BYTES {
            return Some(ClipboardFailure::TooLarge);
        }
        native::write_picture(&self.slot, png, deadline_ms)
    }

    /// Pictures where the shared worker moves them: macOS and Windows, not yet Linux.
    fn pictures(&self) -> bool {
        rdx_clipboard::PICTURES
    }

    fn request_access(&self, deadline_ms: u32) -> Option<ClipboardFailure> {
        if deadline_ms == 0 {
            return Some(ClipboardFailure::TimedOut);
        }
        native::access(&self.slot, deadline_ms)
    }

    /// The shared worker's mark, asked in this process: it reads no contents, so it takes
    /// no slot and needs no access.
    fn change_mark(&self) -> Option<u64> {
        rdx_clipboard::change_mark()
    }
}

#[cfg(test)]
mod tests {
    use super::Clipboard;
    use rdx_session::clipboard::MAX_TEXT_BYTES;
    use rdx_viewer_core::facade::{ClipboardFailure, ClipboardRead, PlatformClipboard};

    #[test]
    fn clipboard_refuses_text_above_the_utf8_byte_limit() {
        let clipboard = Clipboard::default();
        let text = "\u{00e9}".repeat(MAX_TEXT_BYTES / 2 + 1);
        assert_eq!(
            clipboard.write_text(text, 1_000),
            Some(ClipboardFailure::TooLarge)
        );
    }

    #[test]
    fn clipboard_refuses_embedded_nul_before_native_write() {
        let clipboard = Clipboard::default();
        assert_eq!(
            clipboard.write_text(String::from("\0"), 1_000),
            Some(ClipboardFailure::Failed)
        );
    }

    #[test]
    fn clipboard_refuses_expired_read_write_and_access() {
        let clipboard = Clipboard::default();
        assert_eq!(
            clipboard.read_text(0),
            ClipboardRead::Failed {
                reason: ClipboardFailure::TimedOut
            }
        );
        assert_eq!(
            clipboard.write_text(String::new(), 0),
            Some(ClipboardFailure::TimedOut)
        );
        assert_eq!(
            clipboard.request_access(0),
            Some(ClipboardFailure::TimedOut)
        );
    }
}
