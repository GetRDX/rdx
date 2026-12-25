//! macOS and Linux: the instance lock and socket live in this account's private runtime
//! directory, beside the owner's lock and socket, and are checked the way the owner's are.
//! The interface's slot is the same pair under other names in the same directory.

use super::Slot;
use crate::instance::Bootstrap;
use rdx_control::client_owner::OwnerInstance;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The instance lock's file, held for the app process's life.
const LOCK: &str = "app-instance.lock";
/// The socket later launches hand themselves over on.
const SOCKET: &str = "app-instance.sock";
/// The interface's lock and socket, as the viewer's.
const INTERFACE_LOCK: &str = "interface-instance.lock";
const INTERFACE_SOCKET: &str = "interface-instance.sock";

pub(in crate::instance) type Stream = UnixStream;

/// Bounds every read and write on `stream` by `within`, which is never zero.
pub(in crate::instance) fn set_deadline(stream: &mut Stream, within: Duration) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(within))?;
    stream.set_write_timeout(Some(within))
}

/// Whether taking a lock failed because another process holds it, as `flock` says.
pub(in crate::instance) fn is_held_elsewhere(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unsafe app instance endpoint")
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// The directory that holds the instance, this account's runtime directory, and the slot.
#[derive(Clone)]
pub(in crate::instance) struct Place {
    pub(in crate::instance) directory: PathBuf,
    pub(in crate::instance) slot: Slot,
}

impl Place {
    pub fn installed(slot: Slot) -> io::Result<Self> {
        let directory = rdx_control::runtime_dir()?;
        Ok(Self { directory, slot })
    }

    fn lock(&self) -> PathBuf {
        self.directory.join(match self.slot {
            Slot::Viewer => LOCK,
            Slot::Interface => INTERFACE_LOCK,
        })
    }

    fn socket(&self) -> PathBuf {
        self.directory.join(match self.slot {
            Slot::Viewer => SOCKET,
            Slot::Interface => INTERFACE_SOCKET,
        })
    }

    /// Takes the instance lock and listens for launches. None where another process holds
    /// it. A socket that a holder which is gone left behind is replaced.
    pub fn hold(&self) -> io::Result<Option<Holding>> {
        let uid = euid();
        let directory = fs::symlink_metadata(&self.directory)?;
        if !directory.is_dir() || directory.uid() != uid || directory.mode() & 0o777 != 0o700 {
            return Err(invalid());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(self.lock())?;
        let metadata = lock.metadata()?;
        let mode = metadata.mode() & 0o777;
        if !metadata.is_file() || metadata.uid() != uid || metadata.nlink() != 1 || mode != 0o600 {
            return Err(invalid());
        }
        // SAFETY: the descriptor is the open lock file's for the whole call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            return if is_held_elsewhere(&error) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let path = self.socket();
        match fs::symlink_metadata(&path) {
            Ok(left) if left.file_type().is_socket() && left.uid() == uid => {
                fs::remove_file(&path)?
            }
            Ok(_) => return Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        let bound = fs::symlink_metadata(&path)?;
        let holding = Holding {
            listener,
            identity: (bound.dev(), bound.ino()),
            path,
            _lock: lock,
        };
        fs::set_permissions(&holding.path, fs::Permissions::from_mode(0o600))?;
        holding.listener.set_nonblocking(true)?;
        Ok(Some(holding))
    }

    /// Connects to the instance that holds the lock. None where nothing listens: the
    /// holder is going, or has not listened yet.
    pub fn connect(&self) -> io::Result<Option<Stream>> {
        let path = self.socket();
        match fs::symlink_metadata(&path) {
            Ok(socket) if socket.file_type().is_socket() && socket.uid() == euid() => (),
            Ok(_) => return Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        match UnixStream::connect(&path) {
            Ok(stream) => {
                rdx_control::same_user(&stream)?;
                Ok(Some(stream))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Takes the channel's owner lock in the same directory.
    pub fn acquire_owner(&self) -> io::Result<rdx_client_owner::Owner> {
        rdx_client_owner::acquire_in(&self.directory)
    }

    /// Answers the CLI's bootstrap with `owner`, within `within`.
    pub fn answer(
        &self,
        bootstrap: &Bootstrap,
        owner: OwnerInstance,
        within: Duration,
    ) -> io::Result<()> {
        let mut stream = self.bootstrap_stream(bootstrap)?;
        set_deadline(&mut stream, within)?;
        super::answer_on(&mut stream, bootstrap, owner)
    }

    /// Closes the CLI's bootstrap unanswered, so that it fails at once.
    pub fn fail(&self, bootstrap: &Bootstrap) {
        // A CLI whose socket is gone has given up already.
        if let Ok(mut stream) = self.bootstrap_stream(bootstrap) {
            super::fail_on(&mut stream);
        }
    }

    /// The CLI's bootstrap socket, which must be this account's, in this directory.
    fn bootstrap_stream(&self, bootstrap: &Bootstrap) -> io::Result<UnixStream> {
        let socket = Path::new(&bootstrap.socket);
        if socket.parent() != Some(self.directory.as_path()) {
            return Err(invalid());
        }
        let metadata = fs::symlink_metadata(socket)?;
        if !metadata.file_type().is_socket() || metadata.uid() != euid() {
            return Err(invalid());
        }
        let stream = UnixStream::connect(socket)?;
        rdx_control::same_user(&stream)?;
        Ok(stream)
    }
}

/// The instance lock, held, and the socket launches arrive on, removed with it unless
/// another took its place meanwhile.
pub(in crate::instance) struct Holding {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

impl Holding {
    /// The next launch handed over within `within`, from a process of this account. None
    /// where none came.
    pub fn next(&self, within: Duration) -> io::Result<Option<Stream>> {
        let mut ready = libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let milliseconds = libc::c_int::try_from(within.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one valid pollfd, owned by this frame, for the whole call.
        let polled = unsafe { libc::poll(&mut ready, 1, milliseconds) };
        if polled < 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::Interrupted => Ok(None),
                _ => Err(error),
            };
        }
        if polled == 0 {
            return Ok(None);
        }
        match self.listener.accept() {
            // Another account's peer is turned away unread, and the instance goes on.
            Ok((stream, _)) => Ok(rdx_control::same_user(&stream).ok().map(|()| stream)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        let is_ours = fs::symlink_metadata(&self.path).is_ok_and(|socket| {
            socket.file_type().is_socket() && (socket.dev(), socket.ino()) == self.identity
        });
        if is_ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}
