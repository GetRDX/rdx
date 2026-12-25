use super::code_entry::{CodeEntry, Echo, Step};
use rdx_control::client_owner::wire::PairingCode;
use std::{
    io,
    mem::MaybeUninit,
    os::fd::RawFd,
    sync::atomic::{AtomicBool, Ordering},
};
use zeroize::Zeroizing;

static CANCELLED: AtomicBool = AtomicBool::new(false);
/// Code entry leaves ISIG on, so Control-C and Control-Backslash arrive as SIGINT and
/// SIGQUIT. Each must cancel through `end`, which restores the terminal's echo.
const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP];
/// Bounds how long echo waits for a terminal that is not accepting output.
const ECHO_WRITE_WAITS: usize = 50;
const ECHO_WRITE_WAIT_MS: libc::c_int = 20;

extern "C" fn cancel(_: libc::c_int) {
    CANCELLED.store(true, Ordering::Release);
}

enum State {
    Idle,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Choosing(Vec<u8>),
    ReadingCode {
        original: libc::termios,
        entry: CodeEntry,
    },
    Ended,
}

struct SavedSignals([libc::sigaction; SIGNALS.len()]);

pub struct Terminal {
    pub alive: bool,
    launcher: Option<super::launcher_owner::LauncherOwner>,
    fd: RawFd,
    saved_signals: Option<SavedSignals>,
    original_flags: libc::c_int,
    state: State,
}

impl Terminal {
    pub fn capture(launcher: Option<super::launcher_owner::LauncherOwner>) -> io::Result<Self> {
        CANCELLED.store(false, Ordering::Release);
        let saved_signals = install_signals()?;
        let mut terminal = Self::from_fd(launcher, libc::STDIN_FILENO, Some(saved_signals))?;
        terminal.check()?;
        Ok(terminal)
    }

    fn from_fd(
        launcher: Option<super::launcher_owner::LauncherOwner>,
        fd: RawFd,
        saved_signals: Option<SavedSignals>,
    ) -> io::Result<Self> {
        let original_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if original_flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } < 0
        {
            if let Some(saved) = saved_signals {
                restore_signals(&saved);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            alive: true,
            launcher,
            fd,
            saved_signals,
            original_flags,
            state: State::Idle,
        })
    }

    pub fn check(&mut self) -> io::Result<()> {
        if matches!(self.state, State::Ended)
            || CANCELLED.load(Ordering::Acquire)
            || self.launcher.as_ref().is_some_and(|owner| !owner.alive())
        {
            return self.end();
        }
        let revents = poll(self.fd)?;
        if CANCELLED.load(Ordering::Acquire) {
            return self.end();
        }
        if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return self.end();
        }
        if revents & libc::POLLIN != 0 && matches!(self.state, State::Idle) {
            let mut discarded = Zeroizing::new([0u8; 256]);
            match read(self.fd, &mut discarded[..]) {
                Ok(0) => return self.end(),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn poll(&mut self) -> io::Result<bool> {
        match self.check() {
            Ok(()) => Ok(self.alive),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(error) => Err(error),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn begin_picker(&mut self) -> io::Result<bool> {
        self.end_code();
        self.state = State::Idle;
        self.poll()?;
        if !self.alive {
            return Ok(false);
        }
        for _ in 0..64 {
            if poll(self.fd)? & libc::POLLIN == 0 {
                if unsafe { libc::isatty(self.fd) } == 1
                    && unsafe { libc::tcflush(self.fd, libc::TCIFLUSH) } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                self.state = State::Choosing(Vec::new());
                return Ok(true);
            }
            self.check()?;
        }
        Err(io::Error::other(
            "Could not discard old terminal input before choosing a host.",
        ))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn end_picker(&mut self) {
        if matches!(self.state, State::Choosing(_)) {
            self.state = State::Idle;
        }
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        self.poll()?;
        if !self.alive {
            return Ok(None);
        }
        if poll(self.fd)? & libc::POLLIN != 0 {
            let mut bytes = [0; 256];
            match read(self.fd, &mut bytes) {
                Ok(0) => {
                    self.alive = false;
                    self.state = State::Ended;
                    return Ok(None);
                }
                Ok(count) => {
                    if let State::Choosing(line) = &mut self.state {
                        line.extend_from_slice(&bytes[..count]);
                        if line.len() > 256 {
                            line.clear();
                            line.push(b'\n');
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                Err(error) => return Err(error),
            }
        }
        if let State::Choosing(line) = &mut self.state {
            if let Some(end) = line.iter().position(|byte| *byte == b'\n') {
                let value = String::from_utf8_lossy(&line[..end]).trim().to_owned();
                line.drain(..=end);
                return Ok(Some(value));
            }
        }
        Ok(None)
    }
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(super) fn fixture(
        fd: RawFd,
        launcher: Option<super::launcher_owner::LauncherOwner>,
    ) -> Self {
        Self::from_fd(launcher, fd, None).unwrap()
    }
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(super) fn idle(&self) -> bool {
        matches!(self.state, State::Idle)
    }

    pub fn begin_code(&mut self) -> io::Result<()> {
        self.check()?;
        if !matches!(self.state, State::Idle) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A pairing code prompt is already active.",
            ));
        }
        if unsafe { libc::isatty(self.fd) } != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Pairing needs an interactive terminal. Open a terminal and run RDX again.",
            ));
        }
        let original = termios(self.fd)?;
        if unsafe { libc::tcflush(self.fd, libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut reading = original;
        reading.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON);
        reading.c_cc[libc::VMIN] = 0;
        reading.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &reading) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.state = State::ReadingCode {
            original,
            entry: CodeEntry::default(),
        };
        Ok(())
    }

    /// Reads typed code characters without blocking and echoes them in the host's
    /// `XXXX-XXXX` form. Enter returns the code only once all eight characters are in.
    pub fn poll_code(&mut self) -> io::Result<Option<PairingCode>> {
        self.check()?;
        if !matches!(self.state, State::ReadingCode { .. }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No pairing code prompt is active.",
            ));
        }
        if poll(self.fd)? & libc::POLLIN == 0 {
            return Ok(None);
        }
        let mut bytes = Zeroizing::new([0u8; 256]);
        let count = match read(self.fd, &mut bytes[..]) {
            Ok(0) => return self.end(),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        };
        let State::ReadingCode { entry, .. } = &mut self.state else {
            return Ok(None);
        };
        let mut echo = Echo::default();
        let mut step = Step::Editing;
        for byte in &bytes[..count] {
            step = entry.key(u16::from(*byte), &mut echo);
            if !matches!(step, Step::Editing) {
                break;
            }
        }
        entry.end_batch();
        write_all(self.fd, echo.bytes())?;
        match step {
            Step::Editing => Ok(None),
            Step::Submitted(code) => {
                self.end_code();
                Ok(Some(code))
            }
            Step::Cancelled => self.end(),
        }
    }

    pub fn end_code(&mut self) {
        if !matches!(self.state, State::ReadingCode { .. }) {
            return;
        }
        let State::ReadingCode { original, entry } =
            std::mem::replace(&mut self.state, State::Idle)
        else {
            return;
        };
        // Whatever prints next (expiry, cancellation, a retry) belongs on its own line.
        // This is cosmetic, so a terminal that refuses the line ending must not stop the
        // terminal mode from being restored.
        if entry.has_visible_input() {
            let _ = write_all(self.fd, b"\r\n");
        }
        if unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &original) } != 0 {
            self.state = State::Ended;
        }
    }

    fn end<T>(&mut self) -> io::Result<T> {
        self.end_code();
        self.state = State::Ended;
        self.alive = false;
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "RDX join was canceled.",
        ))
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.end_code();
        unsafe {
            libc::fcntl(self.fd, libc::F_SETFL, self.original_flags);
        }
        if let Some(saved) = &self.saved_signals {
            restore_signals(saved);
        }
    }
}

fn poll(fd: RawFd) -> io::Result<libc::c_short> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut descriptor, 1, 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(error);
    }
    Ok(descriptor.revents)
}

fn read(fd: RawFd, bytes: &mut [u8]) -> io::Result<usize> {
    let count = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
    if count < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(count as usize)
    }
}

/// Writes echo to the terminal, which shares stdin's nonblocking file description.
fn write_all(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    let mut waits = 0;
    while !bytes.is_empty() {
        let count = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if count >= 0 {
            bytes = &bytes[count as usize..];
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock if waits < ECHO_WRITE_WAITS => {
                waits += 1;
                let mut descriptor = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut descriptor, 1, ECHO_WRITE_WAIT_MS) };
            }
            _ => return Err(error),
        }
    }
    Ok(())
}

fn termios(fd: RawFd) -> io::Result<libc::termios> {
    let mut value = MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(fd, value.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { value.assume_init() })
}

fn install_signals() -> io::Result<SavedSignals> {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = cancel as extern "C" fn(libc::c_int) as libc::sighandler_t;
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut saved = [const { MaybeUninit::<libc::sigaction>::uninit() }; SIGNALS.len()];
    for (index, signal) in SIGNALS.into_iter().enumerate() {
        if unsafe { libc::sigaction(signal, &action, saved[index].as_mut_ptr()) } != 0 {
            let error = io::Error::last_os_error();
            for restored in 0..index {
                unsafe {
                    libc::sigaction(
                        SIGNALS[restored],
                        saved[restored].as_ptr(),
                        std::ptr::null_mut(),
                    );
                }
            }
            return Err(error);
        }
    }
    Ok(SavedSignals(
        saved.map(|action| unsafe { action.assume_init() }),
    ))
}

fn restore_signals(saved: &SavedSignals) {
    for (signal, action) in SIGNALS.into_iter().zip(&saved.0) {
        unsafe {
            libc::sigaction(signal, action, std::ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Write,
        net::Shutdown,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        os::unix::net::UnixStream,
        time::Duration,
    };

    fn terminal(
        fd: RawFd,
        launcher: Option<super::super::launcher_owner::LauncherOwner>,
    ) -> Terminal {
        Terminal::from_fd(launcher, fd, None).unwrap()
    }

    fn pty() -> (File, File) {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        (
            File::from(unsafe { OwnedFd::from_raw_fd(master) }),
            File::from(unsafe { OwnedFd::from_raw_fd(slave) }),
        )
    }

    #[test]
    fn idle_input_is_discarded_and_eof_cancels() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut terminal = terminal(reader.as_raw_fd(), None);
        writer.write_all(b"discarded").unwrap();
        terminal.check().unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            terminal.check().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn launcher_eof_cancels() {
        let (reader, _writer) = UnixStream::pair().unwrap();
        let (launcher_reader, mut launcher_writer) = UnixStream::pair().unwrap();
        launcher_writer
            .write_all(b"RDX-LAUNCHER-OWNER/1\n")
            .unwrap();
        let launcher = super::super::launcher_owner::LauncherOwner::from_channel(
            File::from(OwnedFd::from(launcher_reader)),
            Duration::from_millis(50),
        )
        .unwrap();
        let mut terminal = terminal(reader.as_raw_fd(), Some(launcher));
        launcher_writer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            terminal.check().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    fn wait_code(terminal: &mut Terminal) -> io::Result<Option<PairingCode>> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Some(code) = terminal.poll_code()? {
                return Ok(Some(code));
            }
        }
        Ok(None)
    }

    /// Everything the terminal drew so far, without the carriage returns that output
    /// processing may add.
    fn drawn(master: &mut File) -> Vec<u8> {
        let mut drawn = Vec::new();
        while poll(master.as_raw_fd()).unwrap() & libc::POLLIN != 0 {
            let mut bytes = [0; 256];
            let count = read(master.as_raw_fd(), &mut bytes).unwrap();
            drawn.extend_from_slice(&bytes[..count]);
        }
        drawn.retain(|byte| *byte != b'\r');
        drawn
    }

    #[test]
    fn code_input_is_visible_grouped_and_restored() {
        let (mut master, slave) = pty();
        let original = termios(slave.as_raw_fd()).unwrap();
        master.write_all(b"stale\n").unwrap();
        let mut terminal = terminal(slave.as_raw_fd(), None);
        terminal.begin_code().unwrap();
        drawn(&mut master);
        let reading = termios(slave.as_raw_fd()).unwrap();
        assert_eq!(reading.c_lflag & (libc::ECHO | libc::ICANON), 0);
        assert!(terminal.poll_code().unwrap().is_none());
        master.write_all(b"ab\x1b[Dcd-0e\x7fE fgh\n").unwrap();
        let code = wait_code(&mut terminal).unwrap().unwrap();
        assert_eq!(code.as_bytes(), b"ABCDEFGH");
        assert_eq!(drawn(&mut master), b"ABCD-\x07E\x08 \x08EFGH\n");
        assert_eq!(
            termios(slave.as_raw_fd()).unwrap().c_lflag & !libc::PENDIN,
            original.c_lflag & !libc::PENDIN
        );
    }

    #[test]
    fn incomplete_code_keeps_prompt_active_and_drop_restores_termios() {
        let (mut master, slave) = pty();
        let original = termios(slave.as_raw_fd()).unwrap();
        let mut terminal = terminal(slave.as_raw_fd(), None);
        terminal.begin_code().unwrap();
        master.write_all(b"2345678\n").unwrap();
        assert!(wait_code(&mut terminal).unwrap().is_none());
        master.write_all(b"9A\n").unwrap();
        let code = wait_code(&mut terminal).unwrap().unwrap();
        assert_eq!(code.as_bytes(), b"23456789");
        assert_eq!(drawn(&mut master), b"2345-678\x079\x07\n");
        terminal.begin_code().unwrap();
        drop(terminal);
        assert_eq!(
            termios(slave.as_raw_fd()).unwrap().c_lflag & !libc::PENDIN,
            original.c_lflag & !libc::PENDIN
        );
    }

    #[test]
    fn control_d_cancels_and_leaves_a_fresh_line() {
        let (mut master, slave) = pty();
        let original = termios(slave.as_raw_fd()).unwrap();
        let mut terminal = terminal(slave.as_raw_fd(), None);
        terminal.begin_code().unwrap();
        master.write_all(b"AB\x04").unwrap();
        let Err(error) = wait_code(&mut terminal) else {
            panic!("Control-D did not cancel the prompt");
        };
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(!terminal.alive);
        assert_eq!(drawn(&mut master), b"AB\n");
        assert_eq!(
            termios(slave.as_raw_fd()).unwrap().c_lflag & !libc::PENDIN,
            original.c_lflag & !libc::PENDIN
        );
    }

    fn handler(signal: libc::c_int) -> libc::sighandler_t {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) },
            0
        );
        action.sa_sigaction
    }

    /// Control-Backslash sends SIGQUIT, whose default action would end RDX with the
    /// terminal still in code-entry mode: no echo and no line editing. Only the handlers
    /// are checked, because a raised signal would cancel every terminal in this process.
    #[test]
    fn quit_signal_cancels_like_interrupt_and_is_restored() {
        let cancel = cancel as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let before = handler(libc::SIGQUIT);
        let saved = install_signals().unwrap();
        assert_eq!(handler(libc::SIGQUIT), cancel);
        assert_eq!(handler(libc::SIGINT), cancel);
        restore_signals(&saved);
        assert_eq!(handler(libc::SIGQUIT), before);
    }

    #[test]
    fn ending_a_partly_typed_prompt_moves_to_a_fresh_line() {
        let (mut master, slave) = pty();
        let mut terminal = terminal(slave.as_raw_fd(), None);
        terminal.begin_code().unwrap();
        master.write_all(b"ABC").unwrap();
        assert!(wait_code(&mut terminal).unwrap().is_none());
        terminal.end_code();
        assert_eq!(drawn(&mut master), b"ABC\n");
        terminal.begin_code().unwrap();
        terminal.end_code();
        assert!(drawn(&mut master).is_empty());
    }
}
