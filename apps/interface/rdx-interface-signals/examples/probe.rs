//! A diagnostic for checking a machine: prints what `rdx_interface_signals::read` reads on
//! this computer, one line. With `--watch` it then prints a line, with the time since the
//! start, and a fresh reading on each change until it is killed. It changes no setting.
//!
//! `cargo run -p rdx-interface-signals --example probe [-- --watch]`

use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: probe [--watch]";
/// How long one turn of the wait lasts.
const TURN: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    let is_watching = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [flag] if flag == "--watch" => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    println!(
        "{}",
        rdx_interface_signals::describe(&rdx_interface_signals::read())
    );
    if !is_watching {
        return ExitCode::SUCCESS;
    }
    let (changed, changes) = mpsc::channel();
    let _watch = match rdx_interface_signals::watch(move || {
        // The receiver lives until the end of main, so a send fails only while it exits.
        let _ = changed.send(());
    }) {
        Ok(watch) => watch,
        Err(error) => {
            eprintln!("probe: cannot watch: {error}");
            return ExitCode::FAILURE;
        }
    };
    let start = Instant::now();
    loop {
        let mut has_changed = wait_a_turn(&changes);
        while changes.try_recv().is_ok() {
            has_changed = true;
        }
        if has_changed {
            println!("+{:.3}s changed", start.elapsed().as_secs_f64());
            println!(
                "{}",
                rdx_interface_signals::describe(&rdx_interface_signals::read())
            );
        }
    }
}

/// Waits one turn; true when it took a change from `changes` itself. On macOS the watch's
/// notifications are delivered on the main queue, so the main thread runs its run loop rather
/// than sleeping, and leaves the changes it delivered in the channel.
#[cfg(target_os = "macos")]
fn wait_a_turn(_changes: &mpsc::Receiver<()>) -> bool {
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};
    let until = NSDate::dateWithTimeIntervalSinceNow(TURN.as_secs_f64());
    // SAFETY: NSDefaultRunLoopMode is an immutable NSString constant.
    let mode = unsafe { NSDefaultRunLoopMode };
    NSRunLoop::mainRunLoop().runMode_beforeDate(mode, &until);
    false
}

#[cfg(not(target_os = "macos"))]
fn wait_a_turn(changes: &mpsc::Receiver<()>) -> bool {
    changes.recv_timeout(TURN).is_ok()
}
