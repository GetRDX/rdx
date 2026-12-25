//! The settings of this computer's `rdx` itself, as the Settings card of `rdx tui` and
//! `rdx mcp on|off` save them: the interface's colour theme, whether the interface updates
//! itself as it opens, and whether `rdx mcp` lets an agent operate hosts (agent control).
//!
//! They live in `cli-settings.json` in the folder of `rdx mcp`'s allowlist and action log:
//! the installed channel's folder beside the LAN store, or the folder `RDX_STATE_DIR` names
//! while that isolates a run. The file is small, readable by its owner alone and replaced in
//! one step (`rdx_devices::state_file`). Only a plain file is read: a link or anything else in
//! its place cannot be read. A save holds `cli-settings.lock` beside it while it reads the file
//! again and replaces it with its one field changed, so what another surface saved, also at
//! the same moment, stays.
//!
//! A field that is not saved has its default: the night theme, the update at launch on and
//! agent control on, so agents that worked before the switch existed go on working. A file
//! that cannot be read, including one with a field set to `null`, takes the narrower meaning
//! of every switch: no update at launch and no agent control. A save over such a file writes exactly that, with its one field changed.
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The file's name in the settings folder.
pub const FILE_NAME: &str = "cli-settings.json";
/// The lock a save holds, beside the file.
const LOCK_NAME: &str = "cli-settings.lock";
/// More than any file this program writes; a larger one is not its own.
const MAX_BYTES: usize = 4096;

/// What is saved. A missing field has its default (the module's note).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_update_at_launch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_control: Option<bool>,
}

impl Saved {
    /// What a save over a file that cannot be read starts from: every switch at its
    /// narrower meaning, which is what the file was read as.
    fn narrowest() -> Self {
        Self {
            theme: None,
            auto_update_at_launch: Some(false),
            agent_control: Some(false),
        }
    }
}

/// A switch as it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    On,
    Off,
    /// The file cannot be read, which counts as off.
    Unreadable,
}

impl Switch {
    /// Whether the switch lets the thing it guards happen: only a switch read as on does.
    pub fn is_on(self) -> bool {
        self == Self::On
    }

    fn of(read: &Read, field: impl FnOnce(&Saved) -> Option<bool>) -> Self {
        match read {
            Read::Saved(saved) => match field(saved) {
                Some(false) => Self::Off,
                Some(true) | None => Self::On,
            },
            Read::Unreadable(_) => Self::Unreadable,
        }
    }
}

/// The file as one read found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    /// What is saved; all defaults where there is no file.
    Saved(Saved),
    /// Why the file cannot be read.
    Unreadable(String),
}

impl Read {
    /// The theme's name as saved, if one is. Whether it names a theme is the interface's to
    /// judge.
    pub fn theme(&self) -> Option<&str> {
        match self {
            Self::Saved(saved) => saved.theme.as_deref(),
            Self::Unreadable(_) => None,
        }
    }

    /// Whether the interface updates itself as it opens, in a build that can.
    pub fn auto_update_at_launch(&self) -> Switch {
        Switch::of(self, |saved| saved.auto_update_at_launch)
    }

    /// Whether `rdx mcp` serves an agent.
    pub fn agent_control(&self) -> Switch {
        Switch::of(self, |saved| saved.agent_control)
    }

    /// What the file holds once `change` is saved over this: a file that cannot be read is
    /// written as what it was read as, every switch off, with the one field changed.
    pub fn with(&self, change: &Change) -> Self {
        Self::Saved(self.written(change))
    }

    fn written(&self, change: &Change) -> Saved {
        let mut saved = match self {
            Self::Saved(saved) => saved.clone(),
            Self::Unreadable(_) => Saved::narrowest(),
        };
        change.apply(&mut saved);
        saved
    }
}

/// One field to save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Theme(String),
    AutoUpdateAtLaunch(bool),
    AgentControl(bool),
}

impl Change {
    fn apply(&self, saved: &mut Saved) {
        match self {
            Self::Theme(name) => saved.theme = Some(name.clone()),
            Self::AutoUpdateAtLaunch(is_on) => saved.auto_update_at_launch = Some(*is_on),
            Self::AgentControl(is_on) => saved.agent_control = Some(*is_on),
        }
    }
}

/// The settings folder: the one `RDX_STATE_DIR` names while it isolates a run, else the
/// installed channel's folder. It may not exist yet; a save makes it.
pub fn folder() -> Result<PathBuf, String> {
    match crate::discovery::state_dir_override() {
        Some(dir) => Ok(dir),
        None => crate::viewer_settings_cmd::installed_root()
            .map_err(|error| format!("RDX's folder could not be found: {error}.")),
    }
}

/// The settings saved in `dir`. Reading creates nothing.
pub fn read(dir: &Path) -> Read {
    let path = dir.join(FILE_NAME);
    match rdx_devices::state_file::read_plain(&path, MAX_BYTES) {
        Ok(None) => Read::Saved(Saved::default()),
        Ok(Some(bytes)) => match parse(&bytes) {
            Ok(saved) => Read::Saved(saved),
            Err(error) => Read::Unreadable(format!("{} is not RDX's: {error}", path.display())),
        },
        Err(error) => Read::Unreadable(format!("{} cannot be read: {error}", path.display())),
    }
}

/// Only an object, and no field set to `null`: serde takes a struct from an array too, so
/// `[]` would read as every default, and `null` as a field that is not saved.
fn parse(bytes: &[u8]) -> Result<Saved, String> {
    let object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if let Some((name, _)) = object.iter().find(|(_, value)| value.is_null()) {
        return Err(format!("{name} is null"));
    }
    serde_json::from_value(serde_json::Value::Object(object)).map_err(|error| error.to_string())
}

/// Saves `change` in `dir` over what the file holds now, and returns what was written.
pub fn save(dir: &Path, change: &Change) -> io::Result<Read> {
    rdx_devices::state_file::create_private_dir(dir)?;
    let _lock = lock(dir)?;
    let saved = read(dir).written(change);
    let mut bytes = serde_json::to_vec_pretty(&saved).map_err(io::Error::other)?;
    bytes.push(b'\n');
    rdx_devices::state_file::replace(dir, FILE_NAME, &bytes)?;
    Ok(Read::Saved(saved))
}

/// Waits for, and holds until the file is dropped, the settings lock in `dir`, which every
/// save of this and any other process takes. A link where the lock should be is refused.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn lock(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(LOCK_NAME))?;
    loop {
        // SAFETY: the descriptor is the open file's own and outlives the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The same with `LockFileEx`, which waits for the lock.
#[cfg(windows)]
fn lock(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_NAME))?;
    // SAFETY: a zeroed OVERLAPPED asks for the lock from offset 0; the handle is the open
    // file's own and outlives the call.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_file::test_support::TempDir;
    use std::fs;

    fn write(dir: &TempDir, text: &str) {
        fs::write(dir.0.join(FILE_NAME), text).unwrap();
    }

    /// Nothing saved is every default: agents go on working and the update at launch runs
    /// where the build has it.
    #[test]
    fn a_folder_without_the_file_reads_as_every_default() {
        let dir = TempDir::new();
        let read = read(&dir.0);
        assert_eq!(read.theme(), None);
        assert_eq!(read.auto_update_at_launch(), Switch::On);
        assert_eq!(read.agent_control(), Switch::On);
        assert!(!dir.0.join(FILE_NAME).exists(), "reading made the file");
    }

    /// A file that cannot be read takes the narrower meaning of both switches, also where
    /// it is valid JSON of another shape, or a switch is not a boolean.
    #[test]
    fn a_file_that_cannot_be_read_turns_both_switches_off() {
        let dir = TempDir::new();
        for text in [
            "{not json",
            "[]",
            "null",
            r#"{"agent_control": "yes"}"#,
            r#"{"auto_update_at_launch": 1}"#,
            r#"{"agent_control": null}"#,
            r#"{"theme": null, "agent_control": true}"#,
        ] {
            write(&dir, text);
            let read = read(&dir.0);
            assert!(matches!(read, Read::Unreadable(_)), "{text}: {read:?}");
            assert_eq!(read.agent_control(), Switch::Unreadable, "{text}");
            assert!(!read.agent_control().is_on(), "{text}");
            assert!(!read.auto_update_at_launch().is_on(), "{text}");
        }
        write(&dir, &" ".repeat(MAX_BYTES + 1));
        assert_eq!(read(&dir.0).agent_control(), Switch::Unreadable);
    }

    /// A save changes its one field of the file as it is at that moment: what another
    /// surface saved since stays.
    #[test]
    fn a_save_keeps_every_other_field_as_the_file_has_it_now() {
        let dir = TempDir::new();
        save(&dir.0, &Change::AgentControl(false)).unwrap();
        // `rdx mcp off` in another terminal, then a theme from the interface.
        write(
            &dir,
            r#"{"agent_control": false, "auto_update_at_launch": false}"#,
        );
        let written = save(&dir.0, &Change::Theme("day".into())).unwrap();
        assert_eq!(written, read(&dir.0));
        let read = read(&dir.0);
        assert_eq!(read.theme(), Some("day"));
        assert_eq!(read.agent_control(), Switch::Off);
        assert_eq!(read.auto_update_at_launch(), Switch::Off);
        save(&dir.0, &Change::AgentControl(true)).unwrap();
        assert_eq!(self::read(&dir.0).agent_control(), Switch::On);
        assert_eq!(self::read(&dir.0).theme(), Some("day"));
    }

    /// A save over a file that cannot be read writes what it was read as: a theme saved
    /// then does not turn agent control back on.
    #[test]
    fn a_save_over_an_unreadable_file_keeps_its_switches_off() {
        let dir = TempDir::new();
        write(&dir, "{not json");
        save(&dir.0, &Change::Theme("terminal".into())).unwrap();
        let read = read(&dir.0);
        assert_eq!(read.theme(), Some("terminal"));
        assert_eq!(read.agent_control(), Switch::Off);
        assert_eq!(read.auto_update_at_launch(), Switch::Off);
    }

    /// Only a plain file is read: a link, even to a file that turns agent control on, and a
    /// FIFO, which would hold the read until a writer came, read as a file that cannot be
    /// read.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_link_or_a_fifo_in_the_place_of_the_file_turns_both_switches_off() {
        let dir = TempDir::new();
        let elsewhere = dir.0.join("elsewhere.json");
        fs::write(&elsewhere, r#"{"agent_control": true}"#).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.0.join(FILE_NAME)).unwrap();
        assert_eq!(read(&dir.0).agent_control(), Switch::Unreadable);
        fs::remove_file(dir.0.join(FILE_NAME)).unwrap();
        let path =
            std::ffi::CString::new(dir.0.join(FILE_NAME).into_os_string().into_encoded_bytes())
                .unwrap();
        // SAFETY: the path is a valid C string that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert_eq!(read(&dir.0).auto_update_at_launch(), Switch::Unreadable);
    }

    /// Saves made at once each keep what the others saved: a save reads and replaces the file
    /// while it holds the settings lock, so no change is lost and no save fails.
    #[test]
    fn saves_made_at_once_lose_no_change() {
        let dir = TempDir::new();
        let changes: [fn(usize) -> Change; 3] = [
            |round| Change::Theme(format!("round {round}")),
            |round| Change::AutoUpdateAtLaunch(round % 2 == 0),
            |round| Change::AgentControl(round % 2 == 0),
        ];
        std::thread::scope(|scope| {
            for change in changes {
                let dir = &dir.0;
                scope.spawn(move || {
                    for round in 0..=50 {
                        save(dir, &change(round)).unwrap();
                    }
                });
            }
        });
        // Round 50 is the last of each, and each was saved over the others.
        let read = read(&dir.0);
        assert_eq!(read.theme(), Some("round 50"));
        assert_eq!(read.auto_update_at_launch(), Switch::On);
        assert_eq!(read.agent_control(), Switch::On);
    }

    /// The file is the owner's alone, as every small state file is.
    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        save(&dir.0, &Change::AutoUpdateAtLaunch(false)).unwrap();
        let mode = fs::metadata(dir.0.join(FILE_NAME)).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
}
