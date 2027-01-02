//! The Tailscale machines this computer tracks, kept on this computer only.
//!
//! A tailnet can hold many machines that never host. When at least one machine is tracked,
//! `rdx tui` and `rdx list --tracked` ask only the tracked ones for their RDX status and leave
//! the rest alone. Each entry is a stable Tailscale node id with the name the machine had when
//! it was added, so a tracked machine that has left the tailnet can still be listed and
//! removed. The file is a choice of what to look at: it authorizes nothing, and it is never
//! sent to another computer.
use crate::discovery::{safe_text, valid_id};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const FILE_NAME: &str = "tracked-devices.json";
const SCHEMA_VERSION: u8 = 1;
/// Machines tracked at once.
const MAX_ENTRIES: usize = 256;
/// A full file of the longest ids and names is smaller; anything larger is not one this
/// program wrote.
const MAX_BYTES: usize = 512 * 1024;

pub const UNREADABLE: &str =
    "Tracked machines could not be read, so every machine is scanned. Fix or remove tracked-devices.json in the RDX state directory.";
// The CLI only reads the tracked machines; the terminal interface changes them.
pub const UNCHANGED: &str = "Tracked machines could not be read, so nothing was changed. Fix or remove tracked-devices.json in the RDX state directory.";
const TOO_MANY: &str = "Too many machines are tracked. Remove one first.";
const NOT_SAVED: &str = "Tracked machines could not be saved.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    schema_version: u8,
    machines: BTreeMap<String, String>,
}

/// One change to the tracked machines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Add { node: String, name: String },
    Remove { node: String },
}

/// Saved names by Tailscale node id. Empty means nothing is tracked and every machine is
/// scanned.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tracked(BTreeMap<String, String>);

impl Tracked {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, node: &str) -> bool {
        self.0.contains_key(node)
    }

    /// Each tracked node id with its saved name, in id order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        let entries = self.0.iter();
        entries.map(|(node, name)| (node.as_str(), name.as_str()))
    }

    /// Returns whether anything changed. Adding a machine again keeps its saved name up to
    /// date and never counts twice.
    pub fn apply(&mut self, change: &Change) -> Result<bool, &'static str> {
        match change {
            Change::Remove { node } => Ok(self.0.remove(node).is_some()),
            Change::Add { node, name } => {
                if !valid_id(node) {
                    return Err(NOT_SAVED);
                }
                if !self.0.contains_key(node) && self.0.len() >= MAX_ENTRIES {
                    return Err(TOO_MANY);
                }
                let name = safe_text(name);
                Ok(self.0.insert(node.clone(), name.clone()) != Some(name))
            }
        }
    }
}

/// A name is only a label and authorizes nothing, so one holding characters this build
/// leaves out is read cleaned rather than losing what is tracked; the node ids must be valid.
fn parse(bytes: &[u8]) -> Option<Tracked> {
    let saved: Saved = serde_json::from_slice(bytes).ok()?;
    let is_valid = saved.schema_version == SCHEMA_VERSION
        && saved.machines.len() <= MAX_ENTRIES
        && saved.machines.keys().all(|node| valid_id(node));
    let machines = saved.machines.into_iter();
    let cleaned = machines.map(|(node, name)| (node, safe_text(&name)));
    is_valid.then(|| Tracked(cleaned.collect()))
}

/// The tracked machines; none when nothing was saved yet. Reading creates nothing. A file that
/// cannot be read or is not one this program wrote is an error: the caller says so and scans
/// every machine, as it does when nothing is tracked.
pub fn read(dir: &Path) -> Result<Tracked, &'static str> {
    match state_file::read_plain(&dir.join(FILE_NAME), MAX_BYTES) {
        Ok(None) => Ok(Tracked::default()),
        Ok(Some(bytes)) => parse(&bytes).ok_or(UNREADABLE),
        Err(_) => Err(UNREADABLE),
    }
}

fn write(dir: &Path, tracked: &Tracked) -> std::io::Result<()> {
    let saved = Saved {
        schema_version: SCHEMA_VERSION,
        machines: tracked.0.clone(),
    };
    let mut bytes = serde_json::to_vec_pretty(&saved)?;
    bytes.push(b'\n');
    state_file::replace(dir, FILE_NAME, &bytes)
}

/// Makes one change to the saved machines and returns them as saved. An unreadable file is
/// left as it is: writing over it would destroy whatever it holds. A change that changes
/// nothing writes nothing.
pub fn change(dir: &Path, change: &Change) -> Result<Tracked, &'static str> {
    let mut tracked = read(dir).map_err(|_| UNCHANGED)?;
    if tracked.apply(change)? {
        write(dir, &tracked).map_err(|_| NOT_SAVED)?;
    }
    Ok(tracked)
}

pub fn add(dir: &Path, node: &str, name: &str) -> Result<Tracked, &'static str> {
    change(
        dir,
        &Change::Add {
            node: node.to_owned(),
            name: name.to_owned(),
        },
    )
}

pub fn remove(dir: &Path, node: &str) -> Result<Tracked, &'static str> {
    change(
        dir,
        &Change::Remove {
            node: node.to_owned(),
        },
    )
}

pub fn toggle(dir: &Path, node: &str, name: &str) -> Result<(Tracked, bool), &'static str> {
    let current = read(dir).map_err(|_| UNCHANGED)?;
    if current.contains(node) {
        let updated = remove(dir, node)?;
        Ok((updated, false))
    } else {
        let updated = add(dir, node, name)?;
        Ok((updated, true))
    }
}

pub fn state_dir() -> Result<std::path::PathBuf, &'static str> {
    if let Some(path) = std::env::var_os("RDX_STATE_DIR") {
        return Ok(std::path::PathBuf::from(path));
    }
    let home = || std::env::var_os("HOME").map(std::path::PathBuf::from);
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(|p| std::path::PathBuf::from(p).join("rdx"))
            .ok_or("Local application data directory is unavailable.")
    } else if cfg!(target_os = "macos") {
        home()
            .map(|p| p.join("Library/Application Support/rdx"))
            .ok_or("Home directory is unavailable.")
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(|p| std::path::PathBuf::from(p).join("rdx"))
            .or_else(|| home().map(|p| p.join(".local/state/rdx")))
            .ok_or("State directory is unavailable.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    /// A directory of this test's own, removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rdx-tracked-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("could not create test state");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("could not remove owned test state");
        }
    }

    fn add(node: &str, name: &str) -> Change {
        Change::Add {
            node: node.into(),
            name: name.into(),
        }
    }

    fn remove(node: &str) -> Change {
        Change::Remove { node: node.into() }
    }

    fn listed(tracked: &Tracked) -> Vec<(&str, &str)> {
        tracked.iter().collect()
    }

    #[test]
    fn tracked_machines_come_back_and_reading_or_an_idle_change_creates_nothing() {
        let state = TempDir::new();
        assert_eq!(read(&state.0), Ok(Tracked::default()));
        assert_eq!(change(&state.0, &remove("node-a")), Ok(Tracked::default()));
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);

        change(&state.0, &add("node-b", "Studio")).unwrap();
        let saved = change(&state.0, &add("node-a", "Synthetic host")).unwrap();
        assert_eq!(read(&state.0), Ok(saved.clone()));
        let expected = [("node-a", "Synthetic host"), ("node-b", "Studio")];
        assert_eq!(listed(&saved), expected);
        assert!(saved.contains("node-a") && !saved.contains("node-c"));

        let renamed = change(&state.0, &add("node-b", "Den")).unwrap();
        assert_eq!((renamed.len(), renamed.contains("node-b")), (2, true));
        let left = change(&state.0, &remove("node-a")).unwrap();
        assert_eq!(listed(&left), [("node-b", "Den")]);
        let emptied = change(&state.0, &remove("node-b")).unwrap();
        assert!(emptied.is_empty() && read(&state.0).unwrap().is_empty());
        // Only the file itself is left: the temporary one was renamed over it.
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_state_directory_is_created_on_the_first_change() {
        let state = TempDir::new();
        let nested = state.0.join("rdx");
        change(&nested, &add("node-a", "Studio")).unwrap();
        assert!(read(&nested).unwrap().contains("node-a"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let state = TempDir::new();
        change(&state.0, &add("node-a", "Studio")).unwrap();
        let mode = fs::metadata(state.0.join(FILE_NAME)).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_file_this_program_did_not_write_tracks_nothing_and_is_never_replaced() {
        let oversized = format!(
            r#"{{"schema_version":1,"machines":{{"node-a":"{}"}}}}"#,
            "x".repeat(MAX_BYTES)
        );
        let crowded: BTreeMap<String, String> = (0..=MAX_ENTRIES)
            .map(|index| (format!("node-{index}"), "Studio".to_owned()))
            .collect();
        let crowded = serde_json::json!({"schema_version": 1, "machines": crowded});
        let cases = [
            "{not json".to_owned(),
            r#"{"schema_version":2,"machines":{}}"#.to_owned(),
            r#"{"schema_version":1,"machines":{},"extra":1}"#.to_owned(),
            r#"{"schema_version":1,"machines":{"":"empty id"}}"#.to_owned(),
            r#"{"schema_version":1,"machines":{"node a":"spaced id"}}"#.to_owned(),
            crowded.to_string(),
            oversized,
        ];
        for bytes in cases {
            let state = TempDir::new();
            let path = state.0.join(FILE_NAME);
            fs::write(&path, &bytes).unwrap();
            assert_eq!(read(&state.0), Err(UNREADABLE), "{:.60}", bytes);
            let refused = change(&state.0, &add("node-b", "Studio"));
            assert_eq!(refused, Err(UNCHANGED));
            assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
            assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
        }
    }

    /// A saved name is only a label: one that an earlier build kept with characters this
    /// one leaves out is read cleaned, and the machines tracked stay tracked.
    #[test]
    fn a_saved_name_with_characters_left_out_now_is_read_cleaned() {
        let state = TempDir::new();
        let path = state.0.join(FILE_NAME);
        let saved =
            r#"{"schema_version":1,"machines":{"node-a":"Stu\u200bdio","node-b":"a\u001b[31m"}}"#;
        fs::write(&path, saved).unwrap();
        let tracked = read(&state.0).unwrap();
        assert_eq!(
            listed(&tracked),
            [("node-a", "Studio"), ("node-b", "a[31m")]
        );
        let changed = change(&state.0, &remove("node-b")).unwrap();
        assert_eq!(listed(&changed), [("node-a", "Studio")]);
    }

    #[test]
    fn the_number_of_machines_is_bounded_and_a_saved_name_is_cleaned() {
        let mut tracked = Tracked::default();
        for index in 0..MAX_ENTRIES {
            let node = format!("node-{index}");
            assert_eq!(tracked.apply(&add(&node, "Studio")), Ok(true));
        }
        assert_eq!(tracked.apply(&add("one-more", "Studio")), Err(TOO_MANY));
        assert_eq!(tracked.apply(&add("node-0", "Studio")), Ok(false));
        assert_eq!(tracked.apply(&add("node-0", "Den\u{1b}[31m")), Ok(true));
        let state = TempDir::new();
        write(&state.0, &tracked).unwrap();
        let saved = read(&state.0).unwrap();
        assert_eq!(saved, tracked);
        let name = saved.iter().find(|(node, _)| *node == "node-0");
        assert_eq!(name, Some(("node-0", "Den[31m")));
    }

    #[test]
    fn an_invalid_node_id_is_refused_and_never_poisons_the_file() {
        let state = TempDir::new();
        let too_long = "x".repeat(257);
        let mut tracked = Tracked::default();
        for bad in ["", "node a", "node\n1", too_long.as_str()] {
            assert_eq!(
                tracked.apply(&add(bad, "Studio")),
                Err(NOT_SAVED),
                "{bad:?}"
            );
            assert!(tracked.is_empty());
            assert_eq!(
                change(&state.0, &add(bad, "Studio")),
                Err(NOT_SAVED),
                "{bad:?}"
            );
            assert_eq!(read(&state.0), Ok(Tracked::default()), "{bad:?}");
        }
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
    }

    #[test]
    fn toggle_adds_and_removes_tracked_device() {
        let state = TempDir::new();
        let (tracked, now_tracked) = toggle(&state.0, "node-a", "Studio").unwrap();
        assert!(now_tracked);
        assert!(tracked.contains("node-a"));
        let (tracked, now_tracked) = toggle(&state.0, "node-a", "Studio").unwrap();
        assert!(!now_tracked);
        assert!(!tracked.contains("node-a"));
        let added = super::add(&state.0, "node-b", "Den").unwrap();
        assert!(added.contains("node-b"));
        let removed = super::remove(&state.0, "node-b").unwrap();
        assert!(removed.is_empty());
    }
}
