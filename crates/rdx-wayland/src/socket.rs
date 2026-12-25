//! The compositor's socket: `$WAYLAND_DISPLAY` in `$XDG_RUNTIME_DIR` when the host was started
//! inside the desktop, else the one `wayland-N` socket in this account's runtime directory, so
//! a host started from SSH or a service of the same account finds the account's desktop. A
//! socket another account owns is never used.

use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketError {
    /// No socket was found.
    None,
    /// More than one socket and none named.
    Ambiguous,
    /// A socket that is not this account's, or not a socket.
    NotOwned,
    /// The socket did not take the connection.
    Refused,
}

/// The runtime directory: `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
}

/// The socket path the host connects to.
pub fn find_socket() -> Result<PathBuf, SocketError> {
    let dir = runtime_dir();
    let named = std::env::var_os("WAYLAND_DISPLAY").map(PathBuf::from);
    let path = match named {
        Some(name) if name.is_absolute() => name,
        Some(name) if !name.as_os_str().is_empty() => dir.join(name),
        _ => only_socket(&dir)?,
    };
    owned(&path)?;
    Ok(path)
}

fn only_socket(dir: &Path) -> Result<PathBuf, SocketError> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)
        .map_err(|_| SocketError::None)?
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_display = name
            .strip_prefix("wayland-")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()));
        if is_display {
            found.push(entry.path());
        }
    }
    match found.len() {
        0 => Err(SocketError::None),
        1 => Ok(found.remove(0)),
        _ => Err(SocketError::Ambiguous),
    }
}

fn owned(path: &Path) -> Result<(), SocketError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| SocketError::None)?;
    if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(SocketError::NotOwned);
    }
    Ok(())
}

/// Connects to the compositor's socket.
pub(crate) fn connect() -> Result<UnixStream, SocketError> {
    let path = find_socket()?;
    UnixStream::connect(path).map_err(|_| SocketError::Refused)
}
