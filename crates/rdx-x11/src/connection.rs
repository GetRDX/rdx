use crate::{server::ServerIdentity, CaptureError};
use std::{
    cell::Cell,
    io,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::net::UnixStream,
    time::Duration,
};
use x11rb::{
    rust_connection::{DefaultStream, PollMode, RustConnection, Stream},
    utils::RawFdContainer,
};

/// How long a connect refused for a full listen backlog waits before it is tried again.
const BACKLOG_RETRY_US: u64 = 5_000;

pub fn input_time() -> Result<Duration, CaptureError> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0
        || time.tv_sec < 0
        || !(0..1_000_000_000).contains(&time.tv_nsec)
    {
        return Err(CaptureError::Io);
    }
    Ok(Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

pub(crate) fn now_us() -> io::Result<u64> {
    u64::try_from(
        input_time()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?
            .as_micros(),
    )
    .map_err(|_| io::Error::from_raw_os_error(libc::EOVERFLOW))
}

pub(crate) fn wait_fd(fd: i32, events: i16, deadline: u64, revoke: Option<i32>) -> io::Result<()> {
    loop {
        let now = now_us()?;
        if now >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut fds = [
            libc::pollfd {
                fd,
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: revoke.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = ((deadline - now).div_ceil(1000)).min(10) as i32;
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if fds[1].revents != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if fds[0].revents & (events | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(());
        }
    }
}

pub(crate) struct DeadlineStream {
    stream: DefaultStream,
    deadline: Cell<u64>,
    budget: Cell<usize>,
    revoke: i32,
    cleanup: Cell<bool>,
    retired: Cell<bool>,
}
impl DeadlineStream {
    pub fn begin(&self, deadline: u64, cleanup: bool) {
        self.deadline.set(deadline);
        self.budget.set(1024 * 1024);
        self.cleanup.set(cleanup);
    }
    pub fn retire(&self) {
        self.retired.set(true);
        unsafe {
            libc::shutdown(self.stream.as_raw_fd(), libc::SHUT_RDWR);
        }
    }
    fn check(&self) -> io::Result<()> {
        if self.retired.get() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if now_us()? >= self.deadline.get() || self.budget.get() == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if !self.cleanup.get() {
            let mut fd = libc::pollfd {
                fd: self.revoke,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut fd, 1, 0) } > 0 && fd.revents != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    }
    pub fn peer(&self) -> Result<ServerIdentity, CaptureError> {
        ServerIdentity::from_fd(self.stream.as_raw_fd())
    }
}
impl Stream for DeadlineStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        self.check()?;
        let events = if mode.readable() { libc::POLLIN } else { 0 }
            | if mode.writable() { libc::POLLOUT } else { 0 };
        wait_fd(
            self.stream.as_raw_fd(),
            events,
            self.deadline.get(),
            (!self.cleanup.get()).then_some(self.revoke),
        )
    }
    fn read(&self, bytes: &mut [u8], _fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        loop {
            self.check()?;
            let length = bytes.len().min(self.budget.get());
            let count = unsafe {
                libc::recv(
                    self.stream.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    length,
                    libc::MSG_DONTWAIT,
                )
            };
            if count >= 0 {
                self.budget.set(self.budget.get() - count as usize);
                return Ok(count as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    fn write(&self, bytes: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        if !fds.is_empty() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        loop {
            self.check()?;
            let length = bytes.len().min(self.budget.get());
            let count = unsafe {
                libc::send(
                    self.stream.as_raw_fd(),
                    bytes.as_ptr().cast(),
                    length,
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if count >= 0 {
                self.budget.set(self.budget.get() - count as usize);
                return Ok(count as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// A connected display socket whose server may receive this session's authorization.
struct Opened {
    stream: DefaultStream,
    screen: usize,
    server: ServerIdentity,
    auth_name: Vec<u8>,
    auth_data: Vec<u8>,
}

/// Connects to the display's socket in the filesystem only, never the abstract namespace that
/// any local user may bind, and checks who runs the server before reading the authorization
/// that the X11 setup sends it.
fn open(display: &str, deadline: u64, revoke: Option<i32>) -> Result<Opened, CaptureError> {
    let local = display
        .strip_prefix("unix:")
        .or_else(|| display.strip_prefix(':'))
        .ok_or(CaptureError::Environment)?;
    let mut parts = local.split('.');
    let number: u16 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or(CaptureError::Environment)?;
    let screen: usize = parts
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| CaptureError::Environment)?;
    if parts.next().is_some() {
        return Err(CaptureError::Environment);
    }
    let path = format!("/tmp/.X11-unix/X{number}");
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(CaptureError::Io);
    }
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if path.len() >= address.sun_path.len() {
        return Err(CaptureError::Environment);
    }
    for (dst, src) in address.sun_path.iter_mut().zip(path.as_bytes()) {
        *dst = *src as libc::c_char;
    }
    connect_socket(fd, &address, deadline, revoke)?;
    let server = ServerIdentity::from_fd(fd)?;
    let (stream, (family, address)) =
        DefaultStream::from_unix_stream(socket).map_err(|_| CaptureError::Io)?;
    let (auth_name, auth_data) = x11rb_protocol::xauth::get_auth(family, &address, number)
        .map_err(|_| CaptureError::Unavailable)?
        .unwrap_or_default();
    Ok(Opened {
        stream,
        screen,
        server,
        auth_name,
        auth_data,
    })
}

/// Linux answers a non-blocking AF_UNIX connect with EAGAIN while the server's listen backlog
/// is full and starts no connect, so it is tried again until the deadline, as a blocking
/// connect (x11rb's own) would wait.
fn connect_socket(
    fd: i32,
    address: &libc::sockaddr_un,
    deadline: u64,
    revoke: Option<i32>,
) -> Result<(), CaptureError> {
    loop {
        let result = unsafe {
            libc::connect(
                fd,
                (address as *const libc::sockaddr_un).cast(),
                std::mem::size_of_val(address) as libc::socklen_t,
            )
        };
        if result == 0 {
            return Ok(());
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::EAGAIN) => {
                let now = now_us().map_err(|_| CaptureError::Io)?;
                if now >= deadline {
                    return Err(CaptureError::Timeout);
                }
                // No descriptor becomes ready when the backlog drains: wait only on the revoke.
                match wait_fd(-1, 0, deadline.min(now + BACKLOG_RETRY_US), revoke) {
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                    _ => return Err(CaptureError::Timeout),
                }
            }
            Some(libc::EINPROGRESS) => {
                wait_fd(fd, libc::POLLOUT, deadline, revoke).map_err(|_| CaptureError::Timeout)?;
                let mut error = 0_i32;
                let mut size = std::mem::size_of_val(&error) as libc::socklen_t;
                if unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&mut error as *mut i32).cast(),
                        &mut size,
                    )
                } != 0
                    || error != 0
                {
                    return Err(CaptureError::Unavailable);
                }
                return Ok(());
            }
            _ => return Err(CaptureError::Unavailable),
        }
    }
}

/// The capture worker's connection: its socket connect is bounded by `deadline`, and the
/// connection blocks from then on, as x11rb's own connect does.
pub(crate) fn connect_blocking(
    display: &str,
    deadline: u64,
) -> Result<(RustConnection, usize, ServerIdentity), CaptureError> {
    let opened = open(display, deadline, None)?;
    let connection = RustConnection::connect_to_stream_with_auth_info(
        opened.stream,
        opened.screen,
        opened.auth_name,
        opened.auth_data,
    )
    .map_err(|_| CaptureError::Unavailable)?;
    Ok((connection, opened.screen, opened.server))
}

/// A connection to the local display for a part of the host beside capture and input, such as
/// its clipboard owner, made by the same rules: the display's socket in the filesystem alone,
/// and a server run by root or by this user before it is sent the authorization. Its socket
/// connect is bounded by `within`, and the connection blocks from then on.
pub fn connect_display(
    display: &str,
    within: Duration,
) -> Result<(RustConnection, usize), CaptureError> {
    let within = u64::try_from(within.as_micros()).map_err(|_| CaptureError::Environment)?;
    let deadline = now_us()
        .map_err(|_| CaptureError::Io)?
        .saturating_add(within);
    let (connection, screen, _server) = connect_blocking(display, deadline)?;
    Ok((connection, screen))
}

/// The input worker's connection: every read and write is bounded and revocable.
pub(crate) fn connect(
    display: &str,
    deadline: u64,
    revoke: i32,
) -> Result<(RustConnection<DeadlineStream>, usize), CaptureError> {
    let Opened {
        stream,
        screen,
        server: _,
        auth_name,
        auth_data,
    } = open(display, deadline, Some(revoke))?;
    let stream = DeadlineStream {
        stream,
        deadline: Cell::new(deadline),
        budget: Cell::new(1024 * 1024),
        revoke,
        cleanup: Cell::new(false),
        retired: Cell::new(false),
    };
    let connection =
        RustConnection::connect_to_stream_with_auth_info(stream, screen, auth_name, auth_data)
            .map_err(|_| CaptureError::Unavailable)?;
    Ok((connection, screen))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_deadline_cannot_revive_retired_stream() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let (stream, _) = DefaultStream::from_unix_stream(socket).unwrap();
        let stream = DeadlineStream {
            stream,
            deadline: Cell::new(now_us().unwrap() + 1_000_000),
            budget: Cell::new(100),
            revoke: -1,
            cleanup: Cell::new(false),
            retired: Cell::new(false),
        };
        stream.retire();
        stream.begin(now_us().unwrap() + 1_000_000, true);
        assert!(stream.write(&[1, 2, 3], &mut Vec::new()).is_err());
        let mut bytes = [0; 3];
        assert_eq!(std::io::Read::read(&mut peer, &mut bytes).unwrap(), 0);
    }
}
