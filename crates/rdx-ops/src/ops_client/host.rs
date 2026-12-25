//! Direct in-process host lifecycle execution for all 6 [`HostAction`] variants, eliminating
//! double-spawning `rdx host ...` and stdout scraping.

use rdx_control::app_bridge::{Answer, HostAction, StartFlags};
use rdx_words::app_bridge as words;

/// Executes `action` directly in-process via `rdx-ops` host modules and returns
/// [`Answer::Hosting`] (or [`Answer::Refused`] when the action does not exist on this platform).
pub fn run(action: &HostAction) -> Answer {
    match run_inner(action) {
        None => Answer::Refused {
            sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
        },
        Some((ok, lines)) => Answer::Hosting {
            fault: crate::ops::host::fault(action, ok, &lines),
        },
    }
}

/// Returns `None` when the action is not available on this platform, otherwise `(ok, lines)` for
/// fault classification.
fn run_inner(action: &HostAction) -> Option<(bool, Vec<String>)> {
    let mut buf = Vec::new();
    let result: Result<(), String> = match action {
        HostAction::Background { flags } => run_background(*flags, &mut buf),
        HostAction::Stop => run_stop(&mut buf),
        HostAction::SignInStartup { flags, elevated } => {
            if elevated.is_some() && !cfg!(target_os = "windows") {
                return None;
            }
            run_sign_in_startup(*flags, *elevated, &mut buf)
        }
        HostAction::RemoveSignInStartup => run_remove_sign_in_startup(&mut buf),
        HostAction::Reset => {
            #[cfg(target_os = "macos")]
            {
                crate::installed_host::reset(&mut buf).map_err(|e| e.to_string())
            }
            #[cfg(not(target_os = "macos"))]
            {
                return None;
            }
        }
        HostAction::PermissionSetup => {
            #[cfg(target_os = "macos")]
            {
                crate::host_permissions::run(&mut buf)
            }
            #[cfg(not(target_os = "macos"))]
            {
                return None;
            }
        }
    };

    let mut lines = super::text_lines(&buf);
    match result {
        Ok(()) => Some((true, lines)),
        Err(error) => {
            lines.extend(super::text_lines(error.as_bytes()));
            Some((false, lines))
        }
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn apply_flags(flags: StartFlags, output: &mut Vec<u8>) -> Result<bool, String> {
    let mut saved_any = false;
    if let Some(enabled) = flags.lan {
        crate::host_lan::apply(enabled, crate::host_lan::Occasion::Start, output)?;
        saved_any = true;
    }
    if let Some(enabled) = flags.audio {
        crate::host_audio::apply(enabled, crate::host_audio::Occasion::Start, output)?;
        saved_any = true;
    }
    if let Some(enabled) = flags.media_inside_tailscale {
        crate::host_media::apply(enabled, crate::host_media::Occasion::Start, output)?;
        saved_any = true;
    }
    Ok(saved_any)
}

fn run_background(flags: StartFlags, output: &mut Vec<u8>) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    crate::earlier_host::refuse_while_running(false)?;

    #[cfg(target_os = "macos")]
    {
        let _ = apply_flags(flags, output)?;
        crate::update::note_cli();
        crate::installed_host::detach(output, crate::host_banner::Invitations::Withhold)
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        // Do not save flags when starting outside a desktop session.
        if crate::linux_startup::background_session().is_err() {
            return crate::linux_host::detach(
                output,
                crate::host_banner::Invitations::Withhold,
                crate::linux_host::LanFlag::Absent,
            )
            .map_err(|e| e.to_string());
        }
        let saved = apply_flags(flags, output)?;
        crate::update::note_cli();
        let lan_flag = if saved {
            crate::linux_host::LanFlag::Saved
        } else {
            crate::linux_host::LanFlag::Absent
        };
        crate::linux_host::detach(output, crate::host_banner::Invitations::Withhold, lan_flag)
            .map_err(|e| {
                let err = if saved {
                    crate::linux_host::after_lan_flag(e)
                } else {
                    e
                };
                err.to_string()
            })
    }
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    {
        let saved = apply_flags(flags, output)?;
        crate::update::note_cli();
        let lan_flag = if saved {
            crate::windows_host::LanFlag::Saved
        } else {
            crate::windows_host::LanFlag::Absent
        };
        crate::windows_host::detach(output, crate::host_banner::Invitations::Withhold, lan_flag)
            .map_err(|e| {
                let err = if saved {
                    crate::windows_host::after_lan_flag(e)
                } else {
                    e
                };
                err.to_string()
            })
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )))]
    {
        let _ = (flags, output);
        Err("Hosting is not available in this build.".to_owned())
    }
}

fn run_stop(output: &mut Vec<u8>) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    crate::earlier_host::refuse_while_running(true)?;

    #[cfg(target_os = "macos")]
    {
        crate::installed_host::down(output).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_host::down(output).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_startup::down(output).map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = output;
        Err("Hosting is not available on this platform.".to_owned())
    }
}

fn run_sign_in_startup(
    flags: StartFlags,
    elevated: Option<bool>,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    crate::earlier_host::refuse_while_running(false)?;

    #[cfg(target_os = "macos")]
    {
        let _ = elevated;
        let _ = apply_flags(flags, output)?;
        crate::update::note_cli();
        crate::installed_host::install(output, crate::host_banner::Invitations::Withhold)
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        let _ = elevated;
        let _ = apply_flags(flags, output)?;
        crate::update::note_cli();
        crate::linux_startup::install(output).map_err(|e| e.to_string())
    }
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    {
        let _ = apply_flags(flags, output)?;
        crate::update::note_cli();
        crate::windows_startup::install(output, elevated, crate::host_banner::Invitations::Withhold)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )))]
    {
        let _ = (flags, elevated, output);
        Err("Sign-in hosting is not available in this build.".to_owned())
    }
}

fn run_remove_sign_in_startup(output: &mut Vec<u8>) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    crate::earlier_host::refuse_while_running(true)?;

    #[cfg(target_os = "macos")]
    {
        crate::installed_host::uninstall(output).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_startup::uninstall(output).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_startup::uninstall(output).map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = output;
        Err("Sign-in hosting is not available on this platform.".to_owned())
    }
}
