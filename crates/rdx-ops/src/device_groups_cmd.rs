//! `rdx devices groups [show|hide <group>]`: which groups of the device list `rdx tui` and the
//! RDX app show, read or saved from the terminal. The interface's `/groups` runs these same
//! commands.
//!
//! The choice lives in `device-groups.json` in the installed channel's folder, beside the
//! viewer settings, where the app keeps it (`rdx_devices::device_groups`, its one reader and
//! writer). A save reads the file again and changes one group, so what the app saved for
//! another group meanwhile stays. Hiding a group only takes its rows out of view: nothing is
//! forgotten or asked by it. A run that `RDX_STATE_DIR` isolates neither reads nor changes it.
use rdx_devices::device_groups::{self, Hidden};
use rdx_devices::rows::Group;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "Run rdx devices groups to see which groups of the device list are shown, or rdx devices groups show|hide local|tailscale|not-responding|offline.";

const ISOLATED: &str = "The device list's groups belong to the installed RDX, so they are not read or changed while RDX_STATE_DIR is set.";

const NO_FOLDER: &str = "The device list's groups could not be saved: RDX has no folder on this computer yet. The first pairing makes it.";

/// The words after `rdx devices groups`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Show,
    /// A group hidden (true) or shown again.
    Set(Group, bool),
}

pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    let group = |word: &str| Group::from_word(word).ok_or(USAGE);
    match words {
        [] => Ok(Command::Show),
        ["hide", word] => group(word).map(|group| Command::Set(group, true)),
        ["show", word] => group(word).map(|group| Command::Set(group, false)),
        _ => Err(USAGE),
    }
}

fn shown_line(hidden: Hidden) -> String {
    let said: Vec<String> = Group::ALL
        .into_iter()
        .map(|group| {
            let state = if hidden.is_hidden(group) {
                "hidden"
            } else {
                "shown"
            };
            format!("{} {state}", group.title())
        })
        .collect();
    format!("Device list groups: {}.", said.join(", "))
}

fn saved_line(group: Group, hidden: bool) -> String {
    let state = if hidden { "hidden" } else { "shown" };
    format!(
        "Saved: the {} group is {state} in the device list of rdx tui and the RDX app.",
        group.title()
    )
}

fn answer(root: &Path, command: Command) -> Result<String, String> {
    match command {
        Command::Show => Ok(shown_line(device_groups::load(root))),
        Command::Set(group, hidden) => {
            device_groups::set(root, group, hidden).map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => NO_FOLDER.to_owned(),
                _ => format!("The device list's groups could not be saved: {error}."),
            })?;
            Ok(saved_line(group, hidden))
        }
    }
}

fn run_in(
    is_isolated: bool,
    root: impl FnOnce() -> io::Result<PathBuf>,
    command: Command,
    output: &mut impl Write,
) -> Result<(), String> {
    if is_isolated {
        return Err(ISOLATED.into());
    }
    let root =
        root().map_err(|error| format!("The device list's groups could not be found: {error}."))?;
    let line = answer(&root, command)?;
    writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
}

pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    run_in(
        is_isolated,
        crate::viewer_settings_cmd::installed_root,
        command,
        output,
    )
}

/// What the interface draws by: the hidden groups as saved, or none where they are not read.
pub fn read() -> Hidden {
    if crate::discovery::state_dir_override().is_some() {
        return Hidden::NONE;
    }
    crate::viewer_settings_cmd::installed_root()
        .map(|root| device_groups::load(&root))
        .unwrap_or(Hidden::NONE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn said(root: &Path, is_isolated: bool, words: &[&str]) -> Result<String, String> {
        let command = parse(words).map_err(str::to_owned)?;
        let mut output = Vec::new();
        run_in(is_isolated, || Ok(root.to_owned()), command, &mut output)?;
        Ok(String::from_utf8(output).unwrap())
    }

    /// What `hide` saves is what the app's list and the interface read, and `show` brings
    /// the group back; an isolated run neither reads nor writes the installed file.
    #[test]
    fn hide_saves_what_the_list_reads_and_an_isolated_run_touches_nothing() {
        let root = std::env::temp_dir().join(format!("rdx-groups-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let saved = said(&root, false, &["hide", "not-responding"]).unwrap();
        assert_eq!(saved.trim_end(), saved_line(Group::NotResponding, true));
        assert!(device_groups::load(&root).is_hidden(Group::NotResponding));
        let shown = said(&root, false, &[]).unwrap();
        assert_eq!(
            shown.trim_end(),
            "Device list groups: Local shown, Tailscale shown, RDX not responding hidden, Offline shown."
        );
        said(&root, false, &["show", "not-responding"]).unwrap();
        assert_eq!(device_groups::load(&root), Hidden::NONE);
        let refused = said(&root, true, &["hide", "offline"]).unwrap_err();
        assert_eq!(refused, ISOLATED);
        assert_eq!(device_groups::load(&root), Hidden::NONE);
        assert_eq!(parse(&["hide", "nearby"]), Err(USAGE));
        assert_eq!(parse(&["hide"]), Err(USAGE));
        fs::remove_dir_all(&root).unwrap();
    }
}
