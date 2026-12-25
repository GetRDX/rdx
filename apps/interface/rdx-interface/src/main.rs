#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//! The RDX interface on GPUI. Only `--version` prints on standard output, one line; an error that
//! ends the app is one line on standard error, naming no device or address.

use rdx_interface::args::{self, Launch};
use rdx_interface::{app, logger, slot, terminate, version};
use std::io::Write;
use std::process::ExitCode;

/// The exit status of arguments that were refused (`EX_USAGE`).
const USAGE_STATUS: u8 = 64;

/// The build's one line on standard output. On Windows this program has no console, so the line
/// reaches only a parent that gave it a pipe, as `rdx update` does.
fn print_version() -> ExitCode {
    match writeln!(std::io::stdout(), "{}", version::line()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn main() -> ExitCode {
    if let Some(code) = rdx_ops::internal::try_run_from_args() {
        return code;
    }
    let (faults, update_failed) = match args::parse(std::env::args().skip(1)) {
        // Answered before anything else starts (no logger, slot or app): the updater runs a
        // staged interface with it to see which build it is.
        Ok(Launch::Version) => return print_version(),
        Ok(Launch::AskQuit) => {
            logger::install();
            return slot::ask_quit();
        }
        Ok(Launch::Home(faults, update_failed)) => (faults, update_failed),
        Err(error) => {
            eprintln!("{}", rdx_words::app::not_started(&error.to_string()));
            return ExitCode::from(USAGE_STATUS);
        }
    };
    rdx_ops::update::cleanup_stale_updater_helpers();
    logger::install();
    // A development fault: an interface that crashes as it starts, before any window, for the
    // RDX app's launch alert (issue #722).
    if faults.is_launch_panic() {
        panic!("the development fault launch-panic ended the launch before any window");
    }
    // Before the slot is claimed, so that a SIGTERM during start-up is Quit too.
    let terminated = terminate::install();
    // The slot decides before GPUI starts: a launch that hands over shows no window.
    let slot = match slot::claim(terminated) {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            // The running interface raised its window: this launch opened it.
            app::record_opened();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!(
                "{} ({:?})",
                rdx_words::interface::COULD_NOT_START,
                error.kind()
            );
            return ExitCode::FAILURE;
        }
    };
    gpui_platform::application().run(move |cx| app::start(cx, slot, faults, update_failed));
    ExitCode::SUCCESS
}
