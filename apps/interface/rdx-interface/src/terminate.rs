//! SIGTERM is Quit, as it is for the RDX app on macOS and Linux: `rdx update` sends it to an
//! interface it is about to replace, and the interface ends the orderly way its slot's Quit does
//! (`slot.rs`), so the slot is let go of, instead of the process ending where it stands. A second
//! SIGTERM, while Quit is still draining, ends the process at once with the status a signal's own
//! end would give (128 + SIGTERM).
//!
//! [`install`] runs before the slot is claimed, so a SIGTERM during start-up is Quit too: it waits
//! in the returned channel until the app runs.

use async_channel::Receiver;

/// Starts turning SIGTERM into one message on the returned channel, for the first signal; the
/// caller acts on it on GPUI's main thread. A platform without SIGTERM, or a failure to install
/// one (said once as a warning), gives a channel that never says anything.
pub fn install() -> Receiver<()> {
    let (tell, told) = async_channel::bounded(1);
    #[cfg(unix)]
    if let Err(error) = unix::watch(tell) {
        log::warn!("SIGTERM is not turned into Quit: {error}");
    }
    #[cfg(not(unix))]
    drop(tell);
    told
}

#[cfg(unix)]
mod unix {
    use async_channel::Sender;
    use std::io;
    use std::os::raw::c_int;
    use std::sync::atomic::{AtomicI32, Ordering};

    /// The status of a process a second SIGTERM ended.
    pub(super) const TERMINATED: i32 = 128 + libc::SIGTERM;

    /// The write end of the pipe the handler tells the watcher through, or -1 before `watch`.
    static WAKE: AtomicI32 = AtomicI32::new(-1);

    /// The handler does the one thing a handler may do: write a byte to a pipe, which a thread
    /// reads. It takes no lock and allocates nothing, and leaves `errno` as it found it.
    extern "C" fn on_sigterm(_: c_int) {
        let fd = WAKE.load(Ordering::Relaxed);
        // SAFETY: `errno`'s location, `write` and a one-byte buffer are all async-signal-safe.
        unsafe {
            let errno = errno_location();
            let saved = *errno;
            // A full pipe means a signal is already waiting to be read: nothing is lost.
            libc::write(fd, [1u8].as_ptr().cast(), 1);
            *errno = saved;
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn errno_location() -> *mut c_int {
        unsafe { libc::__errno_location() }
    }

    #[cfg(not(target_os = "linux"))]
    unsafe fn errno_location() -> *mut c_int {
        unsafe { libc::__error() }
    }

    /// Takes SIGTERM: the first is sent on `tell`, a second ends the process at once. Called once.
    pub(super) fn watch(tell: Sender<()>) -> io::Result<()> {
        if WAKE.load(Ordering::Relaxed) >= 0 {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        let (read, write) = pipe()?;
        std::thread::Builder::new()
            .name("sigterm".to_owned())
            .spawn(move || forward(read, &tell))?;
        WAKE.store(write, Ordering::Relaxed);
        // SAFETY: `action` is fully initialised, and the handler is async-signal-safe. A handler,
        // not SIG_IGN, which a program this process starts would inherit. SA_RESTART keeps a
        // blocking call from failing with EINTR.
        let installed = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigterm as extern "C" fn(c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut())
        };
        if installed == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// A pipe whose ends no program this process starts inherits, and whose write end never
    /// blocks the handler.
    fn pipe() -> io::Result<(c_int, c_int)> {
        let mut ends = [0 as c_int; 2];
        // SAFETY: `ends` holds the two descriptors `pipe` fills in.
        if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for (end, flag, getter, setter) in [
            (ends[0], libc::FD_CLOEXEC, libc::F_GETFD, libc::F_SETFD),
            (ends[1], libc::FD_CLOEXEC, libc::F_GETFD, libc::F_SETFD),
            (ends[1], libc::O_NONBLOCK, libc::F_GETFL, libc::F_SETFL),
        ] {
            // SAFETY: `end` is a descriptor opened above.
            let is_set = unsafe {
                let flags = libc::fcntl(end, getter);
                flags >= 0 && libc::fcntl(end, setter, flags | flag) >= 0
            };
            if !is_set {
                let error = io::Error::last_os_error();
                // SAFETY: closing the two descriptors opened above, which nothing else holds.
                unsafe {
                    libc::close(ends[0]);
                    libc::close(ends[1]);
                }
                return Err(error);
            }
        }
        Ok((ends[0], ends[1]))
    }

    /// Reads the handler's bytes for the process's life: the first is told to the app, and a
    /// second ends the process, so a Quit that hangs cannot hold it.
    fn forward(read: c_int, tell: &Sender<()>) {
        let mut seen = 0u32;
        let mut byte = 0u8;
        loop {
            // SAFETY: `read` is the pipe's read end, and `byte` one byte of buffer.
            let count = unsafe { libc::read(read, std::ptr::from_mut(&mut byte).cast(), 1) };
            if count < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if count <= 0 {
                return;
            }
            seen += 1;
            if seen == 1 {
                // Closed only once the app has ended; nothing is left to quit then.
                let _ = tell.try_send(());
            } else {
                // SAFETY: `_exit` runs no handler and no destructor, which is the point.
                unsafe { libc::_exit(TERMINATED) };
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::unix::TERMINATED;
    use super::*;
    use std::process::Command;
    use std::time::Duration;

    const COUNT: &str = "RDX_TERMINATE_TEST_SIGNALS";
    const CHILD: &str = "terminate::tests::the_process_that_is_signalled";

    /// How long the signalled process waits for what it expects before giving up.
    const PATIENCE: Duration = Duration::from_secs(5);

    /// Runs this test binary as a process of its own that signals itself `signals` times, since
    /// the handler is the process's own and the second signal ends the process.
    fn signalled(signals: u32) -> std::process::ExitStatus {
        Command::new(std::env::current_exe().expect("this test binary"))
            .args(["--exact", CHILD, "--nocapture"])
            .env(COUNT, signals.to_string())
            .status()
            .expect("this test binary starts")
    }

    /// The process the tests below start: with no count in the environment it is an ordinary
    /// test that does nothing.
    #[test]
    fn the_process_that_is_signalled() {
        let Ok(signals) = std::env::var(COUNT) else {
            return;
        };
        let quit = install();
        // SAFETY: raising a signal in this process, whose handler `install` has set.
        unsafe { libc::raise(libc::SIGTERM) };
        let deadline = std::time::Instant::now() + PATIENCE;
        while quit.try_recv().is_err() {
            assert!(std::time::Instant::now() < deadline, "no Quit was told");
            std::thread::sleep(Duration::from_millis(5));
        }
        if signals == "2" {
            // SAFETY: as above.
            unsafe { libc::raise(libc::SIGTERM) };
            std::thread::sleep(PATIENCE);
        }
    }

    #[test]
    fn the_first_sigterm_is_told_as_quit_and_the_process_goes_on() {
        assert!(signalled(1).success());
    }

    #[test]
    fn a_second_sigterm_ends_the_process_at_once_as_a_terminated_process() {
        assert_eq!(signalled(2).code(), Some(TERMINATED));
    }
}
