//! The command line: the hand forms of the macOS app, so that one description serves both,
//! and the two launches of the app itself.
//!
//! `rdx-app-windows [--inside-tailscale] <device>`, `rdx-app-windows --lan <address>`,
//! `--window <W>x<H>`, `--display <n>`, the quality flags, `--version`, `--help`. No arguments is
//! the app, which hands its home window to the interface, and the CLI's bootstrap
//! (`--rdx-public <socket> <nonce>`) is the app started for a terminal's join, and
//! `--rdx-guest <link>` is the app started by the `rdx` scheme for a guest link: all three go
//! to the app's single instance, as does `--rdx-quit`, with which `rdx update` asks the
//! running app of this build to quit.

pub const USAGE: &str = "usage: rdx-app-windows
       rdx-app-windows [options] [--inside-tailscale] <device>
       rdx-app-windows [options] --lan <address>
       rdx-app-windows --version

  --lan <address>      a host with a saved pairing on this computer
  --inside-tailscale   keep media on Tailscale addresses
  --window <W>x<H>     content size in points, 480-3840 by 320-2160
  --display <n>        start on the host's n-th display, 1-16 (1 is its main display)
  --quality auto|manual        --scale <10-100>         percent of the host's native long edge
  --priority <0-4>             --max-fps <5-240>        --max-bitrate <Mbps>
  --preset sharp-text|smooth-motion|low-bandwidth
  --filter auto|bilinear|sharp   (no effect in this shell)
  --no-remember        do not save the quality settings for this host";

/// The content sizes `--window` takes, in points.
const WINDOW_WIDTHS: std::ops::RangeInclusive<u32> = 480..=3840;
const WINDOW_HEIGHTS: std::ops::RangeInclusive<u32> = 320..=2160;

/// The quality flags that take a value. The core reads their values and the order they came
/// in (`parse_quality_flags`); this module only tells them from a target. `--filter` is one
/// of them although this shell's presenter has no filter, so that a script drives the hand
/// form of both shells with one set of flags.
const QUALITY_FLAGS: [&str; 7] = [
    "--quality",
    "--scale",
    "--priority",
    "--max-fps",
    "--max-bitrate",
    "--preset",
    "--filter",
];
const NO_REMEMBER: &str = "--no-remember";
/// What `rdx update` starts an older app with to ask the running app of that build to quit.
const QUIT_FLAG: &str = "--rdx-quit";
/// What the `rdx` scheme starts the app with, before the link it was opened for.
pub const GUEST_FLAG: &str = "--rdx-guest";
/// What a guest link's launch starts the app with where none runs: no link, which it hands
/// over the single instance's pipe once the app serves.
pub const GUEST_PENDING_FLAG: &str = "--rdx-guest-pending";
/// The places `--display` takes: the host lists at most 16 displays.
const DISPLAY_PLACES: std::ops::RangeInclusive<u8> = 1..=16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetArgument {
    Tailscale(String),
    Lan(String),
}

impl TargetArgument {
    /// The name the window shows for the host: what the person typed.
    pub fn name(&self) -> &str {
        match self {
            Self::Tailscale(name) | Self::Lan(name) => name,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCommand {
    pub target: TargetArgument,
    pub is_inside_tailscale: bool,
    /// The content size in points, when one was asked for.
    pub window: Option<(u32, u32)>,
    /// The quality flags and their values, in the order they were given, for the core to
    /// read: whether a value is in its range is the core's to say.
    pub quality_arguments: Vec<String>,
    /// `--display`: the place in the host's first list of displays, 1 being its main one.
    pub display: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arguments {
    Run(SessionCommand),
    Help,
    Version,
    RegisterScheme,
    /// No arguments: the app, which hands its home window to the interface.
    App,
    /// A CLI's bootstrap. Whether the socket and the nonce are well formed is the app's
    /// to say ([`rdx_app::args::launch`]).
    Bootstrap,
    /// `--rdx-quit`, from `rdx update`: ask the running app of this build to quit
    /// ([`rdx_app::instance::ask_to_quit`]). It opens nothing.
    Quit,
    /// `--rdx-guest <link>`, from the `rdx` scheme: hand that guest link to the running app,
    /// started where none runs. The link is the app's to read ([`rdx_app::args::launch`]),
    /// and then the core's.
    Guest,
    /// `--rdx-guest-pending`, from a guest link's launch that found no app running: become
    /// the app without starting the interface, for the link that launch hands over
    /// ([`rdx_app::args::Launch::GuestPending`]). It carries no link.
    GuestPending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgumentError {
    Target,
    MissingValue,
    Duplicate,
    Unsupported,
    Window,
    Display,
    /// A quality flag the core refused: a value out of its range, or a flag given twice.
    Quality,
    LanRoute,
    Bootstrap,
    Guest,
}

impl std::fmt::Display for ArgumentError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Target => "Name exactly one target.",
            Self::MissingValue => "An option needs a value.",
            Self::Duplicate => "An option was given twice.",
            Self::Unsupported => "Unsupported argument.",
            Self::Window => "--window takes 480-3840 by 320-2160 points as <width>x<height>.",
            Self::Display => "--display takes a number from 1 to 16.",
            Self::Quality => "A quality option has a value out of its range, or was given twice.",
            Self::LanRoute => "--inside-tailscale cannot be used with --lan.",
            Self::Bootstrap => "--rdx-public takes a socket and nonce.",
            Self::Guest => "--rdx-guest takes one link and nothing else.",
        })
    }
}

/// Reads the arguments after the program's name.
pub fn parse(arguments: &[String]) -> Result<Arguments, ArgumentError> {
    if arguments.is_empty() {
        return Ok(Arguments::App);
    }
    if arguments.first().map(String::as_str) == Some("--rdx-register-scheme") {
        return if arguments.len() == 1 {
            Ok(Arguments::RegisterScheme)
        } else {
            Err(ArgumentError::Unsupported)
        };
    }
    if arguments.first().map(String::as_str) == Some(QUIT_FLAG) {
        return if arguments.len() == 1 {
            Ok(Arguments::Quit)
        } else {
            Err(ArgumentError::Unsupported)
        };
    }
    if arguments.first().map(String::as_str) == Some(GUEST_PENDING_FLAG) {
        return if arguments.len() == 1 {
            Ok(Arguments::GuestPending)
        } else {
            Err(ArgumentError::Unsupported)
        };
    }
    if arguments.first().map(String::as_str) == Some(GUEST_FLAG) {
        return if arguments.len() == 2 {
            Ok(Arguments::Guest)
        } else {
            Err(ArgumentError::Guest)
        };
    }
    if arguments.first().map(String::as_str) == Some("--rdx-public") {
        return if arguments.len() == 3 {
            Ok(Arguments::Bootstrap)
        } else {
            Err(ArgumentError::Bootstrap)
        };
    }
    let mut device = None;
    let mut lan = None;
    let mut is_inside_tailscale = false;
    let mut window = None;
    let mut quality_arguments = Vec::new();
    let mut display = None;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--help" | "-h" => return Ok(Arguments::Help),
            "--version" => return Ok(Arguments::Version),
            "--inside-tailscale" => is_inside_tailscale = true,
            "--lan" => {
                let value = rest.next().ok_or(ArgumentError::MissingValue)?;
                if lan.replace(value.clone()).is_some() {
                    return Err(ArgumentError::Duplicate);
                }
            }
            "--window" => {
                let value = rest.next().ok_or(ArgumentError::MissingValue)?;
                if window.replace(window_size(value)?).is_some() {
                    return Err(ArgumentError::Duplicate);
                }
            }
            "--display" => {
                let value = rest.next().ok_or(ArgumentError::MissingValue)?;
                if display.replace(display_place(value)?).is_some() {
                    return Err(ArgumentError::Duplicate);
                }
            }
            flag if QUALITY_FLAGS.contains(&flag) => {
                let value = rest.next().ok_or(ArgumentError::MissingValue)?;
                quality_arguments.push(flag.to_owned());
                quality_arguments.push(value.clone());
            }
            NO_REMEMBER => quality_arguments.push(NO_REMEMBER.to_owned()),
            other if other.starts_with('-') || other.contains("://") => {
                return Err(ArgumentError::Unsupported);
            }
            other => {
                if device.replace(other.to_owned()).is_some() {
                    return Err(ArgumentError::Target);
                }
            }
        }
    }
    let target = match (device, lan) {
        (Some(name), None) => TargetArgument::Tailscale(name),
        (None, Some(_)) if is_inside_tailscale => return Err(ArgumentError::LanRoute),
        (None, Some(address)) => TargetArgument::Lan(address),
        (Some(_), Some(_)) | (None, None) => return Err(ArgumentError::Target),
    };
    Ok(Arguments::Run(SessionCommand {
        target,
        is_inside_tailscale,
        window,
        quality_arguments,
        display,
    }))
}

/// Digits only and no leading zero, so that `+2` and `02` are no place, as in `rdx join`;
/// whether the host has that many displays is the
/// core's to say.
fn display_place(value: &str) -> Result<u8, ArgumentError> {
    if value.starts_with('0') || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ArgumentError::Display);
    }
    match value.parse::<u8>() {
        Ok(place) if DISPLAY_PLACES.contains(&place) => Ok(place),
        _ => Err(ArgumentError::Display),
    }
}

fn window_size(value: &str) -> Result<(u32, u32), ArgumentError> {
    let mut edges = value.split('x');
    let (Some(width), Some(height), None) = (edges.next(), edges.next(), edges.next()) else {
        return Err(ArgumentError::Window);
    };
    match (width.parse::<u32>(), height.parse::<u32>()) {
        (Ok(width), Ok(height))
            if WINDOW_WIDTHS.contains(&width) && WINDOW_HEIGHTS.contains(&height) =>
        {
            Ok((width, height))
        }
        _ => Err(ArgumentError::Window),
    }
}
