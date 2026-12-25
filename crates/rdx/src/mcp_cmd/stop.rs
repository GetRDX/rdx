//! How `rdx mcp` is told to end. SIGINT and SIGTERM, and on Windows Ctrl+C and the console's
//! close, logoff and shutdown, end the server's input as the end of standard input does, so
//! the server closes the session before the process exits. A second Ctrl+C or SIGINT ends
//! the process at once, as it would without this.

use std::io::{self, BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

enum Chunk {
    Line(Vec<u8>),
    End,
    Failed(io::Error),
}

/// The server's input: lines read on a thread of their own, so that a stop can end it while
/// the read still waits.
pub(super) struct Input {
    chunks: Receiver<Chunk>,
    line: Vec<u8>,
    read: usize,
    is_ended: bool,
    stopped: Arc<AtomicBool>,
}

/// Ends an [`Input`] from any thread: what it still holds or is sent is never read.
#[derive(Clone)]
pub(super) struct Stop {
    stopped: Arc<AtomicBool>,
    wake: Sender<Chunk>,
}

impl Stop {
    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _ = self.wake.send(Chunk::End);
    }
}

/// `source` read line by line, and the stop that ends it.
pub(super) fn input(source: impl Read + Send + 'static) -> Result<(Input, Stop), String> {
    let (wake, chunks) = mpsc::channel();
    let lines = wake.clone();
    std::thread::Builder::new()
        .name("rdx-mcp-input".into())
        .spawn(move || forward(BufReader::new(source), &lines))
        .map_err(|error| format!("The server's input could not be read: {error}."))?;
    let stopped = Arc::new(AtomicBool::new(false));
    let input = Input {
        chunks,
        line: Vec::new(),
        read: 0,
        is_ended: false,
        stopped: Arc::clone(&stopped),
    };
    Ok((input, Stop { stopped, wake }))
}

fn forward(mut source: impl BufRead, lines: &Sender<Chunk>) {
    loop {
        let mut line = Vec::new();
        let chunk = match source.read_until(b'\n', &mut line) {
            Ok(0) => Chunk::End,
            Ok(_) => Chunk::Line(line),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => Chunk::Failed(error),
        };
        let is_last = !matches!(chunk, Chunk::Line(_));
        if lines.send(chunk).is_err() || is_last {
            return;
        }
    }
}

impl Read for Input {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(out.len());
        out[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for Input {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.read == self.line.len() && !self.is_ended {
            if self.stopped.load(Ordering::SeqCst) {
                self.is_ended = true;
                break;
            }
            match self.chunks.recv() {
                Ok(Chunk::Line(line)) => {
                    self.line = line;
                    self.read = 0;
                }
                Ok(Chunk::End) | Err(_) => self.is_ended = true,
                Ok(Chunk::Failed(error)) => {
                    self.is_ended = true;
                    return Err(error);
                }
            }
        }
        Ok(&self.line[self.read..])
    }

    fn consume(&mut self, count: usize) {
        self.read = (self.read + count).min(self.line.len());
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) use unix::{closed, on_signals};
#[cfg(target_os = "windows")]
pub(super) use windows::{closed, on_signals};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix {
    use std::io;
    use std::sync::atomic::{AtomicI32, Ordering};

    use super::Stop;

    /// The pipe end a signal writes to; the watching thread reads the other.
    static WAKE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_signal(_signal: libc::c_int) {
        let fd = WAKE.load(Ordering::SeqCst);
        if fd >= 0 {
            let byte = [1u8];
            // SAFETY: write(2) is async-signal-safe, and the pipe is open for the process.
            unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
        }
    }

    /// Stops `stop` at the first SIGINT or SIGTERM.
    pub(in super::super) fn on_signals(stop: Stop) -> Result<(), String> {
        let failed =
            |what: &str| format!("rdx mcp could not {what}: {}.", io::Error::last_os_error());
        let mut fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: a two-element array for pipe(2) to fill.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(failed("watch for signals"));
        }
        for fd in fds {
            // SAFETY: a descriptor this call just made; a program the session starts does
            // not inherit it.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let [read_end, write_end] = fds;
        WAKE.store(write_end, Ordering::SeqCst);
        std::thread::Builder::new()
            .name("rdx-mcp-signals".into())
            .spawn(move || wait_for_signal(read_end, &stop))
            .map_err(|error| format!("rdx mcp could not watch for signals: {error}."))?;
        // SAFETY: a zeroed sigaction is valid; its mask is emptied before use.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // The handler is reset as it runs, so a second signal ends the process.
        action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        // SAFETY: the action's own mask.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: a filled action for a signal this process may handle.
            if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
                return Err(failed("handle SIGINT and SIGTERM"));
            }
        }
        Ok(())
    }

    fn wait_for_signal(read_end: libc::c_int, stop: &Stop) {
        let mut byte = 0u8;
        loop {
            // SAFETY: one byte into `byte`, from the pipe's read end.
            let count = unsafe { libc::read(read_end, std::ptr::addr_of_mut!(byte).cast(), 1) };
            if count == 1 {
                stop.stop();
                return;
            }
            if count < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
    }

    /// Nothing waits for the server to close here: a signal's handler has long returned.
    pub(in super::super) fn closed() {}
}

#[cfg(target_os = "windows")]
mod windows {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
    use std::time::Duration;

    use windows_sys::core::BOOL;
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT,
    };

    use super::Stop;

    static STOP: OnceLock<Stop> = OnceLock::new();
    static IS_STOPPING: AtomicBool = AtomicBool::new(false);
    static CLOSED: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
    /// Windows ends the process once a close, logoff or shutdown handler returns, and gives
    /// it 5 s at most: the server has this long to close its session first.
    const CLOSE_WAIT: Duration = Duration::from_millis(4500);

    unsafe extern "system" fn on_event(event: u32) -> BOOL {
        let Some(stop) = STOP.get() else {
            return 0;
        };
        let is_interrupt = matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT);
        if IS_STOPPING.swap(true, Ordering::SeqCst) && is_interrupt {
            // A second Ctrl+C goes to the default handler, which ends the process.
            return 0;
        }
        stop.stop();
        if !is_interrupt {
            let (closed, changed) = &CLOSED;
            let closed = closed.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = changed.wait_timeout_while(closed, CLOSE_WAIT, |closed| !*closed);
        }
        1
    }

    /// Stops `stop` at the first Ctrl+C, Ctrl+Break, console close, logoff or shutdown.
    pub(in super::super) fn on_signals(stop: Stop) -> Result<(), String> {
        STOP.set(stop)
            .map_err(|_| "rdx mcp watches for Ctrl+C only once.".to_owned())?;
        // SAFETY: a handler that lives for the process.
        if unsafe { SetConsoleCtrlHandler(Some(on_event), 1) } == 0 {
            return Err(format!(
                "rdx mcp could not handle Ctrl+C: {}.",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    /// The session is closed: a console close's handler may return, and the process end.
    pub(in super::super) fn closed() {
        let (closed, changed) = &CLOSED;
        *closed.lock().unwrap_or_else(PoisonError::into_inner) = true;
        changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A standard input whose lines arrive when the test sends them.
    struct Typed(Receiver<Vec<u8>>);

    impl Read for Typed {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let Ok(line) = self.0.recv() else {
                return Ok(0);
            };
            out[..line.len()].copy_from_slice(&line);
            Ok(line.len())
        }
    }

    #[test]
    fn a_stop_ends_the_input_while_standard_input_is_still_open() {
        let (typing, typed) = mpsc::channel();
        let (mut input, stop) = input(Typed(typed)).unwrap();
        typing.send(b"first\n".to_vec()).unwrap();
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert_eq!(line, "first\n");

        typing.send(b"second\n".to_vec()).unwrap();
        stop.stop();
        line.clear();
        assert_eq!(input.read_line(&mut line).unwrap(), 0, "{line:?}");
    }
}
