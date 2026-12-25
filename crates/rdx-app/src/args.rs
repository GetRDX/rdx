//! What a launch of the app asks for, by its arguments: the home window, a CLI's bootstrap,
//! or a guest link. Nothing else reaches the single instance through its arguments, and a
//! bare URL never does (an argument that is a URL is refused here, as before).
//!
//! A guest link comes as `--rdx-guest <link>`, the command line the Windows shell registers
//! for the `rdx` scheme; the link is held in memory that is wiped, and its `Debug` never
//! shows it. On Windows that command line is readable by this account's other processes
//! while the launched one runs, which the scheme cannot avoid. The macOS shell refuses this
//! launch: there the system hands a URL to the running app by Apple Event, never through
//! argv. Step 1's hand forms (`<device>`, `--lan <address>`) are the shell's own, never
//! handed to a running instance.

use std::fmt;
use std::io;
use zeroize::Zeroizing;

/// What a launch asks for, by its arguments.
#[derive(Clone, PartialEq, Eq)]
pub enum Launch {
    /// No arguments: the home window (the interface's), raised if it is open.
    Home,
    /// `--rdx-public <socket> <nonce>` from the CLI: answer the bootstrap on that socket
    /// with that nonce. It opens no home window.
    Bootstrap(Bootstrap),
    /// `--rdx-guest <link>`: the link a guest was sent, as the Windows shell's URL scheme
    /// starts the app with it. The shell reads it with the core and opens a guest window
    /// for it; the home window does not open.
    Guest(Zeroizing<String>),
    /// `--rdx-guest-pending`: what a guest link's launch starts the app with where none runs
    /// ([`crate::instance::hand_over`]). It carries no link: the app becomes the instance
    /// without the home window and waits for the link that launch hands over, and ends as an
    /// app with no window does where none came within the bound. Where an app runs already
    /// it has nothing to hand over, and ends.
    GuestPending,
}

/// A CLI's bootstrap: where the CLI listens for the answer, and the nonce that proves the
/// answer is to its own launch. The nonce leaves this process only in that answer.
#[derive(Clone, PartialEq, Eq)]
pub struct Bootstrap {
    /// The CLI's socket (macOS and Linux: `launch-<16 hex>.sock` in the channel's runtime
    /// directory) or pipe (Windows:
    /// `\\.\pipe\rdx-<channel>-<account SID>-s<session>-launch-<16 hex>`).
    pub socket: String,
    pub nonce: Zeroizing<String>,
}

impl fmt::Debug for Launch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Home => formatter.write_str("Home"),
            Self::Bootstrap(bootstrap) => {
                formatter.debug_tuple("Bootstrap").field(bootstrap).finish()
            }
            Self::Guest(_) => formatter.write_str("Guest(<redacted>)"),
            Self::GuestPending => formatter.write_str("GuestPending"),
        }
    }
}

impl fmt::Debug for Bootstrap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Bootstrap")
            .field("socket", &self.socket)
            .field("nonce", &"<redacted>")
            .finish()
    }
}

/// The flag of a CLI's bootstrap launch.
const BOOTSTRAP_FLAG: &str = "--rdx-public";
/// The flag of a launch for a guest link.
const GUEST_FLAG: &str = "--rdx-guest";
/// The flag of the app a guest link's launch starts where none runs; it carries no link.
pub const GUEST_PENDING_FLAG: &str = "--rdx-guest-pending";
/// The longest guest link: the core reads none longer (`rdx-guest`'s `MOST`), so a launch
/// for a longer text carries none, and the single instance's request stays within its frame.
pub const MAX_GUEST_LINK: usize = 512;

/// Reads the arguments after the program's name: none is [`Launch::Home`], exactly
/// `--rdx-public <socket> <nonce>` is a bootstrap, and exactly `--rdx-guest <link>` is a
/// guest link, whatever the link says (the core reads it). Every other command line is refused,
/// a socket that is not a CLI's bootstrap endpoint included. Where the socket is, against
/// this account's runtime directory, is checked when the bootstrap is answered.
pub fn launch(arguments: &[String]) -> io::Result<Launch> {
    match arguments {
        [] => Ok(Launch::Home),
        [flag] if flag == GUEST_PENDING_FLAG => Ok(Launch::GuestPending),
        [flag, socket, nonce] if flag == BOOTSTRAP_FLAG => {
            if !is_bootstrap_endpoint(socket) || !rdx_control::valid_nonce(nonce) {
                return Err(refused());
            }
            Ok(Launch::Bootstrap(Bootstrap {
                socket: socket.clone(),
                nonce: Zeroizing::new(nonce.clone()),
            }))
        }
        [flag, link] if flag == GUEST_FLAG => {
            let link = if link.len() > MAX_GUEST_LINK {
                String::new()
            } else {
                link.clone()
            };
            Ok(Launch::Guest(Zeroizing::new(link)))
        }
        _ => Err(refused()),
    }
}

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unsupported app launch")
}

/// Whether `name` ends in the 16 lowercase hex digits that name a CLI's bootstrap.
fn is_launch_suffix(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A CLI's bootstrap socket by its form: an absolute path whose file is
/// `launch-<16 hex>.sock` (`rdx_control::Bootstrap`).
#[cfg(unix)]
fn is_bootstrap_endpoint(socket: &str) -> bool {
    let path = std::path::Path::new(socket);
    let name = path.file_name().and_then(|name| name.to_str());
    let suffix = name.and_then(|name| name.strip_prefix("launch-"));
    let suffix = suffix.and_then(|name| name.strip_suffix(".sock"));
    // A Unix socket's address holds at most 104 bytes on macOS.
    path.is_absolute() && socket.len() <= 100 && suffix.is_some_and(is_launch_suffix)
}

/// A CLI's bootstrap pipe by its form:
/// `\\.\pipe\rdx-<channel>-<account SID>-s<session>-launch-<16 hex>` of this account and
/// session (`rdx_control::bootstrap_pipe_prefix`). Where that prefix cannot be read, no pipe
/// is one.
#[cfg(windows)]
fn is_bootstrap_endpoint(socket: &str) -> bool {
    rdx_control::bootstrap_pipe_prefix()
        .is_ok_and(|prefix| socket.strip_prefix(&prefix).is_some_and(is_launch_suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[cfg(unix)]
    fn socket() -> String {
        "/tmp/rdx-501-development/launch-0123456789abcdef.sock".to_owned()
    }
    #[cfg(windows)]
    fn socket() -> String {
        format!(
            "{}0123456789abcdef",
            rdx_control::bootstrap_pipe_prefix().unwrap()
        )
    }

    /// Endpoints of nearly a bootstrap's form that are no CLI's bootstrap of this channel
    /// and this account (on Windows, also of this session).
    #[cfg(unix)]
    fn elsewhere() -> Vec<String> {
        [
            "launch-0123456789abcdef.sock",
            "/tmp/rdx-501-development/launch-0123456789ABCDEF.sock",
            "/tmp/rdx-501-development/host.sock",
            "/tmp/rdx-501-development/launch-0123456789abcde.sock",
        ]
        .map(str::to_owned)
        .to_vec()
    }
    #[cfg(windows)]
    fn elsewhere() -> Vec<String> {
        let prefix = rdx_control::bootstrap_pipe_prefix().unwrap();
        let session = prefix.strip_suffix("launch-").unwrap();
        let channel = format!("rdx-{}-", rdx_control::CHANNEL);
        let other_channel = if rdx_control::CHANNEL == "release" {
            "rdx-development-"
        } else {
            "rdx-release-"
        };
        vec![
            // The machine-wide name of earlier builds, which any account may serve.
            format!(r"\\.\pipe\{channel}launch-0123456789abcdef"),
            format!("{session}viewer-owner"),
            format!("{prefix}0123456789ABCDEF"),
            format!("{prefix}0123456789abcde"),
            format!("{prefix}0123456789abcdef").replacen(&channel, other_channel, 1),
        ]
    }

    /// The launch forms a CLI and a person make are read, and every other command line is
    /// refused, so nothing but a bootstrap, the home window or a guest link (below) reaches a
    /// running instance.
    #[test]
    fn only_the_home_window_and_a_clis_bootstrap_are_launches() {
        let socket = socket();
        let socket = socket.as_str();
        assert_eq!(launch(&[]).unwrap(), Launch::Home);
        let read = launch(&arguments(&["--rdx-public", socket, NONCE])).unwrap();
        let Launch::Bootstrap(bootstrap) = read else {
            panic!("a bootstrap was read as {read:?}");
        };
        assert_eq!(bootstrap.socket, socket);
        assert_eq!(bootstrap.nonce.as_str(), NONCE);
        assert!(!format!("{bootstrap:?}").contains(NONCE));

        let short_nonce = &NONCE[1..];
        let upper_nonce = NONCE.to_uppercase();
        let mut refused = vec![
            arguments(&["--rdx-public"]),
            arguments(&["--rdx-public", socket]),
            arguments(&["--rdx-public", socket, short_nonce]),
            arguments(&["--rdx-public", socket, &upper_nonce]),
            arguments(&["--rdx-public", socket, NONCE, "--rdx-public"]),
            arguments(&["public-host", socket, NONCE]),
            arguments(&["Office Mac"]),
            arguments(&["--lan", "192.0.2.1"]),
            arguments(&["rdx://join"]),
            arguments(&[""]),
        ];
        for other in elsewhere() {
            refused.push(arguments(&["--rdx-public", &other, NONCE]));
        }
        for command in refused {
            let error = launch(&command).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{command:?}");
        }
    }

    /// `--rdx-guest <link>` is a launch for that one link, held as it came and never shown
    /// in a launch's `Debug`; the flag with no link or with anything beside it is no launch,
    /// and a link alone is refused as before. A text longer than any guest link is read as
    /// the empty text, which the core refuses as it refuses that text.
    #[test]
    fn a_guest_link_launch_holds_exactly_one_link_and_never_shows_it() {
        let link = "rdx://guest/relay.example/g/0123456789abcdef#secret-of-the-link";
        let read = launch(&arguments(&["--rdx-guest", link])).unwrap();
        assert!(
            !format!("{read:?}").contains("secret-of-the-link"),
            "{read:?}"
        );
        let Launch::Guest(held) = read else {
            panic!("a guest link was read as {read:?}");
        };
        assert_eq!(held.as_str(), link);

        let long = format!("{link}{}", "x".repeat(MAX_GUEST_LINK));
        let Launch::Guest(held) = launch(&arguments(&["--rdx-guest", &long])).unwrap() else {
            panic!("a long text was not a guest launch");
        };
        assert_eq!(held.as_str(), "");

        for command in [
            arguments(&["--rdx-guest"]),
            arguments(&["--rdx-guest", link, link]),
            arguments(&["--rdx-guest", link, "--rdx-guest"]),
            arguments(&[link]),
            arguments(&[link, "--rdx-guest"]),
        ] {
            let error = launch(&command).unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidInput,
                "{}",
                command.len()
            );
        }
    }

    /// `--rdx-guest-pending`, which a guest link's launch starts the app with where none
    /// runs, is a launch of its own, carrying nothing; with anything beside it, a link
    /// above all, it is no launch.
    #[test]
    fn a_pending_guest_launch_is_the_flag_alone() {
        let read = launch(&arguments(&["--rdx-guest-pending"]));
        assert!(matches!(read, Ok(Launch::GuestPending)), "{read:?}");
        let link = "rdx://guest/relay.example/g/0123456789abcdef#secret-of-the-link";
        for command in [
            arguments(&["--rdx-guest-pending", link]),
            arguments(&["--rdx-guest-pending", "--rdx-guest-pending"]),
            arguments(&["--rdx-guest", "--rdx-guest-pending", link]),
        ] {
            let error = launch(&command).unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidInput,
                "{}",
                command.len()
            );
        }
    }

    /// The endpoint a CLI listens on for the app's answer is read as a launch: on macOS and
    /// Linux a socket in the account's runtime directory, whose path is as long as the
    /// account's temporary folder makes it, and on Windows a pipe of this account and
    /// session.
    #[test]
    fn a_clis_real_bootstrap_endpoint_is_a_launch() {
        let bootstrap = rdx_control::Bootstrap::new().unwrap();
        #[cfg(unix)]
        let endpoint = bootstrap.path.to_str().unwrap();
        #[cfg(windows)]
        let endpoint = bootstrap.path.as_str();
        let read = launch(&arguments(&["--rdx-public", endpoint, &bootstrap.nonce]));
        assert!(matches!(read, Ok(Launch::Bootstrap(_))), "{read:?}");
    }
}
