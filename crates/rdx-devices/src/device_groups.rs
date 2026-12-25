//! Which groups of the device list are hidden, `device-groups.json`: one small file beside the
//! viewer settings that `rdx devices groups`, `rdx tui` and the app read and write here.
//!
//! The file is one JSON object of schema 1: `{"schema_version":1,"hidden":["offline"]}`, each
//! word a group's [`Group::word`]. A word this version does not know is passed over, so that a
//! later version can add a group. Hiding a group only takes its rows out of view: nothing is
//! forgotten, asked or let in by it, and the list says how many rows each hidden group holds.
//!
//! A missing file, and one that cannot be read, hide nothing: the wider view is the one that
//! keeps nothing out of a person's sight. The root is handed in as a whole path from the top;
//! a save makes no folder.

use crate::rows::Group;
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

/// The file's name under the root.
pub const FILE_NAME: &str = "device-groups.json";
const SCHEMA_VERSION: u32 = 1;
/// A few dozen bytes are written; anything much larger is not this file.
const MAX_BYTES: usize = 1024;

/// The groups that are hidden, one switch per group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hidden([bool; Group::COUNT]);

impl Hidden {
    pub const NONE: Hidden = Hidden([false; Group::COUNT]);

    pub fn is_hidden(self, group: Group) -> bool {
        self.0[group.index()]
    }

    /// The same with `group` hidden or shown.
    pub fn with(mut self, group: Group, hidden: bool) -> Hidden {
        self.0[group.index()] = hidden;
        self
    }

    /// The hidden groups, in the list's order.
    pub fn groups(self) -> impl Iterator<Item = Group> {
        Group::ALL
            .into_iter()
            .filter(move |group| self.is_hidden(*group))
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    schema_version: u32,
    hidden: Vec<String>,
}

fn parse(bytes: &[u8]) -> Option<Hidden> {
    let saved: Saved = serde_json::from_slice(bytes).ok()?;
    (saved.schema_version == SCHEMA_VERSION).then(|| {
        let words = saved
            .hidden
            .iter()
            .filter_map(|word| Group::from_word(word));
        words.fold(Hidden::NONE, |hidden, group| hidden.with(group, true))
    })
}

/// The hidden groups saved under `root`. Nothing is hidden where nothing is saved, where the
/// file cannot be read and where the root is not a whole path from the top.
pub fn load(root: &Path) -> Hidden {
    if !root.is_absolute() {
        return Hidden::NONE;
    }
    match state_file::read_plain(&root.join(FILE_NAME), MAX_BYTES) {
        Ok(Some(bytes)) => parse(&bytes).unwrap_or(Hidden::NONE),
        Ok(None) | Err(_) => Hidden::NONE,
    }
}

/// Saves `hidden` under `root`, replacing the file in one step. A root that is not a whole
/// path from the top is refused, and one that is not there is not made.
pub fn save(root: &Path, hidden: Hidden) -> io::Result<()> {
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !root.is_dir() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let saved = Saved {
        schema_version: SCHEMA_VERSION,
        hidden: hidden
            .groups()
            .map(|group| group.word().to_owned())
            .collect(),
    };
    let mut bytes = serde_json::to_vec(&saved)?;
    bytes.push(b'\n');
    state_file::replace(root, FILE_NAME, &bytes)
}

/// Reads the file again, changes one group and saves it, so that a change another front made
/// to another group meanwhile stays. Gives what was saved.
pub fn set(root: &Path, group: Group, hidden: bool) -> io::Result<Hidden> {
    let changed = load(root).with(group, hidden);
    save(root, changed)?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_file::test_support::TempDir;
    use std::fs;

    fn root() -> TempDir {
        TempDir::new()
    }

    /// The bytes are the contract the app and `rdx tui` read, so they are written out here.
    #[test]
    fn what_is_saved_for_one_group_is_read_back_and_a_change_keeps_the_others() {
        let root = root();
        assert_eq!(load(&root.0), Hidden::NONE, "nothing saved hides nothing");
        set(&root.0, Group::Offline, true).unwrap();
        let bytes = fs::read_to_string(root.0.join(FILE_NAME)).unwrap();
        assert_eq!(bytes, "{\"schema_version\":1,\"hidden\":[\"offline\"]}\n");
        set(&root.0, Group::NotResponding, true).unwrap();
        let read = load(&root.0);
        assert!(read.is_hidden(Group::Offline) && read.is_hidden(Group::NotResponding));
        assert!(!read.is_hidden(Group::Local) && !read.is_hidden(Group::Tailscale));
        set(&root.0, Group::Offline, false).unwrap();
        let shown: Vec<Group> = load(&root.0).groups().collect();
        assert_eq!(shown, [Group::NotResponding]);
    }

    /// A damaged file, another schema and a word a later version wrote never hide a group
    /// this version knows by mistake, and a relative root is neither read nor written.
    #[test]
    fn a_file_that_cannot_be_read_hides_nothing_and_an_unknown_word_is_passed_over() {
        let root = root();
        let file = root.0.join(FILE_NAME);
        fs::write(&file, "not json").unwrap();
        assert_eq!(load(&root.0), Hidden::NONE);
        fs::write(&file, r#"{"schema_version":2,"hidden":["local"]}"#).unwrap();
        assert_eq!(load(&root.0), Hidden::NONE);
        fs::write(
            &file,
            r#"{"schema_version":1,"hidden":["later","tailscale"]}"#,
        )
        .unwrap();
        assert_eq!(load(&root.0), Hidden::NONE.with(Group::Tailscale, true));
        let relative = Path::new("relative");
        assert_eq!(load(relative), Hidden::NONE);
        let refused = save(relative, Hidden::NONE).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        let missing = save(&root.0.join("missing"), Hidden::NONE).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }
}
