use super::{wire, OwnerInstance};
use crate::{connect_viewer_owner, invalid, PipeStream};
use std::{
    io::{self, Read},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a poll may wait for what the pipe holds.
const POLL_TIMEOUT: Duration = Duration::from_millis(2);
/// How long one read of a wait rests on the pipe before `check` is asked again. A frame that
/// arrives meanwhile ends the rest at once.
const WAIT_TURN: Duration = Duration::from_millis(10);

/// An authenticated, same-session connection to the one local viewer owner.
/// The expected owner comes from the exact-child launch handshake.
pub struct WindowsTerminalClient {
    owner: OwnerInstance,
    frames: Frames,
}

impl WindowsTerminalClient {
    pub fn connect(
        expected: OwnerInstance,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::open(Some(expected), deadline, check)
    }

    /// The owner that serves the pipe now, whichever instance it is: for the headed agent,
    /// which inherits nothing from an earlier connection and so has no owner to expect. The
    /// pipe passes the same checks, and the hello names the owner this client keeps.
    #[cfg(feature = "agent-mcp")]
    pub fn connect_running(
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::open(None, deadline, check)
    }

    fn open(
        expected: Option<OwnerInstance>,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let stream = loop {
            check()?;
            if Instant::now() >= deadline {
                return Err(timeout("Viewer owner connection timed out."));
            }
            match connect_viewer_owner((Instant::now() + Duration::from_millis(50)).min(deadline)) {
                Ok(stream) => break stream,
                Err(error) if error.kind() == io::ErrorKind::TimedOut => (),
                Err(error) => return Err(error),
            }
        };
        let mut frames = Frames::new(stream);
        let hello = wait_event(
            &mut frames,
            deadline.min(Instant::now() + FRAME_TIMEOUT),
            check,
        )?;
        match hello {
            wire::TerminalEvent::Hello { owner } if expected.is_none_or(|e| e == owner) => {
                Ok(Self { owner, frames })
            }
            _ => Err(invalid(
                "Viewer restarted. This connection cannot inherit the previous session.",
            )),
        }
    }

    pub fn reconnect(
        &self,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::connect(self.owner, deadline, check)
    }

    pub fn owner(&self) -> OwnerInstance {
        self.owner
    }

    pub fn send(
        &mut self,
        message: &wire::TerminalCommand,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        check()?;
        let mut bytes = Zeroizing::new(Vec::new());
        wire::write_terminal_command(&mut *bytes, message)?;
        self.frames
            .stream
            .set_write_deadline(Some(Instant::now() + FRAME_TIMEOUT));
        let result = std::io::Write::write_all(&mut self.frames.stream, &bytes);
        self.frames.stream.set_write_deadline(None);
        result?;
        check()
    }

    pub fn poll(&mut self) -> io::Result<Option<wire::TerminalEvent>> {
        poll_event(&mut self.frames)
    }

    pub fn wait(
        &mut self,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<wire::TerminalEvent> {
        wait_event(&mut self.frames, deadline, check)
    }
}

fn poll_event(frames: &mut Frames) -> io::Result<Option<wire::TerminalEvent>> {
    event_of(frames.read(Instant::now() + POLL_TIMEOUT)?)
}

fn event_of(frame: Option<Zeroizing<Vec<u8>>>) -> io::Result<Option<wire::TerminalEvent>> {
    frame
        .map(|bytes| wire::read_terminal_event(&mut bytes.as_slice()))
        .transpose()
}

/// The next event by `deadline`, read as it arrives: each read waits on the pipe at most
/// [`WAIT_TURN`], so `check` is asked again at least that often.
fn wait_event(
    frames: &mut Frames,
    deadline: Instant,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<wire::TerminalEvent> {
    loop {
        check()?;
        let now = Instant::now();
        if now >= deadline {
            return Err(timeout("Viewer owner response timed out."));
        }
        if let Some(event) = event_of(frames.read(deadline.min(now + WAIT_TURN))?)? {
            return Ok(event);
        }
    }
}

struct Frames {
    stream: PipeStream,
    /// The frame being read, sized to what is known of it: its length first, then all of it.
    bytes: Zeroizing<Vec<u8>>,
    filled: usize,
    started: Option<Instant>,
}

impl Frames {
    fn new(stream: PipeStream) -> Self {
        Self {
            stream,
            bytes: Zeroizing::new(vec![0; 4]),
            filled: 0,
            started: None,
        }
    }

    /// The next whole frame, read until `until` and never past the frame's own time; None
    /// where it is not whole by then.
    fn read(&mut self, until: Instant) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        loop {
            let frame_ends = self.started.map(|start| start + FRAME_TIMEOUT);
            if frame_ends.is_some_and(|ends| Instant::now() >= ends) {
                return Err(timeout("Viewer owner frame timed out."));
            }
            let limit = frame_ends.map_or(until, |ends| ends.min(until));
            self.stream.set_read_deadline(Some(limit));
            let result = self.stream.read(&mut self.bytes[self.filled..]);
            self.stream.set_read_deadline(None);
            match result {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Viewer owner connection closed.",
                    ));
                }
                Ok(count) => {
                    self.started.get_or_insert_with(Instant::now);
                    self.filled += count;
                }
                // The frame's own time is looked at again above.
                Err(error) if error.kind() == io::ErrorKind::TimedOut && limit < until => continue,
                Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(None),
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
            if !(2..=wire::MAX_TERMINAL_FRAME).contains(&length) {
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
}

fn timeout(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}
