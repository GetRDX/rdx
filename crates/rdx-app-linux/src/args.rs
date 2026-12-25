//! The command line: the hand forms of the macOS and Windows apps, so that one description
//! serves all three, and the CLI's bootstrap.
//!
//! `rdx-app-linux [options] [--inside-tailscale] <device>`, `rdx-app-linux [options] --lan
//! <address>`, `--stats`, `--window <W>x<H>`, `--display <n>`, the quality flags, `--version`,
//! `--help`, and `--rdx-public <socket> <nonce>` (the app started for a terminal's join, which
//! goes to the channel's single instance). No arguments is the home window, which goes to the
//! single instance too: it starts the GPUI interface beside the app, or logs one line where it
//! cannot (`linux::app`).

pub const USAGE: &str = "usage: rdx-app-linux [options] [--inside-tailscale] <device>
       rdx-app-linux [options] --lan <address>
       rdx-app-linux --version

The CLI starts the app with --rdx-public.

  --lan <address>      a host with a saved pairing on this computer
  --inside-tailscale   keep media on Tailscale addresses
  --stats              print the session's numbers once a second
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
/// The places `--display` takes: the host lists at most 16 displays.
const DISPLAY_PLACES: std::ops::RangeInclusive<u8> = 1..=16;
/// The quality flags that take a value. The core reads their values and the order they came
/// in (`parse_quality_flags`); this module only tells them from a target.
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
const BOOTSTRAP_FLAG: &str = "--rdx-public";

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
    /// `--stats`: the session's numbers once a second on standard error.
    pub prints_stats: bool,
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
    /// No arguments: the home window, which the GPUI interface shows.
    Home,
    /// A CLI's bootstrap. Whether the socket and the nonce are well formed is the app
    /// library's to say (`rdx_app::args::launch`).
    Bootstrap,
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
        })
    }
}

/// Reads the arguments after the program's name.
pub fn parse(arguments: &[String]) -> Result<Arguments, ArgumentError> {
    if arguments.is_empty() {
        return Ok(Arguments::Home);
    }
    if arguments.first().map(String::as_str) == Some(BOOTSTRAP_FLAG) {
        return if arguments.len() == 3 {
            Ok(Arguments::Bootstrap)
        } else {
            Err(ArgumentError::Bootstrap)
        };
    }
    let mut device = None;
    let mut lan = None;
    let mut is_inside_tailscale = false;
    let mut prints_stats = false;
    let mut window = None;
    let mut quality_arguments = Vec::new();
    let mut display = None;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--help" | "-h" => return Ok(Arguments::Help),
            "--version" => return Ok(Arguments::Version),
            "--inside-tailscale" => is_inside_tailscale = true,
            "--stats" => prints_stats = true,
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
        prints_stats,
        window,
        quality_arguments,
        display,
    }))
}

/// Digits only and no leading zero, so that `+2` and `02` are no place, as in `rdx join`;
/// whether the host has that many displays is the core's to say.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(words: &[&str]) -> Result<Arguments, ArgumentError> {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        parse(&words)
    }

    fn run(words: &[&str]) -> SessionCommand {
        match arguments(words) {
            Ok(Arguments::Run(command)) => command,
            other => panic!("{words:?} was read as {other:?}"),
        }
    }

    /// The forms the other two apps take read the same here, `--stats` included, which the
    /// latency bench passes to every native viewer.
    #[test]
    fn the_hand_forms_and_the_bootstrap_are_read() {
        let command = run(&[
            "--stats",
            "--inside-tailscale",
            "--window",
            "1280x800",
            "--display",
            "2",
            "studio",
        ]);
        assert_eq!(
            command,
            SessionCommand {
                target: TargetArgument::Tailscale("studio".to_owned()),
                is_inside_tailscale: true,
                prints_stats: true,
                window: Some((1280, 800)),
                quality_arguments: Vec::new(),
                display: Some(2),
            }
        );
        let lan = run(&["--lan", "192.0.2.7", "--window", "480x320"]);
        assert_eq!(lan.target, TargetArgument::Lan("192.0.2.7".to_owned()));
        assert_eq!(lan.target.name(), "192.0.2.7");
        assert!(!lan.prints_stats && !lan.is_inside_tailscale);
        assert_eq!(lan.window, Some((480, 320)));
        assert_eq!(
            run(&["a", "--window", "3840x2160"]).window,
            Some((3840, 2160))
        );
        assert_eq!(run(&["a", "--display", "16"]).display, Some(16));

        assert_eq!(arguments(&[]), Ok(Arguments::Home));
        assert_eq!(arguments(&["--version"]), Ok(Arguments::Version));
        assert_eq!(arguments(&["a", "--help"]), Ok(Arguments::Help));
        assert_eq!(arguments(&["-h"]), Ok(Arguments::Help));
        assert_eq!(
            arguments(&[
                "--rdx-public",
                "/run/user/1000/rdx-development/launch-0.sock",
                "n"
            ]),
            Ok(Arguments::Bootstrap)
        );
        for malformed in [
            &["--rdx-public"][..],
            &["--rdx-public", "s"],
            &["--rdx-public", "s", "n", "extra"],
        ] {
            assert_eq!(
                arguments(malformed),
                Err(ArgumentError::Bootstrap),
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn a_command_line_that_names_no_single_target_or_breaks_a_bound_is_refused() {
        let refused: [(&[&str], ArgumentError); 20] = [
            (&["a", "b"], ArgumentError::Target),
            (&["a", "--lan", "192.0.2.7"], ArgumentError::Target),
            (&["--stats"], ArgumentError::Target),
            (
                &["--lan", "192.0.2.7", "--inside-tailscale"],
                ArgumentError::LanRoute,
            ),
            (&["--lan"], ArgumentError::MissingValue),
            (&["a", "--window"], ArgumentError::MissingValue),
            (&["a", "--scale"], ArgumentError::MissingValue),
            (
                &["--lan", "192.0.2.7", "--lan", "192.0.2.8"],
                ArgumentError::Duplicate,
            ),
            (
                &["a", "--display", "1", "--display", "2"],
                ArgumentError::Duplicate,
            ),
            (&["a", "--fault", "drop_all"], ArgumentError::Unsupported),
            (&["rdx://a"], ArgumentError::Unsupported),
            (&["a", "--rdx-public", "s", "n"], ArgumentError::Unsupported),
            (&["a", "--window", "479x320"], ArgumentError::Window),
            (&["a", "--window", "480x319"], ArgumentError::Window),
            (&["a", "--window", "3841x400"], ArgumentError::Window),
            (&["a", "--window", "640x480x1"], ArgumentError::Window),
            (&["a", "--display", "0"], ArgumentError::Display),
            (&["a", "--display", "02"], ArgumentError::Display),
            (&["a", "--display", "+2"], ArgumentError::Display),
            (&["a", "--display", "17"], ArgumentError::Display),
        ];
        for (words, error) in refused {
            assert_eq!(arguments(words), Err(error), "{words:?}");
        }
    }

    /// The quality flags and their values go to the core in the order they were given,
    /// whatever else stands between them, and none of them is taken for the target.
    #[test]
    fn the_quality_flags_reach_the_core_in_order() {
        let command = run(&[
            "--scale",
            "50",
            "studio",
            "--no-remember",
            "--max-fps",
            "60",
            "--filter",
            "sharp",
        ]);
        assert_eq!(
            command.target,
            TargetArgument::Tailscale("studio".to_owned())
        );
        assert_eq!(
            command.quality_arguments,
            [
                "--scale",
                "50",
                "--no-remember",
                "--max-fps",
                "60",
                "--filter",
                "sharp"
            ]
        );
    }
}
