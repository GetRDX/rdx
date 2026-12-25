use rdx_control::{
    client_owner::{wire, OwnerInstance},
    invalid, viewer, Bootstrap,
};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

use super::viewer_launch::LaunchedViewer;

const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one wait for the launched viewer's connection lasts before its process is looked at.
const ACCEPT_TURN: Duration = Duration::from_millis(50);

pub struct Connection {
    pub owner: OwnerInstance,
    path: PathBuf,
    frames: Frames,
}

/// Where a running viewer owner can be reached again. It holds no connection, so another thread
/// can open its own short-lived one, which is how a status listing avoids the discovery
/// connection that an active watch keeps busy.
#[derive(Clone)]
pub struct OwnerEndpoint {
    owner: OwnerInstance,
    path: PathBuf,
}

impl OwnerEndpoint {
    pub fn connect(&self, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Connection> {
        Connection::connect(&self.path, self.owner, check)
    }
}

impl Connection {
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(stream: UnixStream, owner: OwnerInstance, path: PathBuf) -> Self {
        Self {
            owner,
            path,
            frames: Frames::new(stream, wire::MAX_TERMINAL_FRAME).unwrap(),
        }
    }

    #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
    pub fn connect_for_test(
        path: &Path,
        expected: OwnerInstance,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::connect(path, expected, check)
    }

    pub fn launch(
        bundle: &super::component::InstalledComponent,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let bootstrap = Bootstrap::new()?;
        let mut launched = super::viewer_launch::start(bundle, &bootstrap)?;
        let deadline = Instant::now() + ATTACH_TIMEOUT;
        let stream = answered(&bootstrap, &mut launched, deadline, check)?;
        let mut frames = Frames::new(stream, 16 * 1024)?;
        let bytes = frames.wait(deadline, check)?;
        let viewer::Message::ViewerHello { nonce, owner } = viewer::read(&mut bytes.as_slice())?
        else {
            return Err(invalid("Viewer launch identity mismatch."));
        };
        if nonce != bootstrap.nonce {
            return Err(invalid("Viewer launch identity mismatch."));
        }
        let connection = Self::connect(
            &rdx_control::runtime_dir()?.join("client-owner.sock"),
            owner,
            check,
        )?;
        let mut response = Vec::new();
        viewer::write(&mut response, viewer::Message::ViewerAttached { nonce })?;
        frames.send(&response, check)?;
        Ok(connection)
    }

    fn connect(
        path: &Path,
        expected: OwnerInstance,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::open(path, Some(expected), check)
    }

    /// The owner that serves `path` now, whichever instance it is: for the headed agent,
    /// which inherits nothing from an earlier connection and so has no owner to expect. The
    /// socket passes the same checks, and the hello names the owner this connection keeps.
    /// `NotFound` or `ConnectionRefused` where no owner serves it.
    #[cfg(feature = "agent-mcp")]
    pub fn running(path: &Path, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        Self::open(path, None, check)
    }

    fn open(
        path: &Path,
        expected: Option<OwnerInstance>,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let uid = unsafe { libc::geteuid() };
        let directory = fs::symlink_metadata(
            path.parent()
                .ok_or_else(|| invalid("Missing owner directory."))?,
        )?;
        let metadata = fs::symlink_metadata(path)?;
        if !directory.is_dir()
            || directory.uid() != uid
            || directory.mode() & 0o777 != 0o700
            || !metadata.file_type().is_socket()
            || metadata.uid() != uid
            || metadata.mode() & 0o777 != 0o600
        {
            return Err(invalid("Unsafe viewer owner endpoint."));
        }
        let stream = UnixStream::connect(path)?;
        rdx_control::same_user(&stream)?;
        let mut frames = Frames::new(stream, wire::MAX_TERMINAL_FRAME)?;
        let hello = frames.wait(Instant::now() + FRAME_TIMEOUT, check)?;
        match wire::read_terminal_event(&mut hello.as_slice())? {
            wire::TerminalEvent::Hello { owner } if expected.is_none_or(|e| e == owner) => {
                Ok(Self {
                    owner,
                    path: path.to_owned(),
                    frames,
                })
            }
            _ => Err(invalid(
                "Viewer restarted. This connection cannot inherit the previous session.",
            )),
        }
    }

    pub fn endpoint(&self) -> OwnerEndpoint {
        OwnerEndpoint {
            owner: self.owner,
            path: self.path.clone(),
        }
    }

    pub fn reconnect(&self, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        Self::connect(&self.path, self.owner, check)
    }

    pub fn send(
        &mut self,
        message: &wire::TerminalCommand,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut bytes = Zeroizing::new(Vec::new());
        wire::write_terminal_command(&mut *bytes, message)?;
        self.frames.send(&bytes, check)
    }

    pub fn poll(&mut self) -> io::Result<Option<wire::TerminalEvent>> {
        self.frames
            .poll()?
            .map(|bytes| wire::read_terminal_event(&mut bytes.as_slice()))
            .transpose()
    }

    pub fn wait(
        &mut self,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<wire::TerminalEvent> {
        let bytes = self.frames.wait(deadline, check)?;
        wire::read_terminal_event(&mut bytes.as_slice())
    }

    pub fn close(&self) {
        let _ = self.frames.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The launched viewer's connection to `bootstrap`, or why there will be none: the viewer did
/// not answer by `deadline`, or it ended first.
fn answered(
    bootstrap: &Bootstrap,
    launched: &mut LaunchedViewer,
    deadline: Instant,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<UnixStream> {
    loop {
        check()?;
        if Instant::now() >= deadline {
            return Err(timeout("Viewer did not acknowledge launch."));
        }
        match bootstrap.accept((Instant::now() + ACCEPT_TURN).min(deadline)) {
            Ok(stream) => return Ok(stream),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                if let Err(ended) = launched.check_early_exit() {
                    return last_look(bootstrap, ended);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// The connection a launched process made before it ended, else `ended`. The RDX app answers
/// its bootstrap, or fails it by closing the connection, before it ends: what it sent is
/// waiting to be accepted by the time its end is seen.
#[cfg(target_os = "macos")]
fn last_look(bootstrap: &Bootstrap, ended: io::Error) -> io::Result<UnixStream> {
    match bootstrap.accept(Instant::now() + ACCEPT_TURN) {
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(ended),
        accepted => accepted,
    }
}

/// A Linux viewer that ended with a failure failed its launch, whatever it sent.
#[cfg(target_os = "linux")]
fn last_look(_bootstrap: &Bootstrap, ended: io::Error) -> io::Result<UnixStream> {
    Err(ended)
}

/// How long a wait for the owner rests on the socket before it looks at `check` again. A
/// frame that arrives meanwhile ends the rest at once.
const WAIT_TURN: Duration = Duration::from_millis(10);

struct Frames {
    stream: UnixStream,
    /// The frame being read, sized to what is known of it: its length first, then all of it.
    bytes: Zeroizing<Vec<u8>>,
    filled: usize,
    started: Option<Instant>,
    maximum: usize,
}
impl Frames {
    fn new(stream: UnixStream, maximum: usize) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            bytes: Zeroizing::new(vec![0; 4]),
            filled: 0,
            started: None,
            maximum,
        })
    }
    /// The next whole frame, from what the socket holds now. It reads until the socket has
    /// nothing more or a frame is whole, which is at most one frame's bytes.
    fn poll(&mut self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        if self.has_expired() {
            return Err(timeout("Viewer owner frame timed out."));
        }
        loop {
            match self.stream.read(&mut self.bytes[self.filled..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Viewer owner connection closed.",
                    ))
                }
                Ok(count) => {
                    self.started.get_or_insert_with(Instant::now);
                    self.filled += count;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
            if self.filled < self.bytes.len() {
                continue;
            }
            if let Some(frame) = self.advance()? {
                return Ok(Some(frame));
            }
        }
    }
    /// What the bytes read so far make: the frame once it is whole, else room for its body
    /// once its length is known.
    fn advance(&mut self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        if self.bytes.len() == 4 {
            let length = u32::from_be_bytes(self.bytes[..4].try_into().unwrap()) as usize;
            if !(2..=self.maximum).contains(&length) {
                return Err(invalid("Invalid viewer owner frame size."));
            }
            let mut whole = Zeroizing::new(vec![0; length + 4]);
            whole[..4].copy_from_slice(&self.bytes);
            self.bytes = whole;
            return Ok(None);
        }
        self.filled = 0;
        self.started = None;
        Ok(Some(std::mem::replace(
            &mut self.bytes,
            Zeroizing::new(vec![0; 4]),
        )))
    }
    fn has_expired(&self) -> bool {
        self.started
            .is_some_and(|start| start.elapsed() >= FRAME_TIMEOUT)
    }
    /// The next whole frame by `deadline`, resting on the socket until it has more to read,
    /// never past the deadline or the end of the frame's own time.
    fn wait(
        &mut self,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Zeroizing<Vec<u8>>> {
        loop {
            check()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(timeout("Viewer owner response timed out."));
            }
            if let Some(bytes) = self.poll()? {
                return Ok(bytes);
            }
            let mut until = deadline.min(now + WAIT_TURN);
            if let Some(started) = self.started {
                until = until.min(started + FRAME_TIMEOUT);
            }
            ready(&self.stream, libc::POLLIN, until)?;
        }
    }
    fn send(&mut self, bytes: &[u8], check: &mut impl FnMut() -> io::Result<()>) -> io::Result<()> {
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut offset = 0;
        while offset < bytes.len() {
            check()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(timeout("Viewer owner write timed out."));
            }
            match self.stream.write(&bytes[offset..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "Viewer owner connection closed.",
                    ))
                }
                Ok(count) => offset += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    ready(&self.stream, libc::POLLOUT, deadline.min(now + WAIT_TURN))?
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// Rests until `stream` can take `events` (or has ended or failed, which its next read or
/// write tells), and never past `until`.
fn ready(stream: &UnixStream, events: libc::c_short, until: Instant) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let rest = until.saturating_duration_since(Instant::now());
    // In whole milliseconds, rounded up, so a rest is never cut short into a busy loop.
    let milliseconds = rest.as_micros().div_ceil(1000).min(i32::MAX as u128) as libc::c_int;
    let mut watched = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    if unsafe { libc::poll(&mut watched, 1, milliseconds) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}
fn timeout(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

/// A viewer owner's socket in a directory of its own, as `Connection::connect` requires one,
/// for tests of what reaches the same owner on a connection after the first.
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub struct OwnerSocket {
    directory: PathBuf,
    pub path: PathBuf,
    listener: std::os::unix::net::UnixListener,
}

#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
impl OwnerSocket {
    pub fn bind() -> Self {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let name = format!("/tmp/rdx-owner-{}", &rdx_control::nonce().unwrap()[..16]);
        let directory = PathBuf::from(name);
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700).create(&directory).unwrap();
        let path = directory.join("owner.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            directory,
            path,
            listener,
        }
    }

    /// The next connection, greeted as `owner`, and the JSON of the first frame it sent.
    pub fn hear(&self, owner: OwnerInstance) -> (UnixStream, String) {
        let mut stream = self.greet(owner);
        let json = sent_json(&mut stream);
        (stream, json)
    }

    /// The next connection, greeted as `owner`.
    pub fn greet(&self, owner: OwnerInstance) -> UnixStream {
        let until = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                Err(error) => panic!("nothing connected: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        let patience = Some(Duration::from_secs(5));
        stream.set_read_timeout(patience).unwrap();
        let greeting = wire::TerminalEvent::Hello { owner };
        wire::write_terminal_event(&mut stream, &greeting).unwrap();
        stream
    }

    /// Whether anything connected that was not yet greeted.
    #[cfg(feature = "agent-mcp")]
    pub fn was_reached(&self) -> bool {
        self.listener.accept().is_ok()
    }
}

/// The JSON of the next frame a terminal sent on `stream`, as the text it wrote. The codec
/// would only say what it decodes to, and an installed viewer of another age reads the bytes.
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub fn sent_json(stream: &mut UnixStream) -> String {
    let mut length = [0; 4];
    stream.read_exact(&mut length).unwrap();
    let mut frame = vec![0; u32::from_be_bytes(length) as usize];
    stream.read_exact(&mut frame).unwrap();
    String::from_utf8(frame.split_off(2)).unwrap()
}

#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
impl Drop for OwnerSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.directory);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The RDX app crashed as it started, and the CLI waited out its fifteen seconds to say
    /// that the viewer did not acknowledge the launch.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_app_that_ended_before_it_answered_fails_its_launch_at_once() {
        let bootstrap = Bootstrap::new().unwrap();
        // Stands in for `open -W`, which says 0 for any end of the app it waits on.
        let mut ended = std::process::Command::new("/usr/bin/true");
        let mut launched = crate::viewer_launch::watched(&mut ended).unwrap();
        let started = Instant::now();
        let deadline = started + ATTACH_TIMEOUT;
        let error = answered(&bootstrap, &mut launched, deadline, &mut || Ok(())).unwrap_err();
        assert_eq!(error.to_string(), rdx_words::APP_ENDED_BEFORE_ANSWERING);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn fragmented_frames_keep_absolute_deadline_and_complete_before_eof() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut frames = Frames::new(reader, wire::MAX_TERMINAL_FRAME).unwrap();
        let owner = OwnerInstance::from_bytes([7; 32]);
        let mut message = Vec::new();
        wire::write_terminal_event(&mut message, &wire::TerminalEvent::Hello { owner }).unwrap();
        writer.write_all(&message[..1]).unwrap();
        assert!(frames.poll().unwrap().is_none());
        let started = frames.started.unwrap();
        writer.write_all(&message[1..5]).unwrap();
        assert!(frames.poll().unwrap().is_none());
        assert_eq!(frames.started, Some(started));
        writer.write_all(&message[5..]).unwrap();
        // The end is the socket's, not this descriptor's: a process another test starts
        // meanwhile may hold a copy of it, and closing this one would then end nothing.
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        let complete = frames.poll().unwrap().unwrap();
        assert!(
            matches!(wire::read_terminal_event(&mut complete.as_slice()).unwrap(), wire::TerminalEvent::Hello { owner: value } if value == owner)
        );
        assert!(frames.poll().is_err());
    }

    /// A wait rests on the socket, and an owner that says nothing, or stops in the middle of
    /// a frame, holds it no longer than its deadline or the frame's own time.
    #[test]
    fn a_wait_ends_by_its_deadline_or_the_frames_own_time() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut frames = Frames::new(reader, wire::MAX_TERMINAL_FRAME).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(100);
        let silent = frames.wait(deadline, &mut || Ok(())).unwrap_err();
        assert_eq!(silent.to_string(), "Viewer owner response timed out.");
        let waited = started.elapsed();
        assert!(
            Instant::now() >= deadline && waited < FRAME_TIMEOUT,
            "{waited:?}"
        );
        writer.write_all(&4096_u32.to_be_bytes()).unwrap();
        writer.write_all(&[1; 8]).unwrap();
        let started = Instant::now();
        let deadline = started + 10 * FRAME_TIMEOUT;
        let stalled = frames.wait(deadline, &mut || Ok(())).unwrap_err();
        assert_eq!(stalled.to_string(), "Viewer owner frame timed out.");
        let waited = started.elapsed();
        assert!(
            (FRAME_TIMEOUT..2 * FRAME_TIMEOUT).contains(&waited),
            "{waited:?}"
        );
    }

    #[test]
    fn stalled_or_oversized_frames_fail_without_resetting_deadline() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut frames = Frames::new(reader, wire::MAX_TERMINAL_FRAME).unwrap();
        writer.write_all(&[0]).unwrap();
        assert!(frames.poll().unwrap().is_none());
        frames.started = Some(Instant::now() - FRAME_TIMEOUT);
        assert_eq!(frames.poll().err().unwrap().kind(), io::ErrorKind::TimedOut);
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut frames = Frames::new(reader, wire::MAX_TERMINAL_FRAME).unwrap();
        writer
            .write_all(&((wire::MAX_TERMINAL_FRAME + 1) as u32).to_be_bytes())
            .unwrap();
        assert!(frames.poll().is_err());
        assert_eq!(frames.bytes.len(), 4);
    }
}
