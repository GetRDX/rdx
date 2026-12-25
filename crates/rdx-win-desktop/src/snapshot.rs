//! One still picture of the primary monitor, for a host's thumbnail, taken through GDI beside
//! whatever a session captures.

use std::fmt;

unsafe extern "C" {
    fn rdx_snapshot_primary(
        max_edge: u32,
        pixels: *mut u8,
        capacity: usize,
        width: *mut u32,
        height: *mut u32,
    ) -> i32;
}

/// A picture of `width` by `height` BGRA pixels, top row first, with no padding between rows.
#[derive(Debug)]
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Why there is no picture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotError {
    /// The input desktop is not this session's Default desktop (the lock screen, the secure
    /// desktop, another session), or there is no primary monitor.
    NotShown,
    /// GDI did not copy the picture.
    Failed,
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotShown => "the shared desktop is not shown",
            Self::Failed => "the desktop could not be copied",
        })
    }
}

impl std::error::Error for SnapshotError {}

/// The primary monitor, scaled with GDI's halftone stretch so its longer side is at most
/// `max_edge` pixels and never enlarged. Blocks for the copy, so it is called off any session's
/// thread; it does not touch a running Desktop Duplication.
pub fn snapshot_primary(max_edge: u32) -> Result<Snapshot, SnapshotError> {
    let edge = max_edge as usize;
    let mut pixels = vec![0u8; edge * edge * 4];
    let (mut width, mut height) = (0u32, 0u32);
    // SAFETY: `pixels` holds `capacity` bytes, which the call writes at most; the sizes are
    // written through valid pointers, and nothing is kept after it returns.
    let outcome = unsafe {
        rdx_snapshot_primary(
            max_edge,
            pixels.as_mut_ptr(),
            pixels.len(),
            &mut width,
            &mut height,
        )
    };
    match outcome {
        0 => {
            pixels.truncate(width as usize * height as usize * 4);
            Ok(Snapshot {
                width,
                height,
                pixels,
            })
        }
        1 => Err(SnapshotError::NotShown),
        _ => Err(SnapshotError::Failed),
    }
}
