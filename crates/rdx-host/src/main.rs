// The Direct host's modules are shared by the macOS host, the Windows host (the Windows Direct
// host design, §3) and a Linux host built with `linux-direct-session` (docs/direct.md §23). A
// host carries a session's sound only when built with the codec (`direct-audio`, §4.10), so its
// feed is built only then.
#[cfg(all(
    feature = "direct-audio",
    any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    )
))]
mod audio_feed;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod audio_setting;
#[cfg(all(target_os = "macos", feature = "public-session"))]
mod desktop_input;
#[cfg(all(target_os = "macos", feature = "public-session"))]
mod development_session;
#[cfg(all(
    feature = "direct-audio",
    any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    )
))]
mod direct_audio;
// The computer's sound for a Direct session on a Windows or Linux host: the platform's capture
// into the session's feed.
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod direct_latency;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod direct_media;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod direct_mic;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod direct_paths;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod direct_session;
#[cfg(all(
    feature = "direct-audio",
    any(
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    )
))]
mod direct_sound;
// The size a pump that scales its captures hands the encoder (docs/direct.md §23.4).
#[cfg(any(
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod direct_sizing;
#[cfg(all(
    target_os = "macos",
    feature = "public-session",
    feature = "guest-links"
))]
mod guest_mac;
// A guest's sound, encoded by the Direct audio lane's own stream: shared by the Mac's guest links
// and the Windows host's.
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session")
    )
))]
mod guest_sound;
// Web Connect beside the guest links of a Mac or Windows host (docs/web-connect.md).
#[cfg(all(
    feature = "guest-links",
    any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session")
    )
))]
mod web_connect;
// Fail-closed polling & reporting of `guest-direct-p2p.json` beside guest links.
#[cfg(all(
    feature = "guest-links",
    any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session")
    )
))]
mod guest_p2p_setting;
// Built with the Windows host whether or not it serves guest links, so that its loop names them
// once (`guest_windows::GuestLinks`).
#[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
mod guest_windows;
#[cfg(any(
    all(
        any(target_os = "macos", target_os = "linux"),
        feature = "public-session"
    ),
    all(target_os = "windows", feature = "windows-owned-session")
))]
mod lan_forget;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "linux", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session")
))]
mod lan_runtime;
#[cfg(any(
    all(
        any(target_os = "macos", target_os = "linux"),
        feature = "public-session"
    ),
    all(target_os = "windows", feature = "windows-owned-session")
))]
mod lan_starts;
// Opening the identity again after it did not open as the host started (docs/direct.md §22.1).
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "public-session")
))]
mod identity_retry;
#[cfg(all(target_os = "macos", feature = "public-session"))]
mod lifecycle_log;
// Sessions without a WebRTC peer on a Linux X11 host (docs/direct.md §23).
#[cfg(all(target_os = "linux", feature = "linux-direct-session"))]
mod linux_direct;
// The X11 pointer for a Direct session: its image for the viewer, and drawn into the picture.
#[cfg(all(target_os = "linux", feature = "linux-direct-session"))]
mod linux_cursor;
// The desktop a Linux host shares: the X11 display or a Wayland compositor's output.
#[cfg(all(target_os = "linux", feature = "public-session"))]
mod linux_desktop;
#[cfg(all(target_os = "linux", feature = "public-session"))]
mod linux_session;
#[cfg(any(
    all(
        any(target_os = "macos", target_os = "linux"),
        feature = "public-session"
    ),
    all(target_os = "windows", feature = "windows-owned-session")
))]
mod maintenance;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod media_route;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod mic_setting;
#[cfg(all(target_os = "macos", feature = "public-session"))]
mod public_host;
#[cfg(all(target_os = "macos", feature = "public-session"))]
mod startup;
#[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
mod tailscale_lookup;
#[cfg(any(
    all(
        any(target_os = "macos", target_os = "linux"),
        feature = "public-session"
    ),
    all(target_os = "windows", feature = "windows-owned-session")
))]
mod thumbnail;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "linux", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session")
))]
mod viewer_name;
mod virtual_mic;
#[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
mod windows_direct;
#[cfg(all(target_os = "windows", feature = "windows-foreground-control"))]
mod windows_foreground;
#[cfg(any(
    all(target_os = "windows", feature = "windows-owned-session"),
    all(test, target_os = "macos", feature = "public-session")
))]
mod windows_input_log;
#[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
mod windows_notice;
#[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
mod windows_owned;

use serde::Serialize;
use std::{env, process::ExitCode};

#[derive(Debug, PartialEq)]
enum Command {
    Launch,
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    StartupControl {
        bootstrap: std::path::PathBuf,
        nonce: String,
    },
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    StartupService,
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    PublicHost {
        bootstrap: std::path::PathBuf,
        nonce: String,
    },
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    PublicHostResume {
        bootstrap: std::path::PathBuf,
        nonce: String,
    },
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    ResumeOnce {
        bootstrap: std::path::PathBuf,
        nonce: String,
    },
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    NativeResume {
        bootstrap: std::path::PathBuf,
        nonce: String,
    },
    #[cfg(all(target_os = "windows", feature = "windows-foreground-control"))]
    WindowsForegroundControl {
        bootstrap: String,
        nonce: String,
    },
    #[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
    WindowsOwnedSession {
        bootstrap: String,
        nonce: String,
        port: u16,
    },
    #[cfg(all(target_os = "linux", feature = "public-session"))]
    PublicX11 {
        bootstrap: std::path::PathBuf,
        nonce: String,
    },
    #[cfg(all(target_os = "linux", feature = "public-session"))]
    ManagedX11,
    #[cfg(any(
        all(target_os = "linux", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session")
    ))]
    ComponentInfo,
    Help,
    Doctor {
        json: bool,
    },
}

fn parse(args: &[String]) -> Result<Command, &'static str> {
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => Ok(Command::Launch),
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        ["startup-service"] => Ok(Command::StartupService),
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        ["startup-control", bootstrap, nonce]
            if std::path::Path::new(bootstrap).is_absolute() && rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::StartupControl {
                bootstrap: bootstrap.into(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        ["public-host", bootstrap, nonce]
            if std::path::Path::new(bootstrap).is_absolute() && rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::PublicHost {
                bootstrap: bootstrap.into(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        ["public-host-resume", bootstrap, nonce]
            if std::path::Path::new(bootstrap).is_absolute() && rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::PublicHostResume {
                bootstrap: bootstrap.into(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        ["resume-once", bootstrap, nonce]
            if std::path::Path::new(bootstrap).is_absolute() && rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::ResumeOnce {
                bootstrap: bootstrap.into(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        ["native-resume", bootstrap, nonce]
            if std::path::Path::new(bootstrap).is_absolute() && rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::NativeResume {
                bootstrap: bootstrap.into(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "windows", feature = "windows-foreground-control"))]
        ["experimental-windows-control", bootstrap, nonce] if rdx_control::valid_nonce(nonce) => {
            Ok(Command::WindowsForegroundControl {
                bootstrap: bootstrap.to_string(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
        ["experimental-windows-owned", bootstrap, nonce] if rdx_control::valid_nonce(nonce) => {
            Ok(Command::WindowsOwnedSession {
                bootstrap: bootstrap.to_string(),
                nonce: nonce.to_string(),
                port: rdx_session::PUBLIC_PORT,
            })
        }
        #[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
        ["experimental-windows-owned", bootstrap, nonce, "--port", port]
            if rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::WindowsOwnedSession {
                bootstrap: bootstrap.to_string(),
                nonce: nonce.to_string(),
                port: port
                    .parse()
                    .map_err(|_| "invalid Windows owned session port")?,
            })
        }
        #[cfg(all(target_os = "linux", feature = "public-session"))]
        ["public-x11", bootstrap, nonce]
            if std::path::Path::new(bootstrap).is_absolute() && rdx_control::valid_nonce(nonce) =>
        {
            Ok(Command::PublicX11 {
                bootstrap: bootstrap.into(),
                nonce: nonce.to_string(),
            })
        }
        #[cfg(all(target_os = "linux", feature = "public-session"))]
        ["managed-x11"] => Ok(Command::ManagedX11),
        #[cfg(any(
            all(target_os = "linux", feature = "public-session"),
            all(target_os = "windows", feature = "windows-owned-session")
        ))]
        ["--component-info"] => Ok(Command::ComponentInfo),
        ["--help" | "-h"] => Ok(Command::Help),
        ["doctor"] => Ok(Command::Doctor { json: false }),
        ["doctor", "--json"] => Ok(Command::Doctor { json: true }),
        _ => {
            #[cfg(all(target_os = "windows", feature = "windows-foreground-control"))]
            {
                Err("expected --help, doctor [--json], or internal Windows foreground control invocation")
            }
            #[cfg(not(all(target_os = "windows", feature = "windows-foreground-control")))]
            {
                Err("expected --help or doctor [--json]; launch the installed app to request permissions")
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum PermissionState {
    #[cfg(target_os = "macos")]
    Granted,
    #[cfg(target_os = "macos")]
    NotGranted,
    #[cfg(not(target_os = "macos"))]
    Unsupported,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Attribution {
    #[cfg(target_os = "macos")]
    BundleIdentityRecognizedAttributionUnverified,
    #[cfg(target_os = "macos")]
    UnbundledAttributionUnverified,
    #[cfg(not(target_os = "macos"))]
    Unsupported,
}

#[derive(Serialize)]
struct VirtualMicDoctorSnapshot {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    driver_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    setting_on: Option<bool>,
    active_session: bool,
}

#[derive(Serialize)]
struct Snapshot {
    schema_version: u32,
    platform: &'static str,
    attribution: Attribution,
    screen_capture: PermissionState,
    accessibility: PermissionState,
    event_posting: PermissionState,
    capture_operation: &'static str,
    input_operation: &'static str,
    remote_sessions: &'static str,
    virtual_mic: VirtualMicDoctorSnapshot,
}

#[cfg(target_os = "macos")]
mod native {
    #[repr(C)]
    #[derive(Default)]
    pub struct Permissions {
        pub screen_capture: u8,
        pub accessibility: u8,
        pub recognized_bundle: u8,
        pub event_posting: u8,
    }
    extern "C" {
        pub fn rdx_permissions(result: *mut Permissions) -> i32;
        pub fn rdx_run_app() -> i32;
    }
}

fn snapshot() -> Result<Snapshot, &'static str> {
    #[cfg(target_os = "macos")]
    let (screen_capture, accessibility, event_posting, attribution) = {
        let mut permissions = native::Permissions::default();
        // The adapter writes exactly one repr(C) value and does not retain its pointer.
        if unsafe { native::rdx_permissions(&mut permissions) } != 0 {
            return Err("could not read native permissions");
        }
        let state = |granted| {
            if granted == 1 {
                PermissionState::Granted
            } else {
                PermissionState::NotGranted
            }
        };
        (
            state(permissions.screen_capture),
            state(permissions.accessibility),
            state(permissions.event_posting),
            if permissions.recognized_bundle == 1 {
                Attribution::BundleIdentityRecognizedAttributionUnverified
            } else {
                Attribution::UnbundledAttributionUnverified
            },
        )
    };
    #[cfg(not(target_os = "macos"))]
    let (screen_capture, accessibility, event_posting, attribution) = (
        PermissionState::Unsupported,
        PermissionState::Unsupported,
        PermissionState::Unsupported,
        Attribution::Unsupported,
    );
    let desktop_operation = if cfg!(target_os = "macos")
        || cfg!(all(target_os = "linux", feature = "public-session"))
    {
        "not_attempted"
    } else {
        "not_implemented"
    };
    let mic_probe = virtual_mic::platform_backend().probe();
    let mic_setting_on = {
        #[cfg(any(feature = "public-session", feature = "development-session"))]
        {
            match rdx_session::access::mic::installed() {
                rdx_session::access::mic::MicSetting::On => Some(true),
                rdx_session::access::mic::MicSetting::Off => Some(false),
                rdx_session::access::mic::MicSetting::Unreadable => None,
            }
        }
        #[cfg(not(any(feature = "public-session", feature = "development-session")))]
        {
            None
        }
    };
    Ok(Snapshot {
        schema_version: 1,
        platform: env::consts::OS,
        attribution,
        screen_capture,
        accessibility,
        event_posting,
        capture_operation: desktop_operation,
        input_operation: desktop_operation,
        remote_sessions: if cfg!(all(
            any(target_os = "macos", target_os = "linux"),
            feature = "public-session"
        )) {
            "not_attempted"
        } else {
            "not_implemented"
        },
        virtual_mic: VirtualMicDoctorSnapshot {
            state: mic_probe.availability.word(),
            driver_version: mic_probe.driver_version,
            setting_on: mic_setting_on,
            active_session: false,
        },
    })
}

/// Which Tailscale peer a host lets in, as the help of every build that listens for one says
/// it. Being one of the owner's own devices is not enough: `rdx_session::access` has the
/// rule, and the grant is the only way in.
#[cfg(any(
    all(target_os = "linux", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session")
))]
const ADMITTED_TAILSCALE_PEER: &str = "an authenticated same-owner Tailscale peer that was granted RDX access in the Tailscale admin console";

fn run(command: Command) -> Result<(), String> {
    match command {
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        Command::StartupControl { bootstrap, nonce } => {
            startup::control(&bootstrap, &nonce).map_err(|error| error.to_string())?
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        Command::StartupService => public_host::run_native().map_err(String::from)?,
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        Command::PublicHost { bootstrap, nonce } => {
            public_host::run(&bootstrap, &nonce).map_err(String::from)?
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        Command::PublicHostResume { bootstrap, nonce } => {
            public_host::run_resume(&bootstrap, &nonce).map_err(String::from)?
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        Command::ResumeOnce { bootstrap, nonce } => {
            startup::resume_once(&bootstrap, &nonce).map_err(|error| error.to_string())?;
        }
        #[cfg(all(target_os = "macos", feature = "public-session"))]
        Command::NativeResume { bootstrap, nonce } => {
            let control =
                startup::native_resume(&bootstrap, &nonce).map_err(|error| error.to_string())?;
            public_host::run_resumed_control(control).map_err(String::from)?
        }
        #[cfg(all(target_os = "windows", feature = "windows-foreground-control"))]
        Command::WindowsForegroundControl { bootstrap, nonce } => {
            windows_foreground::run(&bootstrap, &nonce).map_err(|error| error.to_string())?
        }
        #[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
        Command::WindowsOwnedSession {
            bootstrap,
            nonce,
            port,
        } => {
            rdx_win_desktop::enable_per_monitor_dpi().map_err(|_| "dpi_awareness")?;
            windows_owned::run(&bootstrap, &nonce, port).map_err(String::from)?
        }
        #[cfg(all(target_os = "linux", feature = "public-session"))]
        Command::PublicX11 { bootstrap, nonce } => {
            linux_session::run_public(&bootstrap, &nonce).map_err(String::from)?
        }
        #[cfg(all(target_os = "linux", feature = "public-session"))]
        Command::ManagedX11 => linux_session::run_managed().map_err(String::from)?,
        #[cfg(any(
            all(target_os = "linux", feature = "public-session"),
            all(target_os = "windows", feature = "windows-owned-session")
        ))]
        Command::ComponentInfo => println!(
            "{}",
            serde_json::json!({
                "component": "host",
                "version": env!("CARGO_PKG_VERSION"),
                "channel": rdx_control::CHANNEL,
                "architecture": env::consts::ARCH,
                "control_protocol": rdx_control::CONTROL_PROTOCOL,
                "session_protocol": rdx_control::SESSION_PROTOCOL,
                "media_abi": rdx_control::MEDIA_ABI,
            })
        ),
        Command::Help => {
            #[cfg(all(target_os = "windows", feature = "windows-owned-session"))]
            println!("RDX Host\n\nUsage: rdx-host [--help | doctor [--json]]\n\nUse the matching RDX CLI for foreground hosting. Connections require a LAN pairing, or {ADMITTED_TAILSCALE_PEER}.");
            #[cfg(all(
                target_os = "windows",
                feature = "windows-foreground-control",
                not(feature = "windows-owned-session")
            ))]
            println!("RDX Host\n\nUsage: rdx-host [--help | doctor [--json]]\n\nThis build has internal Windows foreground lifecycle control only. It does not admit remote desktop sessions. Use the matching RDX CLI when Windows hosting becomes available.");
            #[cfg(all(target_os = "linux", feature = "public-session"))]
            println!("RDX Host\n\nUsage: rdx-host [--help | doctor [--json]]\n\nUse the matching RDX CLI for foreground hosting. Hosting requires an X11 desktop. Connections require a LAN pairing, or {ADMITTED_TAILSCALE_PEER}. Audio, clipboard, and Wayland hosting are unavailable.");
            #[cfg(not(any(
                all(target_os = "linux", feature = "public-session"),
                all(target_os = "windows", feature = "windows-foreground-control")
            )))]
            println!("RDX Host\n\nUsage: rdx-host [--help | doctor [--json]]\n\nOpen the installed macOS app to review and request permissions.\nDoctor observes permissions without prompting. Attribution remains unverified.\nUse the matching RDX CLI to host or join. Permission observations do not prove desktop operation.");
        }
        Command::Doctor { json } => {
            let report = snapshot()?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
                );
            } else {
                println!("RDX Host permission observations\n{}\n\nPermission observations do not prove capture, input, or installed-host attribution.\nUse the matching RDX CLI to host or join. Permission observations do not prove desktop operation.", serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?);
            }
        }
        Command::Launch => {
            #[cfg(target_os = "macos")]
            // AppKit owns the main-thread event loop until the user quits.
            match unsafe { native::rdx_run_app() } {
                0 => (),
                2 => return Err(
                    "open the installed RDX Host app; GUI launch requires a recognized .app bundle"
                        .into(),
                ),
                3 => {
                    return Err(
                        "RDX Host runs in the background; use the RDX CLI to host or join".into(),
                    )
                }
                _ => return Err("native host application failed".into()),
            }
            #[cfg(not(target_os = "macos"))]
            return Err("the permission app is only implemented for macOS".into());
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", feature = "experimental-x11-capture"))]
    if let Some(result) = rdx_x11::dispatch_worker() {
        return result;
    }
    #[cfg(target_os = "macos")]
    if env::args().skip(1).eq(["clipboard-worker"]) {
        return rdx_clipboard::run();
    }
    let command = match parse(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("rdx-host: {error}");
            return ExitCode::from(2);
        }
    };
    match run(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rdx-host: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requests_are_not_cli_commands() {
        for args in [
            vec!["request"],
            vec!["doctor", "--request"],
            vec!["doctor", "--json", "extra"],
        ] {
            assert!(parse(&args.into_iter().map(String::from).collect::<Vec<_>>()).is_err());
        }
    }
    #[test]
    #[cfg(all(target_os = "linux", feature = "public-session"))]
    fn public_and_managed_x11_command_shapes() {
        let parse =
            |args: &[&str]| parse(&args.iter().map(ToString::to_string).collect::<Vec<_>>());
        let nonce = "a".repeat(64);
        assert!(matches!(
            parse(&["public-x11", "/tmp/rdx-launch.sock", &nonce]),
            Ok(Command::PublicX11 { .. })
        ));
        assert!(parse(&["public-x11", "relative.sock", &nonce]).is_err());
        assert!(parse(&["public-x11", "/tmp/rdx-launch.sock", "invalid"]).is_err());
        assert!(parse(&["public-x11", "/tmp/rdx-launch.sock", &nonce, "extra"]).is_err());
        assert_eq!(parse(&["managed-x11"]), Ok(Command::ManagedX11));
        assert!(parse(&["managed-x11", "extra"]).is_err());
    }
    #[test]
    #[cfg(any(
        all(target_os = "linux", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session")
    ))]
    fn component_info_is_exact_read_only_command() {
        let parse =
            |args: &[&str]| parse(&args.iter().map(ToString::to_string).collect::<Vec<_>>());
        assert_eq!(parse(&["--component-info"]), Ok(Command::ComponentInfo));
        assert!(parse(&["--component-info", "extra"]).is_err());
    }
    #[test]
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    fn startup_entries_require_fixed_service_args_and_authenticated_controller_shape() {
        let parse =
            |args: &[&str]| parse(&args.iter().map(ToString::to_string).collect::<Vec<_>>());
        assert_eq!(parse(&["startup-service"]), Ok(Command::StartupService));
        assert!(parse(&["startup-service", "--install"]).is_err());
        assert!(parse(&["startup-control", "relative", &"a".repeat(64)]).is_err());
        assert!(parse(&["startup-control", "/tmp/example.sock", "invalid"]).is_err());
        assert!(matches!(
            parse(&["startup-control", "/tmp/example.sock", &"a".repeat(64)]),
            Ok(Command::StartupControl { .. })
        ));
    }

    #[test]
    #[cfg(all(target_os = "macos", feature = "public-session"))]
    fn resume_entries_require_bootstrap_path_and_nonce() {
        let parse =
            |args: &[&str]| parse(&args.iter().map(ToString::to_string).collect::<Vec<_>>());
        let nonce = "a".repeat(64);
        for entry in ["public-host-resume", "resume-once", "native-resume"] {
            assert!(parse(&[entry]).is_err());
            assert!(parse(&[entry, "relative", &nonce]).is_err());
            assert!(parse(&[entry, "/tmp/example.sock", "invalid"]).is_err());
            assert!(parse(&[entry, "/tmp/example.sock", &nonce, "extra"]).is_err());
        }
        assert!(matches!(
            parse(&["public-host-resume", "/tmp/example.sock", &nonce]),
            Ok(Command::PublicHostResume { .. })
        ));
        assert!(matches!(
            parse(&["resume-once", "/tmp/example.sock", &nonce]),
            Ok(Command::ResumeOnce { .. })
        ));
        assert!(matches!(
            parse(&["native-resume", "/tmp/example.sock", &nonce]),
            Ok(Command::NativeResume { .. })
        ));
    }

    #[test]
    fn distinguishes_launch_from_diagnostics() {
        assert_eq!(parse(&[]), Ok(Command::Launch));
        assert_eq!(
            parse(&["doctor".into(), "--json".into()]),
            Ok(Command::Doctor { json: true })
        );
    }
}
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod clipboard_session;
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod cursor_session;
