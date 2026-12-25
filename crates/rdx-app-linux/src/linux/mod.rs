//! The GTK edge: the executable's entry, the app ([`app`]), its session windows ([`window`]),
//! the way from other threads to GTK's ([`inbox`]), the frame sink and its decoders ([`sink`],
//! [`vaapi`], [`openh264`]) and the picture's drawing ([`presenter`]).

mod app;
mod dl;
mod gl;
mod inbox;
mod launch_alert;
mod mic;
mod openh264;
mod pill;
mod presenter;
mod pulse;
mod sink;
mod sound;
mod stats;
mod vaapi;
mod window;
mod writer;

use std::ffi::CString;
use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;

use rdx_app::args::{launch, Launch};
use rdx_app::instance::{claim, Served};
use rdx_viewer_core::facade::{
    parse_quality_flags, LogCategory, LogLevel, LogSink, PlatformServices, StartOptions, Target,
};

use crate::args::{self, ArgumentError, Arguments, SessionCommand, TargetArgument, USAGE};
use crate::decode::{open_first, Backend, Fallback, OpenSoftware, VideoDecoder};

/// The exit status of a command line that could not be read.
const USAGE_STATUS: u8 = 2;
/// The app's id on the desktop: its windows' Wayland app id and X11 class, and the name of the
/// launcher a package installs.
pub const APP_ID: &str = if matches!(rdx_control::CHANNEL.as_bytes(), b"release") {
    "io.getrdx.RDX"
} else {
    "io.getrdx.RDX.Development"
};
const NO_GTK: &str = "GTK could not start: there is no display to open a window on.";

pub fn main() -> ExitCode {
    // SAFETY: a name that lives for the process, as syslog keeps it.
    unsafe { libc::openlog(c"rdx-app".as_ptr(), libc::LOG_PID, libc::LOG_USER) };
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match args::parse(&arguments) {
        Ok(Arguments::Run(command)) => match start_options(&command) {
            Ok(options) => finish(run_hand_form(command, options)),
            Err(error) => refuse(&error.to_string()),
        },
        Ok(Arguments::Bootstrap) => match launch(&arguments) {
            Ok(launch) => finish(run_app(&launch)),
            Err(error) => refuse(&error.to_string()),
        },
        Ok(Arguments::Home) => match launch(&arguments) {
            Ok(launch) => finish(run_app(&launch)),
            Err(error) => refuse(&error.to_string()),
        },
        Ok(Arguments::Help) => print(USAGE),
        Ok(Arguments::Version) => print(concat!("rdx-app-linux ", env!("CARGO_PKG_VERSION"))),
        Err(error) => refuse(&error.to_string()),
    }
}

fn print(line: &str) -> ExitCode {
    let _ = writeln!(std::io::stdout(), "{line}");
    ExitCode::SUCCESS
}

fn refuse(line: &str) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "{line}\n{USAGE}");
    ExitCode::from(USAGE_STATUS)
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(line) => {
            let _ = writeln!(std::io::stderr(), "{line}");
            ExitCode::FAILURE
        }
    }
}

/// The core's lines, and the shell's own, go to the system log. None holds an address, a
/// name or anything of real input (`LogSink`).
struct SysLog;

impl LogSink for SysLog {
    fn log(&self, level: LogLevel, category: LogCategory, message: String) {
        let priority = match level {
            LogLevel::Error => libc::LOG_ERR,
            LogLevel::Notice => libc::LOG_NOTICE,
            // As on Windows: the lifecycle and the errors, nothing chattier.
            LogLevel::Info | LogLevel::Debug => return,
        };
        syslog(priority, category.name(), &message);
    }
}

fn syslog(priority: libc::c_int, category: &str, message: &str) {
    let line = format!("{category}: {message}").replace('\0', " ");
    let Ok(line) = CString::new(line) else {
        return;
    };
    // SAFETY: a format of one string, and that string, terminated, for the call.
    unsafe { libc::syslog(priority, c"%s".as_ptr(), line.as_ptr()) };
}

pub fn log_error(message: &str) {
    syslog(libc::LOG_ERR, "media", message);
}

/// The first decoder that opens: VA-API, which goes on in the system's openh264 if it gives up
/// during the session ([`Fallback`]), then openh264. None with neither, and each refusal's
/// reason is logged.
pub fn open_decoder() -> Option<Box<dyn VideoDecoder>> {
    let opened = open_first(|backend| {
        let opened = match backend {
            Backend::Vaapi => vaapi::VaapiDecoder::open().map(|hardware| {
                let open_software: OpenSoftware =
                    Box::new(|| openh264::OpenH264Decoder::open().map(boxed));
                boxed(Fallback::new(boxed(hardware), open_software, |line| {
                    syslog(libc::LOG_NOTICE, "media", line);
                }))
            }),
            Backend::OpenH264 => openh264::OpenH264Decoder::open().map(boxed),
        };
        if let Err(reason) = &opened {
            syslog(
                libc::LOG_NOTICE,
                "media",
                &format!("{} cannot decode H.264: {reason}", backend.name()),
            );
        }
        opened
    });
    match opened {
        Ok((backend, decoder)) => {
            let line = format!("decoding H.264 with {}", backend.name());
            syslog(libc::LOG_NOTICE, "media", &line);
            Some(decoder)
        }
        Err(_) => None,
    }
}

fn boxed(decoder: impl VideoDecoder + 'static) -> Box<dyn VideoDecoder> {
    Box::new(decoder)
}

/// GTK on this thread, which becomes the windows', and the core's services for this computer.
fn prepare() -> Result<Arc<dyn PlatformServices>, String> {
    // The name the desktop matches the app's windows to its launcher and icon by (Wayland's
    // app id, X11's class). The channels keep apart, as their installs do.
    gtk::glib::set_prgname(Some(APP_ID));
    gtk::glib::set_application_name("RDX");
    gtk::init().map_err(|_| NO_GTK.to_owned())?;
    // The icon the package installs under the same name (scripts/release/package_linux_bundle.py).
    gtk::Window::set_default_icon_name(APP_ID);
    rdx_app::platform(Arc::new(SysLog)).map_err(|error| error.to_string())
}

/// The hand-over to the interface, or a terminal's join, served by the channel's one instance. The instance is claimed before
/// GTK starts, so that a launch handed over needs no display, and a claimed launch that
/// cannot open windows fails the terminal's wait at once.
fn run_app(launch: &Launch) -> Result<(), String> {
    let claimed = match claim(launch) {
        Ok(Served::HandedOver) => return Ok(()),
        Ok(Served::Here(claimed)) => claimed,
        Err(error) => return Err(format!("The RDX app could not start ({}).", error.kind())),
    };
    let services = prepare()?;
    app::run(claimed, launch, services)
}

/// What a session of the hand form starts with: its route, and the quality flags as the core
/// reads them.
fn start_options(command: &SessionCommand) -> Result<StartOptions, ArgumentError> {
    let flags = parse_quality_flags(command.quality_arguments.clone())
        .map_err(|_| ArgumentError::Quality)?;
    Ok(StartOptions {
        media_inside_tailscale: command.is_inside_tailscale,
        quality: flags.quality,
        forget_quality: flags.forget_quality,
        audio: true,
        display: command.display,
        app: None,
        // Saved codec preference and `media_inside_tailscale` are merged from `ViewerSettings`
        // in `App::open_with` / `SessionWindow::start` against the opened decoder's capabilities.
        codec: None,
        clipboard_sync_mode: None,
    })
}

/// One session window for a device named by hand, which ends with its window.
fn run_hand_form(command: SessionCommand, options: StartOptions) -> Result<(), String> {
    let services = prepare()?;
    let decoder = open_decoder().ok_or_else(|| rdx_words::app::NO_VIDEO_DECODER.to_owned())?;
    let name = command.target.name().to_owned();
    let (target, display_target) = match command.target {
        TargetArgument::Tailscale(device) => (
            Target::Tailscale {
                device: device.clone(),
            },
            device,
        ),
        // The retry command a card names is for a device, never an address.
        TargetArgument::Lan(address) => (Target::lan(address), String::new()),
    };
    app::run_standalone(services, |app| {
        app.set_content(command.window);
        app.set_prints_stats(command.prints_stats);
        app.open_with(&name, display_target, target, options, decoder)
    })
}
