use rdx_control::client_owner::wire::{
    self, Channel, ParentCommand, ParentEvent, TerminalCommand, TerminalEvent,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Cursor},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    pin::Pin,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::{
    io::{unix::AsyncFd, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{
        unix::{OwnedReadHalf, OwnedWriteHalf},
        UnixListener, UnixStream,
    },
};
use zeroize::Zeroizing;

const FRAME_DEADLINE: Duration = Duration::from_secs(5);

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid owner transport")
}

async fn frame(
    reader: &mut (impl AsyncRead + Unpin),
    maximum: usize,
) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header[..1]).await?;
    tokio::time::timeout(FRAME_DEADLINE, async {
        reader.read_exact(&mut header[1..]).await?;
        let length = u32::from_be_bytes(header) as usize;
        if !(2..=maximum).contains(&length) {
            return Err(invalid());
        }
        let mut bytes = Zeroizing::new(vec![0; length + 4]);
        bytes[..4].copy_from_slice(&header);
        reader.read_exact(&mut bytes[4..]).await?;
        Ok(bytes)
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    tokio::time::timeout(FRAME_DEADLINE, async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

struct Pipe(AsyncFd<OwnedFd>);

impl Pipe {
    fn inherited(fd: RawFd) -> io::Result<Self> {
        let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(copy) };
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(copy, metadata.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let kind = unsafe { metadata.assume_init() }.st_mode & libc::S_IFMT;
        if kind != libc::S_IFIFO && kind != libc::S_IFSOCK {
            return Err(invalid());
        }
        let flags = unsafe { libc::fcntl(copy, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(copy, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `owned` is the duplicate made above, which nothing else holds. The
        // `AsyncFd` takes ownership of it, so it stays open, and `OwnedFd::as_raw_fd`
        // keeps returning that number, until the `AsyncFd` deregisters it and drops it.
        Ok(Self(unsafe { AsyncFd::register(owned) }?))
    }
}

impl AsyncRead for Pipe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut ready = ready!(self.0.poll_read_ready(cx))?;
            let result = ready.try_io(|fd| {
                let destination = buffer.initialize_unfilled();
                let count = unsafe {
                    libc::read(
                        fd.as_raw_fd(),
                        destination.as_mut_ptr().cast(),
                        destination.len(),
                    )
                };
                if count < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(count as usize)
                }
            });
            match result {
                Ok(Ok(count)) => {
                    buffer.advance(count);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_) => continue,
            }
        }
    }
}

impl AsyncWrite for Pipe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut ready = ready!(self.0.poll_write_ready(cx))?;
            match ready.try_io(|fd| {
                let count =
                    unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
                if count < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(count as usize)
                }
            }) {
                Ok(result) => return Poll::Ready(result),
                Err(_) => continue,
            }
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

pub struct Controller(ControllerReader, ControllerWriter);
pub struct ControllerReader(Pipe);
pub struct ControllerWriter(Pipe);

impl Controller {
    pub fn inherited() -> io::Result<Self> {
        Ok(Self(
            ControllerReader(Pipe::inherited(libc::STDIN_FILENO)?),
            ControllerWriter(Pipe::inherited(libc::STDOUT_FILENO)?),
        ))
    }
    #[cfg(test)]
    pub(crate) fn from_stream(stream: std::os::unix::net::UnixStream) -> io::Result<Self> {
        Ok(Self(
            ControllerReader(Pipe::inherited(stream.as_raw_fd())?),
            ControllerWriter(Pipe::inherited(stream.as_raw_fd())?),
        ))
    }
    #[cfg(target_os = "linux")]
    pub fn clipboard_pipe() -> io::Result<Self> {
        Ok(Self(
            ControllerReader(Pipe::inherited(3)?),
            ControllerWriter(Pipe::inherited(3)?),
        ))
    }
    pub fn into_split(self) -> (ControllerReader, ControllerWriter) {
        (self.0, self.1)
    }
}
impl ControllerReader {
    pub async fn recv(&mut self) -> io::Result<ParentCommand> {
        let bytes = frame(&mut self.0, wire::MAX_PARENT_FRAME).await?;
        wire::read_parent_command(&mut Cursor::new(bytes.as_slice()))
    }
}
impl ControllerWriter {
    pub async fn send(&mut self, message: &ParentEvent) -> io::Result<()> {
        let mut bytes = Zeroizing::new(Vec::new());
        wire::write_parent_event(&mut *bytes, message)?;
        send(&mut self.0, &bytes).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
}
impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

struct SocketGuard {
    path: PathBuf,
    identity: Identity,
    _lock: File,
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_socket() && Identity::of(&metadata) == self.identity
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub struct Listener {
    socket: UnixListener,
    _guard: SocketGuard,
}

pub(crate) struct BoundListener {
    socket: std::os::unix::net::UnixListener,
    _guard: SocketGuard,
}

impl BoundListener {
    pub fn acquire(channel: Channel) -> io::Result<Self> {
        if channel.as_str() != rdx_control::CHANNEL {
            return Err(invalid());
        }
        Self::acquire_in(&rdx_control::runtime_dir()?)
    }

    pub(crate) fn acquire_in(directory: &Path) -> io::Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let directory_metadata = fs::symlink_metadata(directory)?;
        if !directory_metadata.is_dir()
            || directory_metadata.uid() != uid
            || directory_metadata.mode() & 0o777 != 0o700
        {
            return Err(invalid());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory.join("client-owner.lock"))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.nlink() != 1
            || metadata.mode() & 0o777 != 0o600
        {
            return Err(invalid());
        }
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let path = directory.join("client-owner.sock");
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == uid => {
                fs::remove_file(&path)?
            }
            Ok(_) => return Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let socket = std::os::unix::net::UnixListener::bind(&path)?;
        let guard = SocketGuard {
            identity: Identity::of(&fs::symlink_metadata(&path)?),
            path,
            _lock: lock,
        };
        fs::set_permissions(&guard.path, fs::Permissions::from_mode(0o600))?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            _guard: guard,
        })
    }

    pub(crate) fn into_async(self) -> io::Result<Listener> {
        Ok(Listener {
            socket: UnixListener::from_std(self.socket)?,
            _guard: self._guard,
        })
    }
}

impl Listener {
    pub fn acquire(channel: Channel) -> io::Result<Self> {
        BoundListener::acquire(channel)?.into_async()
    }

    #[cfg(test)]
    pub(super) fn acquire_in(directory: &Path) -> io::Result<Self> {
        BoundListener::acquire_in(directory)?.into_async()
    }

    pub async fn accept(&self) -> io::Result<Terminal> {
        let (socket, _) = self.socket.accept().await?;
        rdx_control::same_user(&socket)?;
        Ok(Terminal(socket))
    }
}

pub struct Terminal(UnixStream);
pub struct TerminalReader(OwnedReadHalf);
pub struct TerminalWriter(OwnedWriteHalf);
impl Terminal {
    pub fn into_split(self) -> (TerminalReader, TerminalWriter) {
        let (read, write) = self.0.into_split();
        (TerminalReader(read), TerminalWriter(write))
    }
}
impl TerminalReader {
    pub async fn recv(&mut self) -> io::Result<Option<TerminalCommand>> {
        let bytes = frame(&mut self.0, wire::MAX_TERMINAL_FRAME).await?;
        wire::read_terminal_command(&mut Cursor::new(bytes.as_slice())).map(Some)
    }
}
impl TerminalWriter {
    pub async fn send(&mut self, message: &TerminalEvent) -> io::Result<()> {
        let mut bytes = Zeroizing::new(Vec::new());
        wire::write_terminal_event(&mut *bytes, message)?;
        send(&mut self.0, &bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    fn directory() -> PathBuf {
        let path = PathBuf::from("/tmp").join(format!(
            "rdx-owner-io-{}",
            &rdx_control::nonce().unwrap()[..16]
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        path
    }

    #[cfg(target_os = "linux")]
    struct LinuxDirectory(PathBuf);

    #[cfg(target_os = "linux")]
    impl Drop for LinuxDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("client-owner.sock"));
            let _ = fs::remove_file(self.0.join("client-owner.lock"));
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    struct LinuxChild(Option<std::process::Child>);

    #[cfg(target_os = "linux")]
    impl Drop for LinuxChild {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn public_owner_acquisition_holds_lock_without_async_runtime() {
        let path = directory();
        let owner = crate::acquire_in(&path).unwrap();
        assert!(crate::acquire_in(&path).is_err());
        assert!(fs::symlink_metadata(path.join("client-owner.sock"))
            .unwrap()
            .file_type()
            .is_socket());
        drop(owner);
        let reacquired = crate::acquire_in(&path).unwrap();
        drop(reacquired);
        assert!(!path.join("client-owner.sock").exists());
        fs::remove_file(path.join("client-owner.lock")).unwrap();
        fs::remove_dir(path).unwrap();
    }

    #[tokio::test]
    async fn duplicate_owner_cannot_replace_socket_and_cleanup_retains_lock_inode() {
        let path = directory();
        let owner = Listener::acquire_in(&path).unwrap();
        let socket_id =
            Identity::of(&fs::symlink_metadata(path.join("client-owner.sock")).unwrap());
        let lock_id = Identity::of(&fs::symlink_metadata(path.join("client-owner.lock")).unwrap());
        assert!(Listener::acquire_in(&path).is_err());
        assert!(
            socket_id
                == Identity::of(&fs::symlink_metadata(path.join("client-owner.sock")).unwrap())
        );
        let client = UnixStream::connect(path.join("client-owner.sock"))
            .await
            .unwrap();
        let server = owner.accept().await.unwrap();
        drop((client, server, owner));
        assert!(!path.join("client-owner.sock").exists());
        assert!(
            lock_id == Identity::of(&fs::symlink_metadata(path.join("client-owner.lock")).unwrap())
        );
        drop(Listener::acquire_in(&path).unwrap());
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn cleanup_does_not_remove_replacement_socket() {
        let path = directory();
        let owner = Listener::acquire_in(&path).unwrap();
        fs::rename(path.join("client-owner.sock"), path.join("retained.sock")).unwrap();
        let replacement = UnixListener::bind(path.join("client-owner.sock")).unwrap();
        drop(owner);
        assert!(path.join("client-owner.sock").exists());
        drop(replacement);
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn partial_frame_has_one_deadline_and_idle_read_does_not_expire() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        let reading = tokio::spawn(async move { frame(&mut rx, 64).await });
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(!reading.is_finished());
        tx.write_all(&[0]).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tx.write_all(&[0]).await.unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            reading.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[tokio::test]
    async fn oversized_header_is_rejected_without_reading_body() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&65u32.to_be_bytes()).await.unwrap();
        assert_eq!(
            frame(&mut rx, 64).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "helper for the root Linux container test"]
    fn distinct_uid_owner_child_helper() {
        assert_eq!(unsafe { libc::geteuid() }, 65_534);
        let path =
            std::env::var_os("RDX_TEST_OWNER_DISTINCT_UID_SOCKET").expect("child socket path");
        std::os::unix::net::UnixStream::connect(path).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires a root Linux container"]
    async fn distinct_uid_is_rejected_before_terminal_linux_container() {
        use std::{
            os::unix::process::CommandExt,
            process::{Command, Stdio},
            thread,
            time::Instant,
        };

        assert_eq!(unsafe { libc::geteuid() }, 0, "test requires root");
        let directory = LinuxDirectory(directory());
        let path = &directory.0;
        let owner = Listener::acquire_in(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            path.join("client-owner.sock"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "owner::io::tests::distinct_uid_owner_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .env(
                "RDX_TEST_OWNER_DISTINCT_UID_SOCKET",
                path.join("client-owner.sock"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.gid(65_534).uid(65_534);
        let mut child = LinuxChild(Some(command.spawn().unwrap()));
        let accepted = tokio::time::timeout(Duration::from_secs(5), owner.accept()).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.0.as_mut().unwrap().try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => break Err(io::Error::from(io::ErrorKind::TimedOut)),
                Err(error) => break Err(error),
            }
        };
        if status.is_ok() {
            child.0.take();
        }
        drop(owner);

        assert!(
            matches!(accepted, Ok(Err(_))),
            "owner admitted a distinct UID"
        );
        assert!(status.unwrap().success(), "child connection failed");
        assert!(!path.join("client-owner.sock").exists());
        fs::remove_file(path.join("client-owner.lock")).unwrap();
        fs::remove_dir(path).unwrap();
    }
}
