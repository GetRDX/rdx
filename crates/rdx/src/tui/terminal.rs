//! Owns the terminal for the life of the interface and always gives it back: on a normal exit,
//! on a panic, and when SIGTERM or SIGHUP arrives.
use ratatui::crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::cell::Cell;
use std::io;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, PoisonError};

static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Held for the whole of a restore, so a caller that finds the flag already cleared still waits
/// for the restore under way on another thread to finish before it returns.
static RESTORING: Mutex<()> = Mutex::new(());
static HOOK: Once = Once::new();

pub struct TerminalGuard {
    _signals: signals::Handlers,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        HOOK.call_once(install_panic_hook);
        // On Windows crossterm turns on virtual-terminal output the first time it writes an
        // ANSI command, and `disable_raw_mode` restores the original console mode.
        enable_raw_mode()?;
        ACTIVE.store(true, Ordering::SeqCst);
        let entered = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        );
        if let Err(error) = entered {
            restore();
            return Err(error);
        }
        Ok(Self {
            _signals: signals::Handlers::install(),
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// False once something, such as the panic hook, has already given the terminal back.
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Runs `draw` only while the terminal is still ours, and keeps a restore on another thread
/// from starting until it returns, so a frame never lands on the restored normal screen.
pub fn draw_if_active<T>(draw: impl FnOnce() -> T) -> Option<T> {
    let _restoring = RESTORING.lock().unwrap_or_else(PoisonError::into_inner);
    if !is_active() {
        return None;
    }
    let _drawing = DrawingScope::enter();
    Some(draw())
}

thread_local! {
    static IS_DRAWING: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as the one holding `RESTORING` for a draw. A panic while drawing runs the
/// panic hook on this same thread before unwinding, and its restore must not wait for a lock
/// this thread already holds.
struct DrawingScope;

impl DrawingScope {
    fn enter() -> Self {
        IS_DRAWING.with(|flag| flag.set(true));
        Self
    }
}

impl Drop for DrawingScope {
    fn drop(&mut self) {
        IS_DRAWING.with(|flag| flag.set(false));
    }
}

fn is_drawing_here() -> bool {
    IS_DRAWING.try_with(Cell::get).unwrap_or(false)
}

/// True once SIGTERM or SIGHUP has been received.
pub fn termination_requested() -> bool {
    signals::requested()
}

/// Puts the terminal back exactly once, whichever path gets here first; every other caller
/// returns only after it is done. Failures cannot be
/// reported from a drop or a panic hook, and there is nothing further to undo.
fn restore() {
    // On the drawing thread the lock is already held, which gives the same exclusion.
    let _restoring =
        (!is_drawing_here()).then(|| RESTORING.lock().unwrap_or_else(PoisonError::into_inner));
    if ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = disable_raw_mode();
    }
}

/// Restores the terminal before the previous hook prints, so the message lands on the normal
/// screen instead of vanishing with the alternate one.
fn install_panic_hook() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        restore();
        previous(info);
    }));
}

#[cfg(unix)]
mod signals {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    const HANDLED: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGHUP];

    extern "C" fn on_signal(_signal: libc::c_int) {
        REQUESTED.store(true, Ordering::SeqCst);
    }

    pub fn requested() -> bool {
        REQUESTED.load(Ordering::SeqCst)
    }

    /// Replaces the default handlers with a flag the event loop polls, and puts the previous
    /// ones back when dropped.
    pub struct Handlers {
        previous: [libc::sighandler_t; 2],
    }

    impl Handlers {
        pub fn install() -> Self {
            REQUESTED.store(false, Ordering::SeqCst);
            let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // SAFETY: `on_signal` only stores to an atomic, which is async-signal-safe.
            let previous = HANDLED.map(|signal| unsafe { libc::signal(signal, handler) });
            Self { previous }
        }
    }

    impl Drop for Handlers {
        fn drop(&mut self) {
            for (signal, previous) in HANDLED.iter().zip(self.previous) {
                // SAFETY: restores the handler that `install` replaced.
                unsafe { libc::signal(*signal, previous) };
            }
        }
    }
}

#[cfg(not(unix))]
mod signals {
    pub fn requested() -> bool {
        false
    }

    /// Windows delivers Ctrl+C as a key event while the console is in raw mode, and closing the
    /// console ends the input stream, which the event loop treats as a lost terminal.
    pub struct Handlers;

    impl Handlers {
        pub fn install() -> Self {
            Self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The panic hook calls `restore` from inside a draw, on the thread that holds the lock.
    #[test]
    fn a_restore_from_inside_a_draw_does_not_wait_for_its_own_lock() {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            ACTIVE.store(true, Ordering::SeqCst);
            let drawn = draw_if_active(|| {
                restore();
                is_active()
            });
            let _ = done.send((drawn, is_active(), draw_if_active(|| ())));
        });
        let result = finished.recv_timeout(Duration::from_secs(5));
        assert_eq!(result, Ok((Some(false), false, None)));
    }
}
