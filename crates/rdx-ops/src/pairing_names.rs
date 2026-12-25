//! Names for saved LAN pairings, kept on this computer only.
//!
//! A pairing is stored by its peer key, and the id alone says nothing to a person. The names
//! here live in a small private file beside the device history, keyed by pairing id. A name is
//! either one a person typed or an automatic one, given when the pairing was made so that it
//! never shows as an id alone. They are labels: nothing is authorized by one, and they are
//! never sent to another computer. A macOS or Windows host also keeps the name each computer
//! that controls it reported for itself, in a file of the host's own that the lists read
//! beside these (`devices`): it is shown after a typed name and before an automatic one, and
//! nothing here saves or clears it.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
use crate::discovery::safe_text;
use crate::state_file;
use rdx_session::peer_name;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

const FILE_NAME: &str = "pairing-names.json";
const SCHEMA_VERSION: u8 = 1;
/// Longest nickname, counted in characters after trimming. The shared rule enforces it; this
/// is for the interface, which stops typed text at it.
#[cfg(any(test, target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const MAX_NAME_CHARS: usize = peer_name::MAX_CHARS;
/// Names kept at once. Saving drops names of pairings that no longer exist, so this is only
/// reached with that many live pairings.
const MAX_ENTRIES: usize = 256;
/// A full file is far smaller; anything larger is not one this program wrote.
const MAX_BYTES: usize = 64 * 1024;
/// Hex digits of a pairing id, as `rdx devices` prints it.
const ID_LENGTH: usize = 12;

pub const INVALID_NAME: &str =
    "Invalid name. Use 1 to 40 visible characters that do not start with --.";
/// The names this file holds are missing, and only those: a name a computer that controls
/// this one reported for itself is kept by the host and still shown, so the warning speaks of
/// saved names, as `--clear` does. It fits the Pairings tab's edge at the smallest width.
pub const UNREADABLE: &str = "Saved names could not be read, so none are shown.";
const UNCHANGED: &str = "Pairing names could not be read, so nothing was changed. Fix or remove pairing-names.json in the RDX state directory.";
const TOO_MANY: &str = "Too many pairing names are saved. Clear one first.";

/// The nickname as it is saved: trimmed, or the reason it cannot be one. What makes a name is
/// the rule a host also holds a reported name to, so every name the lists show meets it.
pub fn clean(raw: &str) -> Result<String, &'static str> {
    match peer_name::accept(raw.trim()) {
        Some(name) if safe_text(name) == name => Ok(name.to_owned()),
        _ => Err(INVALID_NAME),
    }
}

/// What of typed or pasted text can go into a name being edited: the first line, without the
/// characters a name cannot hold.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn typed(raw: &str) -> impl Iterator<Item = char> + '_ {
    let first_line = raw.split(['\r', '\n']).next().unwrap_or_default();
    first_line.chars().filter(|c| !peer_name::is_hidden(*c))
}

/// An automatic name made of text another computer announced, or None when nothing of it can
/// be a name. The file is refused whole if one saved name is not as `clean` leaves it, so the
/// text is cut to what a name holds before it is saved.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn automatic(raw: &str) -> Option<String> {
    let visible: String = typed(raw.trim()).take(MAX_NAME_CHARS).collect();
    clean(&visible).ok()
}

/// What the automatic name of a computer that paired with this one starts with; the day and
/// time it paired follow where the clock could be read.
pub const TIME_OF_PAIRING: &str = "Viewer paired";

/// Whether `name` is the moment a computer paired with this one, which says nothing of what
/// that computer is called. A name a computer announces in the same words is taken for one
/// once it is saved as automatic: it is then not put in a card's field, and not the name of
/// a host this computer joins.
pub fn is_time_of_pairing(name: &str) -> bool {
    let rest = name.strip_prefix(TIME_OF_PAIRING);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Whether `id` is a whole pairing id as `rdx devices` prints it: twelve lowercase hex digits.
pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == ID_LENGTH
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Who gave a name.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A person typed it, with `rdx devices name` or in the interface.
    #[default]
    Typed,
    /// Given when the pairing was made, from what the other computer announced or from the
    /// time it paired. Nobody chose it.
    Automatic,
}

/// A name as the file holds it. A typed name is the bare text, as in every file written before
/// names had a kind; only an automatic one is written with its kind.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SavedName {
    Typed(String),
    Kinded(KindedName),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KindedName {
    name: String,
    /// Left out by nothing this program writes; a name without one was typed.
    #[serde(default)]
    kind: Kind,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    schema_version: u8,
    names: BTreeMap<String, SavedName>,
}

/// Names by full pairing id, each with who gave it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Names(BTreeMap<String, (String, Kind)>);

impl Names {
    pub fn get(&self, id: &str) -> Option<&str> {
        self.0.get(id).map(|(name, _)| name.as_str())
    }

    pub fn kind(&self, id: &str) -> Option<Kind> {
        self.0.get(id).map(|(_, kind)| *kind)
    }

    /// Whether the name saved for `id` is the time its computer paired with this one, and no
    /// person typed it.
    pub fn is_time_of_pairing(&self, id: &str) -> bool {
        let saved = self.0.get(id);
        saved.is_some_and(|(name, kind)| *kind == Kind::Automatic && is_time_of_pairing(name))
    }

    /// Saves a name a person typed, in place of whatever name the pairing had. `name` must
    /// come from [`clean`].
    pub fn set(&mut self, id: &str, name: &str) -> Result<(), &'static str> {
        self.insert(id, name, Kind::Typed)
    }

    /// Gives an unnamed pairing an automatic name that says nothing of what the computer is
    /// called, such as the time it paired. A pairing that has a name keeps it, typed or not.
    /// Returns whether the name was given. `name` must come from [`clean`].
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn set_automatic(&mut self, id: &str, name: &str) -> Result<bool, &'static str> {
        if self.0.contains_key(id) {
            return Ok(false);
        }
        self.insert(id, name, Kind::Automatic).map(|()| true)
    }

    /// Gives a pairing the name its computer announces. That name replaces an older automatic
    /// one, such as the time the same computer paired the other way round, and never one a
    /// person typed. Returns whether the names changed. `name` must come from [`clean`].
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn set_announced(&mut self, id: &str, name: &str) -> Result<bool, &'static str> {
        match self.0.get(id) {
            Some((_, Kind::Typed)) => Ok(false),
            Some((saved, Kind::Automatic)) if saved == name => Ok(false),
            _ => self.insert(id, name, Kind::Automatic).map(|()| true),
        }
    }

    fn insert(&mut self, id: &str, name: &str, kind: Kind) -> Result<(), &'static str> {
        if !self.0.contains_key(id) && self.0.len() >= MAX_ENTRIES {
            return Err(TOO_MANY);
        }
        self.0.insert(id.to_owned(), (name.to_owned(), kind));
        Ok(())
    }

    /// Returns whether a name was removed.
    pub fn remove(&mut self, id: &str) -> bool {
        self.0.remove(id).is_some()
    }

    /// Drops the names of pairings that are no longer saved. Returns whether any was dropped.
    pub fn keep_only(&mut self, live: &[impl AsRef<str>]) -> bool {
        let before = self.0.len();
        self.0
            .retain(|id, _| live.iter().any(|kept| kept.as_ref() == id));
        self.0.len() != before
    }
}

/// The directory the names are kept in: the RDX state directory, which `RDX_STATE_DIR` replaces.
pub fn dir() -> Result<PathBuf, &'static str> {
    crate::discovery::state_dir()
}

fn parse(bytes: &[u8]) -> Option<Names> {
    let saved: Saved = serde_json::from_slice(bytes).ok()?;
    if saved.schema_version != SCHEMA_VERSION || saved.names.len() > MAX_ENTRIES {
        return None;
    }
    let mut names = BTreeMap::new();
    for (id, saved_name) in saved.names {
        let (name, kind) = match saved_name {
            SavedName::Typed(name) => (name, Kind::Typed),
            SavedName::Kinded(KindedName { name, kind }) => (name, kind),
        };
        let is_valid = valid_id(&id) && clean(&name).as_deref() == Ok(name.as_str());
        if !is_valid {
            return None;
        }
        names.insert(id, (name, kind));
    }
    Some(Names(names))
}

/// The saved names; none when nothing was saved yet. Reading creates nothing. A file that
/// cannot be read or is not one this program wrote is an error the caller turns into a warning.
pub fn read(dir: &Path) -> Result<Names, &'static str> {
    match state_file::read(&dir.join(FILE_NAME), MAX_BYTES) {
        Ok(None) => Ok(Names::default()),
        Ok(Some(bytes)) => parse(&bytes).ok_or(UNREADABLE),
        Err(_) => Err(UNREADABLE),
    }
}

/// The saved names for a change. An unreadable file is left as it is: writing over it would
/// destroy whatever it holds.
fn read_for_change(dir: &Path) -> Result<Names, &'static str> {
    read(dir).map_err(|_| UNCHANGED)
}

/// Replaces the saved names in one step, so a reader never sees half a file and an interrupted
/// save keeps the previous names.
fn write(dir: &Path, names: &Names) -> io::Result<()> {
    let as_saved = |(name, kind): &(String, Kind)| match kind {
        Kind::Typed => SavedName::Typed(name.clone()),
        Kind::Automatic => SavedName::Kinded(KindedName {
            name: name.clone(),
            kind: *kind,
        }),
    };
    let names = names.0.iter();
    let saved = Saved {
        schema_version: SCHEMA_VERSION,
        names: names
            .map(|(id, name)| (id.clone(), as_saved(name)))
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&saved)?;
    bytes.push(b'\n');
    state_file::replace(dir, FILE_NAME, &bytes)
}

/// Held for a whole change. The interface names a new pairing by itself while its command
/// worker may be saving a typed name, and each save replaces the whole file: without this the
/// later save could put back what the earlier one read. It holds back only this process: a
/// change another `rdx` process makes between this one's read and its save is written over.
static CHANGES: Mutex<()> = Mutex::new(());

/// Why a change to the names was not made.
#[derive(Debug)]
pub enum Refused {
    /// The names could not be read, or the change itself was turned down; in words for the
    /// person.
    Reason(&'static str),
    /// The names were changed in memory and could not be saved.
    Save(io::Error),
}

/// Reads the names, lets `change` alter them, and saves them when it says they changed. One
/// change runs at a time in this process, and `change` runs while the names are held, so what
/// it reads then is no older than they are. Changes by two processes at the same moment are
/// not put in order: the later save wins. An unreadable file is left as it is.
pub fn update<T>(
    dir: &Path,
    change: impl FnOnce(&mut Names) -> Result<(T, bool), &'static str>,
) -> Result<T, Refused> {
    let _one_at_a_time = CHANGES.lock().unwrap_or_else(PoisonError::into_inner);
    let mut names = read_for_change(dir).map_err(Refused::Reason)?;
    let (value, has_changed) = change(&mut names).map_err(Refused::Reason)?;
    if has_changed {
        write(dir, &names).map_err(Refused::Save)?;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_file::test_support::TempDir;
    use std::fs;

    const ID: &str = "a1b2c3d4e5f6";
    const OTHER: &str = "0f0f0f0f0f0f";

    #[test]
    fn names_are_trimmed_and_limited_to_forty_visible_characters() {
        assert_eq!(clean("  Studio  ").as_deref(), Ok("Studio"));
        assert_eq!(clean("Büro Mac – 日本").as_deref(), Ok("Büro Mac – 日本"));
        // A variation selector belongs to the character before it, as in an emoji.
        let sunny = "Den \u{2600}\u{fe0f}";
        assert_eq!(clean(sunny).as_deref(), Ok(sunny));
        let longest = "é".repeat(MAX_NAME_CHARS);
        assert_eq!(clean(&longest).as_deref(), Ok(longest.as_str()));
        let invalid = [
            String::new(),
            "   ".into(),
            "é".repeat(MAX_NAME_CHARS + 1),
            "--clear".into(),
            "--anything else".into(),
            "two\nlines".into(),
            "esc\u{1b}[31m".into(),
            "rtl\u{202e}txt".into(),
            "mark\u{200f}".into(),
            "zero\u{200b}width".into(),
            "\u{feff}bom".into(),
            "arabic\u{061c}mark".into(),
            "line\u{2028}break".into(),
            // Characters that draw an empty cell, or nothing, and are not white space.
            "\u{3164}".into(),
            "\u{115f}\u{1160}\u{ffa0}".into(),
            "\u{2800}".into(),
            "filled\u{3164}in".into(),
            "tag\u{e0041}".into(),
            "\u{fe0f}".into(),
            "\u{fe0f} \u{e0100}\u{034f}".into(),
        ];
        for name in invalid {
            assert_eq!(clean(&name), Err(INVALID_NAME), "{name:?}");
        }
    }

    #[test]
    fn a_name_a_host_keeps_for_a_computer_is_one_the_lists_show() {
        // A host keeps a reported name by the shared rule alone. `safe_text` must take no
        // character that rule lets through, or the lists would drop a name the host kept.
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            let name = format!("a{c}a");
            let is_shown = clean(&name).as_deref() == Ok(name.as_str());
            let is_kept = peer_name::accept(&name).is_some();
            assert_eq!(is_shown, is_kept, "U+{:04X}", u32::from(c));
        }
    }

    #[test]
    fn saved_names_come_back_and_reading_creates_nothing() {
        let state = TempDir::new();
        assert_eq!(read(&state.0), Ok(Names::default()));
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);

        let mut names = Names::default();
        names.set(ID, "Studio").unwrap();
        names.set(OTHER, "Büro Mac").unwrap();
        write(&state.0, &names).unwrap();
        assert_eq!(read(&state.0), Ok(names.clone()));

        names.set(ID, "Den").unwrap();
        assert!(names.remove(OTHER) && !names.remove(OTHER));
        write(&state.0, &names).unwrap();
        let again = read(&state.0).unwrap();
        assert_eq!((again.get(ID), again.get(OTHER)), (Some("Den"), None));
        // Only the file itself is left: the temporary one was renamed over it.
        let left: Vec<_> = fs::read_dir(&state.0).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn a_missing_state_directory_is_created_on_the_first_save() {
        let state = TempDir::new();
        let nested = state.0.join("rdx");
        let mut names = Names::default();
        names.set(ID, "Studio").unwrap();
        write(&nested, &names).unwrap();
        assert_eq!(read(&nested).unwrap().get(ID), Some("Studio"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let state = TempDir::new();
        let mut names = Names::default();
        names.set(ID, "Studio").unwrap();
        write(&state.0, &names).unwrap();
        let mode = fs::metadata(state.0.join(FILE_NAME)).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_file_this_program_did_not_write_gives_no_names_and_is_never_replaced() {
        let oversized = format!(
            r#"{{"schema_version":1,"names":{{}},"pad":"{}"}}"#,
            "x".repeat(MAX_BYTES)
        );
        let hostile = format!(r#"{{"schema_version":1,"names":{{"{ID}":"a\u001b[31m"}}}}"#);
        let kinded = |entry: &str| format!(r#"{{"schema_version":1,"names":{{"{ID}":{entry}}}}}"#);
        let long = format!(
            r#"{{"schema_version":1,"names":{{"{ID}":"{}"}}}}"#,
            "x".repeat(MAX_NAME_CHARS + 1)
        );
        let cases = [
            "{not json".to_owned(),
            r#"{"schema_version":2,"names":{}}"#.to_owned(),
            r#"{"schema_version":1,"names":{},"extra":1}"#.to_owned(),
            r#"{"schema_version":1,"names":{"A1B2C3D4E5F6":"upper"}}"#.to_owned(),
            r#"{"schema_version":1,"names":{"a1b2":"short id"}}"#.to_owned(),
            hostile,
            long,
            oversized,
            kinded(r#"{"name":"Studio","kind":"guessed"}"#),
            kinded(r#"{"name":"Studio","kind":"automatic","extra":1}"#),
            kinded(r#"{"name":"--clear","kind":"automatic"}"#),
            kinded(r#"{"kind":"automatic"}"#),
        ];
        for bytes in cases {
            let state = TempDir::new();
            let path = state.0.join(FILE_NAME);
            fs::write(&path, &bytes).unwrap();
            assert_eq!(read(&state.0), Err(UNREADABLE), "{:.60}", bytes);
            assert_eq!(read_for_change(&state.0), Err(UNCHANGED));
            assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_typed_name_is_saved_as_bare_text_and_an_automatic_one_with_its_kind() {
        let state = TempDir::new();
        let mut names = Names::default();
        names.set(ID, "Studio").unwrap();
        assert_eq!(names.set_automatic(OTHER, "Synthetic host"), Ok(true));
        write(&state.0, &names).unwrap();
        let file: serde_json::Value =
            serde_json::from_slice(&fs::read(state.0.join(FILE_NAME)).unwrap()).unwrap();
        // The bare text is what every file written before names had a kind holds.
        assert_eq!(
            file,
            serde_json::json!({
                "schema_version": 1,
                "names": {
                    ID: "Studio",
                    OTHER: {"name": "Synthetic host", "kind": "automatic"},
                },
            })
        );
        let saved = read(&state.0).unwrap();
        assert_eq!(saved, names);
        assert_eq!(
            (
                saved.kind(ID),
                saved.kind(OTHER),
                saved.kind("ffffffffffff")
            ),
            (Some(Kind::Typed), Some(Kind::Automatic), None)
        );
    }

    #[test]
    fn a_saved_name_without_a_kind_was_typed() {
        let state = TempDir::new();
        let bytes = format!(r#"{{"schema_version":1,"names":{{"{ID}":{{"name":"Studio"}}}}}}"#);
        fs::write(state.0.join(FILE_NAME), bytes).unwrap();
        let saved = read(&state.0).unwrap();
        assert_eq!(
            (saved.get(ID), saved.kind(ID)),
            (Some("Studio"), Some(Kind::Typed))
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn only_an_announced_name_replaces_an_automatic_one_and_nothing_but_a_person_a_typed_one() {
        let mut names = Names::default();
        names.set(ID, "Studio").unwrap();
        assert_eq!(names.set_automatic(ID, "Viewer paired"), Ok(false));
        assert_eq!(names.set_announced(ID, "Synthetic host"), Ok(false));
        assert_eq!(names.set_automatic(OTHER, "Viewer paired"), Ok(true));
        assert_eq!(names.set_automatic(OTHER, "Viewer paired later"), Ok(false));
        assert_eq!(
            (names.get(ID), names.get(OTHER)),
            (Some("Studio"), Some("Viewer paired"))
        );
        // The computer is now known by what it announces, and saying it again changes nothing.
        assert_eq!(names.set_announced(OTHER, "Synthetic host"), Ok(true));
        assert_eq!(names.set_announced(OTHER, "Synthetic host"), Ok(false));
        assert_eq!(
            (names.get(OTHER), names.kind(OTHER)),
            (Some("Synthetic host"), Some(Kind::Automatic))
        );
        names.set(OTHER, "Den").unwrap();
        assert_eq!(
            (names.get(OTHER), names.kind(OTHER)),
            (Some("Den"), Some(Kind::Typed))
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn an_announced_name_is_cut_to_what_a_saved_name_holds_or_dropped() {
        let long = "é".repeat(MAX_NAME_CHARS + 20);
        let cases = [
            ("  Synthetic host  ", Some("Synthetic host".to_owned())),
            (
                "Stu\u{1b}[31mdio\u{202e}\u{200b}",
                Some("Stu[31mdio".to_owned()),
            ),
            (long.as_str(), Some("é".repeat(MAX_NAME_CHARS))),
            ("first\nsecond", Some("first".to_owned())),
            ("--clear", None),
            ("\u{200b}\u{feff} ", None),
            ("Stu\u{3164}dio\u{2800}", Some("Studio".to_owned())),
            // Nothing of these would be seen: the pairing stays without a name.
            ("\u{3164}\u{ffa0}", None),
            ("\u{fe0f}", None),
            ("", None),
        ];
        for (announced, expected) in cases {
            let name = automatic(announced);
            assert_eq!(name, expected, "{announced:?}");
            // Whatever is kept must be a name the file is still readable with.
            if let Some(name) = name {
                assert_eq!(clean(&name).as_deref(), Ok(name.as_str()));
            }
        }
    }

    #[test]
    fn changes_made_at_the_same_time_all_land() {
        let state = TempDir::new();
        let id = |index: usize| format!("{index:012x}");
        std::thread::scope(|scope| {
            for index in 0..16 {
                let dir = &state.0;
                scope.spawn(move || {
                    let named = update(dir, |names| {
                        names.set(&id(index), "Studio")?;
                        Ok(((), true))
                    });
                    named.expect("the change was refused");
                });
            }
        });
        let saved = read(&state.0).unwrap();
        assert!((0..16).all(|index| saved.get(&id(index)) == Some("Studio")));
    }

    #[test]
    fn the_number_of_names_is_bounded_and_a_rename_never_counts_twice() {
        let mut names = Names::default();
        let id = |index: usize| format!("{index:012x}");
        for index in 0..MAX_ENTRIES {
            names.set(&id(index), "Studio").unwrap();
        }
        assert_eq!(names.set(&id(MAX_ENTRIES), "One more"), Err(TOO_MANY));
        assert_eq!(names.set(&id(0), "Renamed"), Ok(()));
        let state = TempDir::new();
        write(&state.0, &names).unwrap();
        assert_eq!(read(&state.0), Ok(names));
    }

    #[test]
    fn names_of_pairings_that_are_gone_are_dropped() {
        let mut names = Names::default();
        names.set(ID, "Studio").unwrap();
        names.set(OTHER, "Gone").unwrap();
        assert!(names.keep_only(&[ID, "ffffffffffff"]));
        assert_eq!((names.get(ID), names.get(OTHER)), (Some("Studio"), None));
        assert!(!names.keep_only(&[ID]));
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn typed_text_keeps_its_first_line_without_invisible_characters() {
        let kept: String = typed("Stu\u{1b}[31mdio\u{202e}\u{200b} A\r\nsecond").collect();
        assert_eq!(kept, "Stu[31mdio A");
    }
}
