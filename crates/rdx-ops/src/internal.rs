//! Early-exit internal headless dispatch for GUI binaries (`rdx-interface`, unified apps).
//!
//! Call [`try_run_from_args`] at line 1 of `main()` BEFORE initializing GPUI, AppKit, Win32, or
//! GTK. It intercepts ONLY internal OS/host-handover/self-update invocations:
//! - `["host", "detached-owner" | "down" | "--detach" | "--daemon" | "--daemon-remove"]`
//! - `["update", "--for-host" | "--apply-for-host" | "--move-host" | "--reopen-app" |
//!    "--apply-app-update" | "--cleanup-stage", ...]`
//!
//! Every other argument vector (normal launch, `--version`, `--ask-quit`, `--update-failed`,
//! `--rdx-guest`, `--rdx-quit`, etc.) returns `None` so GUI startup proceeds untouched.

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

/// Internal headless command recognized at process startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InternalCommand {
    HostDetachedOwner,
    HostDown,
    HostDetach,
    HostDaemon,
    HostDaemonRemove,
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    Update(crate::update::Command),
    /// Recognized internal `update` flag with malformed arguments; exits with failure rather than
    /// opening a GUI window.
    InvalidUpdate,
}

/// Checks `std::env::args_os()` for an internal headless command. Returns `Some(ExitCode)` if one
/// was matched and executed (the caller must immediately return that code from `main()`), or
/// `None` if normal GUI startup should proceed.
pub fn try_run_from_args() -> Option<ExitCode> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let command = parse_args(&args)?;
    Some(run(command))
}

/// Parses an argument slice (excluding `argv[0]`) into an [`InternalCommand`], or `None` when the
/// arguments belong to normal GUI startup.
pub fn parse_args(args: &[OsString]) -> Option<InternalCommand> {
    let first = args.first()?.to_str()?;
    match first {
        "host" => {
            if args.len() != 2 {
                return None;
            }
            match args[1].to_str()? {
                "detached-owner" => Some(InternalCommand::HostDetachedOwner),
                "down" => Some(InternalCommand::HostDown),
                "--detach" => Some(InternalCommand::HostDetach),
                "--daemon" => Some(InternalCommand::HostDaemon),
                "--daemon-remove" => Some(InternalCommand::HostDaemonRemove),
                _ => None,
            }
        }
        "update" => {
            let flag = args.get(1)?.to_str()?;
            if !is_internal_update_flag(flag) {
                return None;
            }
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            {
                match crate::update::parse_os(&args[1..]) {
                    Ok(cmd) => Some(InternalCommand::Update(cmd)),
                    Err(_) => Some(InternalCommand::InvalidUpdate),
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            {
                Some(InternalCommand::InvalidUpdate)
            }
        }
        _ => None,
    }
}

/// Whether `flag` after `"update"` is one of the 6 internal headless updater flags.
fn is_internal_update_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--for-host"
            | "--apply-for-host"
            | "--move-host"
            | "--reopen-app"
            | "--apply-app-update"
            | "--cleanup-stage"
    )
}

fn run(command: InternalCommand) -> ExitCode {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let result = execute(command, &mut out);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(command: InternalCommand, output: &mut impl Write) -> Result<(), String> {
    match command {
        InternalCommand::InvalidUpdate => Err("Invalid internal update arguments.".to_owned()),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        InternalCommand::Update(cmd) => crate::update::run(cmd, output),
        InternalCommand::HostDetachedOwner => {
            #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
            {
                crate::windows_host::detached_owner(output).map_err(|error| error.to_string())
            }
            #[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
            {
                let _ = output;
                Err("host detached-owner is not supported in this build.".to_owned())
            }
        }
        InternalCommand::HostDown => {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            crate::earlier_host::refuse_while_running(true)?;
            #[cfg(target_os = "macos")]
            {
                crate::installed_host::down(output).map_err(|error| error.to_string())
            }
            #[cfg(target_os = "linux")]
            {
                crate::linux_host::down(output).map_err(|error| error.to_string())
            }
            #[cfg(target_os = "windows")]
            {
                crate::windows_startup::down(output).map_err(|error| error.to_string())
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            {
                let _ = output;
                Err("host down is not supported on this platform.".to_owned())
            }
        }
        InternalCommand::HostDetach => {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            {
                crate::earlier_host::refuse_while_running(false)?;
                crate::update::note_cli();
            }
            #[cfg(target_os = "macos")]
            {
                crate::installed_host::detach(output, crate::host_banner::Invitations::Withhold)
                    .map_err(|error| error.to_string())
            }
            #[cfg(target_os = "linux")]
            {
                crate::linux_host::detach(
                    output,
                    crate::host_banner::Invitations::Withhold,
                    crate::linux_host::LanFlag::Absent,
                )
                .map_err(|error| error.to_string())
            }
            #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
            {
                crate::windows_host::detach(
                    output,
                    crate::host_banner::Invitations::Withhold,
                    crate::windows_host::LanFlag::Absent,
                )
                .map_err(|error| error.to_string())
            }
            #[cfg(not(any(
                target_os = "macos",
                target_os = "linux",
                all(target_os = "windows", feature = "windows-host-catalog")
            )))]
            {
                let _ = output;
                Err("host --detach is not supported in this build.".to_owned())
            }
        }
        InternalCommand::HostDaemon => {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            {
                crate::earlier_host::refuse_while_running(false)?;
                crate::update::note_cli();
            }
            #[cfg(target_os = "macos")]
            {
                crate::installed_host::install(output, crate::host_banner::Invitations::Withhold)
                    .map_err(|error| error.to_string())
            }
            #[cfg(target_os = "linux")]
            {
                crate::linux_startup::install(output).map_err(|error| error.to_string())
            }
            #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
            {
                crate::windows_startup::install(
                    output,
                    None,
                    crate::host_banner::Invitations::Withhold,
                )
                .map_err(|error| error.to_string())
            }
            #[cfg(not(any(
                target_os = "macos",
                target_os = "linux",
                all(target_os = "windows", feature = "windows-host-catalog")
            )))]
            {
                let _ = output;
                Err("host --daemon is not supported in this build.".to_owned())
            }
        }
        InternalCommand::HostDaemonRemove => {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            crate::earlier_host::refuse_while_running(true)?;
            #[cfg(target_os = "macos")]
            {
                crate::installed_host::uninstall(output).map_err(|error| error.to_string())
            }
            #[cfg(target_os = "linux")]
            {
                crate::linux_startup::uninstall(output).map_err(|error| error.to_string())
            }
            #[cfg(target_os = "windows")]
            {
                crate::windows_startup::uninstall(output).map_err(|error| error.to_string())
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            {
                let _ = output;
                Err("host --daemon-remove is not supported on this platform.".to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn os(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn recognizes_all_internal_host_subcommands() {
        assert_eq!(
            parse_args(&os(&["host", "detached-owner"])),
            Some(InternalCommand::HostDetachedOwner)
        );
        assert_eq!(
            parse_args(&os(&["host", "down"])),
            Some(InternalCommand::HostDown)
        );
        assert_eq!(
            parse_args(&os(&["host", "--detach"])),
            Some(InternalCommand::HostDetach)
        );
        assert_eq!(
            parse_args(&os(&["host", "--daemon"])),
            Some(InternalCommand::HostDaemon)
        );
        assert_eq!(
            parse_args(&os(&["host", "--daemon-remove"])),
            Some(InternalCommand::HostDaemonRemove)
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn recognizes_all_six_internal_update_subcommands() {
        use crate::update::Command;
        let instance = "a".repeat(64);
        assert!(matches!(
            parse_args(&os(&["update", "--for-host", &instance, "0.2.0", "-"])),
            Some(InternalCommand::Update(Command::ForHost { .. }))
        ));
        assert!(matches!(
            parse_args(&os(&[
                "update",
                "--apply-for-host",
                &instance,
                "detach",
                "same",
                "1700000000"
            ])),
            Some(InternalCommand::Update(Command::ApplyForHost { .. }))
        ));
        assert_eq!(
            parse_args(&os(&["update", "--move-host", "1700000000"])),
            Some(InternalCommand::Update(Command::MoveHost {
                requested: 1_700_000_000,
            }))
        );
        assert_eq!(
            parse_args(&os(&["update", "--reopen-app", "4242"])),
            Some(InternalCommand::Update(Command::ReopenApp {
                pid: 4242,
                failure: None,
            }))
        );
        assert_eq!(
            parse_args(&os(&[
                "update",
                "--apply-app-update",
                "--app-dir",
                "/apps/RDX",
                "--stage",
                "/apps/.rdx-app-update-1",
                "--wait-pid",
                "99"
            ])),
            Some(InternalCommand::Update(Command::ApplyAppUpdate {
                app_dir: PathBuf::from("/apps/RDX"),
                stage_dir: PathBuf::from("/apps/.rdx-app-update-1"),
                wait_pid: Some(99),
            }))
        );
        assert_eq!(
            parse_args(&os(&[
                "update",
                "--cleanup-stage",
                "/apps/.rdx-app-update-1"
            ])),
            Some(InternalCommand::Update(Command::CleanupStage {
                stage_dir: PathBuf::from("/apps/.rdx-app-update-1"),
            }))
        );
        // Malformed internal update invocation is intercepted as InvalidUpdate rather than
        // falling through to GUI startup.
        assert_eq!(
            parse_args(&os(&["update", "--reopen-app", "not-a-pid"])),
            Some(InternalCommand::InvalidUpdate)
        );
    }

    #[test]
    fn ignores_normal_gui_and_non_internal_arguments() {
        for args in [
            &[][..],
            &["--version"],
            &["--ask-quit"],
            &["--update-failed", "failed"],
            &["--rdx-guest", "https://relay.example.com/g/ABCD#secret"],
            &["--rdx-quit"],
            &["host"],
            &["host", "status"],
            &["host", "reset"],
            &["host", "down", "--extra"],
            &["update"],
            &["update", "--check"],
            &["update", "--repair"],
            &["update", "--clean-viewers"],
            &["update", "studio"],
        ] {
            assert_eq!(parse_args(&os(args)), None, "{args:?}");
        }
    }
}
