//! The names the owner gave Tailscale machines on this computer, shown in place of the name
//! Tailscale gives them by the RDX app, `rdx list` and `rdx tui`. Kept on this computer only,
//! by the row's id (`tailscale:<stable node id>`): a name is a label, authorizes nothing, and is never sent anywhere.
//! A saved LAN pairing is named in the pairing store instead (`rdx devices name`).
use crate::discovery::{safe_text, valid_id};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const FILE_NAME: &str = "device-names.json";
const SCHEMA_VERSION: u8 = 1;
const MAX_ENTRIES: usize = 512;
/// The longest name, in characters.
pub const MAX_NAME: usize = 64;
const MAX_BYTES: usize = 512 * 1024;

pub const UNREADABLE: &str = "The names given to devices could not be read, so devices show their own names. Fix or remove device-names.json in the RDX state directory.";
pub const NOT_SAVED: &str = "The name could not be saved.";
pub const BAD_NAME: &str = "A device's name is 1 to 64 characters, and not only spaces.";
const TOO_MANY: &str = "Too many devices are named. Clear the name of one first.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    schema_version: u8,
    names: BTreeMap<String, String>,
}

/// The names given, by row id.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceNames(BTreeMap<String, String>);

impl DeviceNames {
    /// The name given to the machine `node`, if any.
    pub fn of(&self, node: &str) -> Option<&str> {
        self.0.get(node).map(String::as_str)
    }

    /// The name to show for the row `id` whose own name is `own`: the one given here, else
    /// its own.
    pub fn shown<'a>(&'a self, id: &str, own: &'a str) -> &'a str {
        self.of(id).unwrap_or(own)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Whether `id` is the id of a Tailscale machine's row, the only rows named here.
pub fn is_machine_id(id: &str) -> bool {
    id.starts_with("tailscale:") && id.len() > "tailscale:".len() && valid_id(id)
}

/// `name` as it is kept: trimmed and cleaned. None for one that is empty, all spaces or too
/// long.
pub fn cleaned(name: &str) -> Option<String> {
    let name = safe_text(name.trim());
    let length = name.chars().count();
    (1..=MAX_NAME).contains(&length).then_some(name)
}

fn parse(bytes: &[u8]) -> Option<DeviceNames> {
    let saved: Saved = serde_json::from_slice(bytes).ok()?;
    let is_valid = saved.schema_version == SCHEMA_VERSION
        && saved.names.len() <= MAX_ENTRIES
        && saved.names.keys().all(|node| valid_id(node));
    let names = saved.names.into_iter();
    let names = names.filter_map(|(node, name)| Some((node, cleaned(&name)?)));
    is_valid.then(|| DeviceNames(names.collect()))
}

/// The names given; none when nothing was saved. Reading creates nothing.
pub fn read(dir: &Path) -> Result<DeviceNames, &'static str> {
    match state_file::read_plain(&dir.join(FILE_NAME), MAX_BYTES) {
        Ok(None) => Ok(DeviceNames::default()),
        Ok(Some(bytes)) => parse(&bytes).ok_or(UNREADABLE),
        Err(_) => Err(UNREADABLE),
    }
}

/// Gives the machine `node` the name `name`, or clears it with None, and returns the names as
/// saved. An unreadable file is left as it is. A change that changes nothing writes nothing.
pub fn set(dir: &Path, node: &str, name: Option<&str>) -> Result<DeviceNames, &'static str> {
    if !valid_id(node) {
        return Err(NOT_SAVED);
    }
    let mut names = read(dir)?;
    let changed = match name {
        None => names.0.remove(node).is_some(),
        Some(name) => {
            let name = cleaned(name).ok_or(BAD_NAME)?;
            if !names.0.contains_key(node) && names.0.len() >= MAX_ENTRIES {
                return Err(TOO_MANY);
            }
            names.0.insert(node.to_owned(), name.clone()) != Some(name)
        }
    };
    if changed {
        let saved = Saved {
            schema_version: SCHEMA_VERSION,
            names: names.0.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&saved).map_err(|_| NOT_SAVED)?;
        bytes.push(b'\n');
        state_file::replace(dir, FILE_NAME, &bytes).map_err(|_| NOT_SAVED)?;
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_file::test_support::TempDir;
    use std::fs;

    #[test]
    fn a_name_is_given_kept_and_cleared_and_reading_creates_nothing() {
        let state = TempDir::new();
        assert_eq!(read(&state.0), Ok(DeviceNames::default()));
        assert_eq!(set(&state.0, "node-a", None), Ok(DeviceNames::default()));
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);

        let named = set(&state.0, "node-a", Some("  Studio Mac  ")).unwrap();
        assert_eq!(named.of("node-a"), Some("Studio Mac"));
        assert_eq!(read(&state.0), Ok(named));
        let cleared = set(&state.0, "node-a", None).unwrap();
        assert!(cleared.of("node-a").is_none() && read(&state.0).unwrap().is_empty());
    }

    #[test]
    fn an_empty_or_long_name_and_a_bad_id_are_refused() {
        let state = TempDir::new();
        assert_eq!(set(&state.0, "node-a", Some("   ")), Err(BAD_NAME));
        assert_eq!(
            set(&state.0, "node-a", Some(&"x".repeat(MAX_NAME + 1))),
            Err(BAD_NAME)
        );
        assert!(set(&state.0, "node-a", Some(&"x".repeat(MAX_NAME))).is_ok());
        assert_eq!(set(&state.0, "node a", Some("Studio")), Err(NOT_SAVED));
        assert!(is_machine_id("tailscale:nABC123") && !is_machine_id("tailscale:"));
        assert!(!is_machine_id("lan:a1b2") && !is_machine_id("tailscale:n a"));
        assert_eq!(
            cleaned("Stu\u{1b}[31mdio")
                .as_deref()
                .map(|name| name.contains('\u{1b}')),
            Some(false)
        );
    }

    #[test]
    fn a_file_this_program_did_not_write_names_nothing_and_is_never_replaced() {
        for bytes in [
            "{not json",
            r#"{"schema_version":2,"names":{}}"#,
            r#"{"schema_version":1,"names":{"node a":"spaced id"}}"#,
        ] {
            let state = TempDir::new();
            let path = state.0.join(FILE_NAME);
            fs::write(&path, bytes).unwrap();
            assert_eq!(read(&state.0), Err(UNREADABLE));
            assert_eq!(set(&state.0, "node-b", Some("Studio")), Err(UNREADABLE));
            assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        }
    }
}
