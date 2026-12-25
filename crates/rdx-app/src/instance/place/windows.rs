//! Windows: the instance is the first instance of its named pipe, which only this account in
//! this session may open (`rdx_control::PipeListener`), and the owner is the channel's own
//! owner pipe. The interface's slot is a pipe of its own by the same rules.

use super::Slot;
use crate::instance::Bootstrap;
use rdx_control::client_owner::OwnerInstance;
use rdx_control::{PipeListener, PipeStream};
use std::io;
use std::time::{Duration, Instant};

/// What `CreateNamedPipeW` answers where another process made the pipe's first instance.
const ERROR_ACCESS_DENIED: i32 = 5;
/// What it answers where every instance of an existing pipe is taken.
const ERROR_PIPE_BUSY: i32 = 231;

pub(in crate::instance) type Stream = PipeStream;

/// Whether making a pipe's first instance failed because another process made it: the
/// instance's pipe and the owner's both say so this way.
pub(in crate::instance) fn is_held_elsewhere(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY)
    )
}

/// Bounds every read and write on `stream` by `within` from now.
pub(in crate::instance) fn set_deadline(stream: &mut Stream, within: Duration) -> io::Result<()> {
    let deadline = Instant::now() + within;
    stream.set_read_deadline(Some(deadline));
    stream.set_write_deadline(Some(deadline));
    Ok(())
}

/// The channel's instance pipe of this account and session for the slot,
/// `rdx-<channel>-<account SID>-s<session>-app-instance` for the viewer and
/// `…-interface-instance` for the interface.
#[derive(Clone)]
pub(in crate::instance) struct Place {
    slot: Slot,
}

impl Place {
    pub fn installed(slot: Slot) -> io::Result<Self> {
        Ok(Self { slot })
    }

    /// Makes the pipe's first instance, which is the lock. None where another process made
    /// it.
    pub fn hold(&self) -> io::Result<Option<Holding>> {
        let bound = match self.slot {
            Slot::Viewer => PipeListener::bind_app_instance(),
            Slot::Interface => PipeListener::bind_interface_instance(),
        };
        match bound {
            Ok(listener) => Ok(Some(Holding { listener })),
            Err(error) if is_held_elsewhere(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Opens the instance's pipe. None where nobody serves it, or every instance of it is
    /// taken just now: the launch tries again. The app that serves it is let take the
    /// foreground, which this launch may hold as the process just started, so that the window
    /// the launch raises or opens there comes to the front.
    pub fn connect(&self) -> io::Result<Option<Stream>> {
        let connected = match self.slot {
            Slot::Viewer => rdx_control::connect_app_instance(Instant::now()),
            Slot::Interface => rdx_control::connect_interface_instance(Instant::now()),
        };
        let opened = match connected {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(None),
            opened => opened?,
        };
        if let Some(stream) = &opened {
            allow_foreground(stream);
        }
        Ok(opened)
    }

    /// Takes the channel's owner pipe.
    pub fn acquire_owner(&self) -> io::Result<rdx_client_owner::Owner> {
        crate::owner::acquire()
    }

    /// Answers the CLI's bootstrap with `owner`, within `within`. The CLI takes the answer
    /// only from the process it started, which this is.
    pub fn answer(
        &self,
        bootstrap: &Bootstrap,
        owner: OwnerInstance,
        within: Duration,
    ) -> io::Result<()> {
        let deadline = Instant::now() + within;
        let mut stream = rdx_control::connect_viewer_bootstrap(&bootstrap.socket, deadline)?;
        set_deadline(&mut stream, within)?;
        super::answer_on(&mut stream, bootstrap, owner)
    }

    /// Closes the CLI's bootstrap unanswered, so that it fails at once.
    pub fn fail(&self, bootstrap: &Bootstrap) {
        let deadline = Instant::now() + Duration::from_secs(1);
        let opened = rdx_control::connect_viewer_bootstrap(&bootstrap.socket, deadline);
        // A CLI whose pipe is gone has given up already.
        if let Ok(mut stream) = opened {
            super::fail_on(&mut stream);
        }
    }
}

/// The pipe's first instance, held, and the launches that arrive on it.
pub(in crate::instance) struct Holding {
    listener: PipeListener,
}

impl Holding {
    /// The next launch handed over within `within`, from this account in this session.
    /// None where none came.
    pub fn next(&self, within: Duration) -> io::Result<Option<Stream>> {
        match self.listener.accept(Instant::now() + within) {
            Ok(stream) => Ok(Some(stream)),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Lets the process that serves `stream` take the foreground once. Where this process has no
/// right to give, or the server's process cannot be learned, the system keeps the window
/// where it is, which is all that is lost.
fn allow_foreground(stream: &Stream) {
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    if let Ok(server) = stream.peer_process_id() {
        // SAFETY: a plain call with a process id; it changes nothing but who may take the
        // foreground next.
        unsafe { AllowSetForegroundWindow(server) };
    }
}
