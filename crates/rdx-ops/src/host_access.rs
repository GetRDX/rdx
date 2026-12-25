//! `rdx host access`: who this computer's host lets in over Tailscale.
//!
//! A host lets in a device of its owner that holds the Tailscale capability toward it, which
//! the owner grants in the Tailscale admin console, and no other device. This command shows
//! the rule and which devices hold the grant, and prints the lines that grant the devices
//! the owner names. It decides nothing and saves nothing: nothing on this computer stands in
//! for the grant, and the host asks its own Tailscale for itself.
//!
//! The list of refused devices and the running host belong to the installed RDX. A run that
//! `RDX_STATE_DIR` isolates reads neither: what they hold is this owner's real devices.
// The bridge's answer; `running_host` is asked only on these platforms.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod app;
#[cfg(test)]
mod printed_tests;
pub mod rule;
pub mod snippet;
pub mod view;
pub mod wait;

use crate::discovery::{
    self, safe_text,
    tailnet::{self, Tailnet},
    Unread,
};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use app::for_app;
use rdx_session::access;
use rule::{Running, Standing};
use snippet::{Refusal, Snippet, Source};
use std::io::Write;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::Duration;

/// Longest device name `snippet` takes: the longest DNS name.
const MAX_DEVICE: usize = 253;
const USAGE: &str = "Run rdx host access to see who may connect over Tailscale, or rdx host access snippet <device> for the lines to add in the Tailscale admin console.";
const ISOLATED_VIEW: &str = "The running host and the devices that tried to reach this host are not read while RDX_STATE_DIR is set.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Show,
    /// Which devices the lines can name, with what to run for each. Nothing that grants.
    SnippetDevices,
    /// The lines for the policy file, with this as the source of their grant, then a wait
    /// until the running host lets the named device in. It only reads (`wait`).
    Snippet(Source),
    /// `--wait <device>`: the lines that grant that one device, then a wait.
    Wait(String),
}

/// The words after `rdx host access`. No word saves anything: the Tailscale admin console
/// is the only place access is given. After `snippet` each word names one device, and the
/// lines for every device are made for `--all` alone, never for a name that was left out.
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Show),
        ["snippet"] => Ok(Command::SnippetDevices),
        ["--wait", name] => device(name).map(Command::Wait),
        ["snippet", "--all"] => Ok(Command::Snippet(Source::Everyone)),
        ["snippet", names @ ..] => {
            let devices: Result<Vec<String>, _> = names.iter().map(|name| device(name)).collect();
            devices.map(|devices| Command::Snippet(Source::Devices(devices)))
        }
        _ => Err(USAGE),
    }
}

/// A device's name as typed: plain text of a length a name can have, and no option. A name
/// of nothing but blanks is none: every device's name begins with it, so it would stand for
/// the only other device there is.
fn device(name: &str) -> Result<String, &'static str> {
    let is_text = !name.trim().is_empty() && safe_text(name) == name;
    let is_name = is_text && !name.starts_with('-') && name.chars().count() <= MAX_DEVICE;
    is_name.then(|| name.to_owned()).ok_or(USAGE)
}

pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
    let is_isolated = discovery::state_dir_override().is_some();
    let lines = match command {
        Command::Show => show(is_isolated),
        Command::SnippetDevices => {
            let tailnet = read_tailnet().map_err(|unread| unread.to_string())?;
            snippet::offer(&tailnet.peers)
        }
        Command::Snippet(source) => {
            let read = read_snippet(&source).map_err(|refusal| refusal.in_terminal())?;
            snippet_lines(&read)
        }
        Command::Wait(name) => return wait::run(&name, output),
    };
    let written = lines.iter().try_for_each(|line| writeln!(output, "{line}"));
    written.map_err(|_| crate::OUTPUT_ERROR.to_string())
}

/// What the local Tailscale lists, read through the program the host on this computer
/// asks. Where RDX asks none nothing is read, also not through another program: lines made
/// of what another one says could name another device than that host is.
fn read_tailnet() -> Result<Tailnet, Unread> {
    Ok(tailnet::read()?.tailnet)
}

/// The rule, then the devices. An isolated run shows only what the local Tailscale says.
fn show(is_isolated: bool) -> Vec<String> {
    let (mut lines, host_lookup) = if is_isolated {
        (vec![ISOLATED_VIEW.to_owned()], None)
    } else {
        // One read of the host, for the rule and for what its report says of its lookup.
        let running = running_host();
        let (standing, report) = Standing::read_with_report(&running);
        (rule::lines(standing), rule::host_lookup(&running, &report))
    };
    lines.push(String::new());
    let view = view::load(!is_isolated);
    lines.extend(view::table(&view, host_lookup.as_ref()));
    lines
}

/// The lines that grant access toward this computer to `source`, from one read of the
/// local Tailscale.
pub fn read_snippet(source: &Source) -> Result<Snippet, Refusal> {
    let tailnet = read_tailnet().map_err(|unread| Refusal::Plain(unread.to_string()))?;
    Snippet::of(&tailnet.this, &tailnet.peers, source)
}

/// The snippet as the command prints it: what the lines are and, where they are for named
/// devices, which ones, then the lines, and the notes.
fn snippet_lines(read: &Snippet) -> Vec<String> {
    let mut lines = vec![snippet::INTRO.to_owned()];
    lines.extend(read.source_line());
    lines.push(String::new());
    lines.extend(read.json.iter().cloned());
    lines.push(String::new());
    lines.extend(read.notes().into_iter().map(str::to_owned));
    lines
}

/// The line a host start prints under its Tailscale join line, for the host that answered
/// with `instance`. It waits as `Standing::read` does.
pub fn banner(instance: &str) -> &'static str {
    let standing = Standing::read(&Running::Instance(instance.to_owned()));
    rule::banner(standing)
}

/// The same line for a start that cannot wait, because the thread that prints it also keeps
/// the host alive: None while the host that answered with `instance` may still be saving its
/// report, where `owed_for` is how long the line has been due. It is then asked for again.
// Only a Windows start prints from the thread that renews the lease. A macOS start renews it
// on a thread of its own and waits here, and a Linux start prints no such line.
#[cfg_attr(
    not(all(target_os = "windows", feature = "windows-host-catalog")),
    allow(dead_code)
)]
pub fn banner_unwaited(instance: &str, owed_for: std::time::Duration) -> Option<&'static str> {
    let running = Running::Instance(instance.to_owned());
    let standing = Standing::settled(&running, &access::report(), owed_for)?;
    Some(rule::banner(standing))
}

/// Asks the control socket whether a host runs, and for its hosting instance.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn running_host() -> Running {
    use rdx_control::{connect_host, read_socket, write, Message};
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    const READ_LIMIT: Duration = Duration::from_secs(2);
    let mut stream = match connect_host() {
        Ok(stream) => stream,
        Err(error) if matches!(error.kind(), NotFound | ConnectionRefused) => return Running::No,
        Err(_) => return Running::Unreadable,
    };
    let asked = write(&mut stream, Message::Inspect {});
    match asked.and_then(|()| read_socket(&mut stream, READ_LIMIT)) {
        Ok(Message::HostState { instance, .. }) => Running::Instance(instance),
        _ => Running::Unreadable,
    }
}

/// Asks the control pipe whether a host runs in this Windows session, and for its hosting
/// instance. A host serves one client at a time, so one that is busy with others is asked
/// once more. One that is busy still is a host that could not be read, never no host: the
/// rule must not be stated as that of a host that was not asked.
#[cfg(target_os = "windows")]
pub fn running_host() -> Running {
    use rdx_control::WindowsHostClient;
    const READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
    let found = WindowsHostClient::find().or_else(|error| match error.kind() {
        std::io::ErrorKind::TimedOut => WindowsHostClient::find(),
        _ => Err(error),
    });
    let mut client = match found {
        Ok(Some(client)) => client,
        Ok(None) => return Running::No,
        Err(_) => return Running::Unreadable,
    };
    match client.inspect(READ_LIMIT) {
        Ok(observed) => Running::Instance(observed.instance.as_str().to_owned()),
        Err(_) => Running::Unreadable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No word after `host access` saves a rule: the grant is the only way in, so the words
    /// that once let in every device are no command. After `snippet` each word is one
    /// device, and only `--all`, by itself, stands for every device.
    #[test]
    fn the_words_after_host_access_show_the_rule_or_ask_for_a_snippet_and_save_nothing() {
        let devices = |names: &[&str]| {
            let names = names.iter().map(ToString::to_string).collect();
            Ok(Command::Snippet(Source::Devices(names)))
        };
        for (words, expected) in [
            (vec![], Ok(Command::Show)),
            (vec!["all"], Err(USAGE)),
            (vec!["granted"], Err(USAGE)),
            (vec!["snippet"], Ok(Command::SnippetDevices)),
            (
                vec!["snippet", "--all"],
                Ok(Command::Snippet(Source::Everyone)),
            ),
            (vec!["snippet", "Studio"], devices(&["Studio"])),
            (
                vec!["snippet", "Synthetic host", "studio"],
                devices(&["Synthetic host", "studio"]),
            ),
            (vec!["snippet", "--all", "Studio"], Err(USAGE)),
            (vec!["snippet", "Studio", "--all"], Err(USAGE)),
            (vec!["snippet", "--json"], Err(USAGE)),
            (vec!["snippet", "a\u{1b}b"], Err(USAGE)),
            // No name at all would stand for every device, and so for the only one.
            (vec!["snippet", ""], Err(USAGE)),
            (vec!["snippet", "Studio", " "], Err(USAGE)),
            (vec!["on"], Err(USAGE)),
            (vec!["--wait"], Err(USAGE)),
            (vec!["--wait", "Studio"], Ok(Command::Wait("Studio".into()))),
            (
                vec!["--wait", "Synthetic host"],
                Ok(Command::Wait("Synthetic host".into())),
            ),
            // One device, named, and never an option or nothing: the lines for every device
            // are made for `snippet --all` alone.
            (vec!["--wait", "--all"], Err(USAGE)),
            (vec!["--wait", ""], Err(USAGE)),
            (vec!["--wait", "Studio", "Den"], Err(USAGE)),
            (vec!["snippet", "--wait", "Studio"], Err(USAGE)),
            (vec!["--json"], Err(USAGE)),
        ] {
            assert_eq!(parse(&words), expected, "{words:?}");
        }
    }
}
