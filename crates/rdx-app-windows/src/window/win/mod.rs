//! The Win32 edge of the session window: the executable's entry, the window ([`shell`]),
//! its composition tree ([`composition`]), the presenter library ([`presenter`]), the way
//! from other threads to the window's ([`bridge`]), a guest link's window ([`guest`]) and the
//! `rdx` scheme that starts the app for one ([`scheme`]).

#[cfg(feature = "agent-mcp")]
pub mod agent;
pub mod bridge;
pub mod composition;
pub mod guest;
pub mod key_log;
pub mod mic;
pub mod presenter;
pub mod scheme;
pub mod shell;
pub mod sound;

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use rdx_app::args::launch;
use rdx_app_windows::kit::win::enable_per_monitor_dpi;
use rdx_viewer_core::facade::{parse_quality_flags, PlatformServices, StartOptions, Target};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, TranslateMessage, MSG,
};
use zeroize::Zeroize;

use self::bridge::DebugLog;
use self::shell::{Retry, Ties};
use super::args::{self, ArgumentError, Arguments, SessionCommand, TargetArgument, USAGE};
use crate::chrome::win::app;
use crate::input::win::remove_hook;

/// The exit status of a command line that could not be read.
const USAGE_STATUS: u8 = 2;

/// Removes the low-level keyboard hook on every way out of the program, an unwinding one
/// included.
struct HookGuard;

impl Drop for HookGuard {
    fn drop(&mut self) {
        remove_hook();
    }
}

pub fn main() -> ExitCode {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    match args::parse(&arguments) {
        Ok(Arguments::Run(command)) => match start_options(&command) {
            Ok(options) => finish(run_hand_form(command, options)),
            Err(error) => say(&format!("{error}\n{USAGE}"), ExitCode::from(USAGE_STATUS)),
        },
        Ok(Arguments::App | Arguments::Bootstrap | Arguments::Guest | Arguments::GuestPending) => {
            let launched = launch(&arguments);
            // A guest link is held by the launch alone from here.
            arguments.zeroize();
            match launched {
                Ok(launch @ rdx_app::args::Launch::Guest(_)) => finish(run_guest(launch)),
                Ok(launch) => finish(run_app(launch)),
                Err(error) => say(&format!("{error}\n{USAGE}"), ExitCode::from(USAGE_STATUS)),
            }
        }
        Ok(Arguments::Quit) => quit(),
        Ok(Arguments::RegisterScheme) => finish(scheme::point_at_this_executable()),
        Ok(Arguments::Help) => say(USAGE, ExitCode::SUCCESS),
        Ok(Arguments::Version) => say(
            concat!("rdx-app-windows ", env!("CARGO_PKG_VERSION")),
            ExitCode::SUCCESS,
        ),
        Err(error) => {
            // A guest link with something after it is refused, and wiped all the same.
            arguments.zeroize();
            say(&format!("{error}\n{USAGE}"), ExitCode::from(USAGE_STATUS))
        }
    }
}

/// `--rdx-quit`: asks the running app to quit, which it does only where it runs this file.
/// Nothing is opened, and nothing needs the services a window does.
fn quit() -> ExitCode {
    use rdx_app::instance::{ask_to_quit, QuitAnswer};
    match ask_to_quit() {
        Ok(QuitAnswer::Quitting | QuitAnswer::NotRunning) => ExitCode::SUCCESS,
        Ok(QuitAnswer::Kept) => ExitCode::FAILURE,
        Err(error) => say(&error.to_string(), ExitCode::FAILURE),
    }
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(line) => say(&line, ExitCode::FAILURE),
    }
}

/// Says one thing to whoever started the app from a terminal. An app has no console of its
/// own, so it borrows its parent's; started from anywhere else the line goes nowhere.
fn say(line: &str, status: ExitCode) -> ExitCode {
    // SAFETY: attaches to the parent's console when there is one, and changes nothing else.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    let _ = writeln!(std::io::stderr(), "{line}");
    status
}

/// What every way of running needs first: COM on this thread, which becomes the windows',
/// per-monitor scaling, and the core's services for this computer.
fn prepare() -> Result<Arc<dyn PlatformServices>, String> {
    prepare_thread()?;
    rdx_app::platform(Arc::new(DebugLog)).map_err(|error| error.to_string())
}

/// Per-monitor scaling, and COM on this thread, which becomes the windows'.
fn prepare_thread() -> Result<(), String> {
    enable_per_monitor_dpi();
    // SAFETY: initialises COM for this thread, which becomes the window's, before anything
    // that needs it; the process ends with the thread, so it is never uninitialised.
    if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
        return Err("COM could not be started.".to_owned());
    }
    Ok(())
}

/// A guest link's launch, which hands the link to the running app and ends
/// ([`app::hand_over_guest`]): it needs none of the services a window does, and opens a
/// question only where the link could not be handed on.
fn run_guest(launch: rdx_app::args::Launch) -> Result<(), String> {
    prepare_thread()?;
    app::hand_over_guest(launch)
}

/// The app: a launch that hands the home window to the interface, a terminal's join, or the
/// guest link a launch started it to wait for, served by the channel's one instance.
fn run_app(launch: rdx_app::args::Launch) -> Result<(), String> {
    let _hook = HookGuard;
    let services = prepare()?;
    app::run(launch, services)
}

/// What a session of the hand form starts with: its route, and the quality flags as the core
/// reads them.
fn start_options(command: &SessionCommand) -> Result<StartOptions, ArgumentError> {
    let flags = parse_quality_flags(command.quality_arguments.clone())
        .map_err(|_| ArgumentError::Quality)?;
    Ok(StartOptions {
        // Saved / fail-closed `media_inside_tailscale` is merged in `App::open_with` and
        // `Shell::start`, while `Retry.options` keeps this command-line baseline.
        media_inside_tailscale: command.is_inside_tailscale,
        quality: flags.quality,
        forget_quality: flags.forget_quality,
        // The window plays what the session's audio port renders (`sound`).
        audio: true,
        display: command.display,
        // A window named by hand shows the whole desktop: one app's window comes through
        // the owner, from `rdx stream`, whose open names it
        // (`docs/superpowers/specs/2026-10-17-app-stream-design.md`).
        app: None,
        // The window asks for the saved codec where its presenter decodes it
        // (`Shell::start`).
        codec: None,
        clipboard_sync_mode: None,
    })
}

/// One session window for a device named by hand, which ends with its window.
fn run_hand_form(command: SessionCommand, options: StartOptions) -> Result<(), String> {
    let _hook = HookGuard;
    let services = prepare()?;
    let name = command.target.name().to_owned();
    let target = match command.target {
        TargetArgument::Tailscale(device) => Target::Tailscale { device },
        TargetArgument::Lan(address) => Target::lan(address),
    };
    let content = command.window;
    let retry = Retry {
        target: target.clone(),
        options: options.clone(),
    };
    app::run_standalone(services, |app| {
        app.set_content(content);
        let ties = Ties {
            retry: Some(retry),
            ..Ties::default()
        };
        app.open_with(&name, ties, None, target, options)
    })
}

/// Runs this thread's messages until its window is gone. Each pass, from one GetMessageW to
/// the next, is timed for the key log ([`key_log::dispatched`]).
pub fn run_messages() {
    let mut message = MSG::default();
    // SAFETY: this thread's own message loop, with a message that lives for the calls.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let started = Instant::now();
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
            key_log::dispatched(started.elapsed());
        }
    }
}

#[cfg(test)]
mod tests {
    use rdx_viewer_core::facade::{QualityFilter, QualityMode, QualitySettings};

    use super::*;

    fn command(quality_arguments: &[&str]) -> SessionCommand {
        SessionCommand {
            target: TargetArgument::Tailscale("studio".to_owned()),
            is_inside_tailscale: true,
            window: None,
            quality_arguments: quality_arguments
                .iter()
                .map(|word| (*word).to_owned())
                .collect(),
            display: None,
        }
    }

    /// The flags reach the session as the core reads them: `--scale` alone means manual, and
    /// `--no-remember` is the session's, not a setting.
    #[test]
    fn the_hand_forms_quality_flags_become_the_sessions_start_options() {
        let plain = start_options(&command(&[])).unwrap();
        assert!(plain.media_inside_tailscale);
        assert!(plain.audio, "the window plays the session's sound");
        assert_eq!(plain.quality, None);
        assert!(!plain.forget_quality);

        let scaled = start_options(&command(&["--scale", "50", "--filter", "sharp"])).unwrap();
        assert_eq!(
            scaled.quality,
            Some(QualitySettings {
                mode: QualityMode::Manual,
                scale_permille: 500,
                reduce_audio: false,
                filter: QualityFilter::Sharp,
                ..QualitySettings::default()
            })
        );
        assert!(scaled.media_inside_tailscale, "the route is kept");

        let forgotten = start_options(&command(&["--no-remember"])).unwrap();
        assert_eq!(forgotten.quality, None, "saved settings apply");
        assert!(forgotten.forget_quality);
    }

    /// The place `--display` named reaches the core as it is: whether the host has that many
    /// displays is for the core to say, with its sentence.
    #[test]
    fn the_hand_forms_display_becomes_the_sessions_start_option() {
        assert_eq!(start_options(&command(&[])).unwrap().display, None);
        let second = SessionCommand {
            display: Some(2),
            ..command(&[])
        };
        assert_eq!(start_options(&second).unwrap().display, Some(2));
    }

    #[test]
    fn a_quality_flag_the_core_refuses_ends_the_command_line() {
        for bad in [
            &["--scale", "5"][..],
            &["--priority", "5"],
            &["--scale", "50", "--scale", "60"],
            &["--max-bitrate", "0.1"],
            &["--quality", "fast"],
        ] {
            assert_eq!(
                start_options(&command(bad)).unwrap_err(),
                ArgumentError::Quality,
                "{bad:?}"
            );
        }
    }
}
