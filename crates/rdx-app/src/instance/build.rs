//! The identity of the file this process runs from, as it is at the start, so that a running
//! app can tell a launch of its own build from one of an update: macOS swaps an update into
//! the one install path, so another file stands there; Windows installs each build in a
//! directory of its own, so the launched file is another one.

use std::io;
use std::path::Path;

/// The identity of the executable this process runs from, or None where it cannot be read:
/// a file that cannot be read is no build of anyone's.
pub(super) fn current() -> Option<String> {
    let path = std::env::current_exe().ok()?;
    of(&path).ok()
}

/// The file's device, its number on that device, its size and when it was last written.
#[cfg(unix)]
fn of(path: &Path) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata(path)?;
    Ok(format!(
        "{}:{}:{}:{}.{:09}",
        file.dev(),
        file.ino(),
        file.size(),
        file.mtime(),
        file.mtime_nsec()
    ))
}

/// The file's volume, its index on that volume, its size and when it was last written.
#[cfg(windows)]
fn of(path: &Path) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let file = std::fs::File::open(path)?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is the open file's for the whole call, and the structure is ours.
    let is_read = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) };
    if is_read == 0 {
        return Err(io::Error::last_os_error());
    }
    let index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    let size = (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow);
    let written = information.ftLastWriteTime;
    let written = (u64::from(written.dwHighDateTime) << 32) | u64::from(written.dwLowDateTime);
    Ok(format!(
        "{}:{index}:{size}:{written}",
        information.dwVolumeSerialNumber
    ))
}
