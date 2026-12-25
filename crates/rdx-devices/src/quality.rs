//! The viewer's remembered quality settings, `viewer-quality.json`
//! (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`, "Persistence"): one file
//! beside `viewer-settings.json` in the channel's folder, with this one reader and writer,
//! which the app's sessions and `rdx quality` share.
//!
//! The file holds schema 1: a `default` entry (mode, priority, `reduce_audio`) that replaces
//! the built-in default for a host with no entry, and at most [`MAX_HOSTS`] host entries, the
//! oldest dropped, each with its settings and whether notices are off for it. A host is named
//! by its [`HostKey`] alone: the file, the key and every log line hold no host name, device
//! name or address. A missing or unreadable entry means the defaults and is not rewritten
//! until a setting changes. While `RDX_STATE_DIR` is set the callers keep nothing, and no
//! test writes the installed file.
//!
//! The key ([`host_key`]) was declared by unit q0. An entry is a JSON object under `hosts`
//! (oldest first) with the key in lowercase hex and the settings as plain fields; one that
//! cannot be read, or holds a value outside its range, is dropped alone. A file of another
//! schema, or not JSON, is the defaults as a whole. The root is handed in as a whole path,
//! and a save makes no folder.

use crate::state_file;
use rdx_session::PeerIdentity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::Path;

/// The file's name under the root.
pub const FILE_NAME: &str = "viewer-quality.json";
/// The file's schema version.
pub const SCHEMA_VERSION: u32 = 1;
/// Host entries kept; a new one beyond these drops the oldest.
pub const MAX_HOSTS: usize = 64;

/// What the key is made from: the first 16 bytes of SHA-256 of this, a kind byte and the
/// identity's bytes.
const KEY_DOMAIN: &[u8] = b"rdx-viewer-quality/1";
const KIND_NODE: u8 = 1;
const KIND_LAN_KEY: u8 = 2;

/// The host's verified identity, as the key is made from it: its Tailscale node id, or the
/// 44-byte SPKI of its pinned LAN key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Identity<'a> {
    Node(&'a str),
    LanKey(&'a [u8; 44]),
}

/// The identity a session's host proved (`rdx_session::Session::peer_identity`).
impl<'a> From<&'a PeerIdentity> for Identity<'a> {
    fn from(identity: &'a PeerIdentity) -> Self {
        match identity {
            PeerIdentity::Tailscale(node) => Self::Node(node.as_str()),
            PeerIdentity::Lan(key) => Self::LanKey(key.as_bytes()),
        }
    }
}

/// A host's key in the file. It says nothing of the host by itself, and is never printed:
/// its `Debug` form holds none of its bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostKey([u8; 16]);

impl HostKey {
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The key as the file and `rdx quality` write it: 32 lowercase hex digits.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The key written by [`HostKey::to_hex`]; anything else is None.
    pub fn from_hex(text: &str) -> Option<Self> {
        let is_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if text.len() != 32 || !text.bytes().all(is_hex) {
            return None;
        }
        let mut key = [0; 16];
        for (byte, pair) in key.iter_mut().zip(text.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(Self(key))
    }
}

impl fmt::Debug for HostKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("HostKey(..)")
    }
}

/// The key of the host with this identity.
pub fn host_key(identity: Identity<'_>) -> HostKey {
    let (kind, bytes) = match identity {
        Identity::Node(node) => (KIND_NODE, node.as_bytes()),
        Identity::LanKey(key) => (KIND_LAN_KEY, key.as_slice()),
    };
    let digest = Sha256::new()
        .chain_update(KEY_DOMAIN)
        .chain_update([kind])
        .chain_update(bytes)
        .finalize();
    let mut key = [0; 16];
    key.copy_from_slice(&digest[..16]);
    HostKey(key)
}

/// Who chooses the size: the policy (auto) or the person (manual).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Manual,
}

/// The viewer's scaling filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    Auto,
    Bilinear,
    Sharp,
}

/// The settings remembered for one host ("Controls").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostSettings {
    pub mode: Mode,
    /// 1 to 1000, of the host display's native long edge.
    pub scale_permille: u16,
    /// 0 (performance) to 4 (quality).
    pub priority: u8,
    /// 0 for none, or 5 to 240.
    pub max_fps: u8,
    /// 0 for none, or at least 500.
    pub max_bitrate_kbps: u32,
    pub reduce_audio: bool,
    pub filter: Filter,
}

/// One host's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostEntry {
    pub key: HostKey,
    pub settings: HostSettings,
    /// "Don't show again for this host": the poor-connection notice is off for it.
    pub notices_off: bool,
}

/// The `default` entry: what a host with no entry starts with, in place of the built-in
/// default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultEntry {
    pub mode: Mode,
    pub priority: u8,
    pub reduce_audio: bool,
}

/// The whole file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QualityFile {
    pub default: Option<DefaultEntry>,
    /// Least recently set first, at most [`MAX_HOSTS`]; change it through [`QualityFile::set`].
    pub hosts: Vec<HostEntry>,
    /// The file exists and could not be read: this is the defaults standing in for it, and
    /// [`save`] will not replace it.
    unreadable: bool,
}

impl QualityFile {
    /// What a file that exists and cannot be read means: the defaults, which a [`save`]
    /// refuses to write over it (only [`reset`] does), so that a file of a newer version, or
    /// one a person damaged, is never lost to an edit made on the defaults it read as.
    pub fn unreadable() -> Self {
        Self {
            unreadable: true,
            ..Self::default()
        }
    }

    pub fn is_unreadable(&self) -> bool {
        self.unreadable
    }

    /// The entry of the host with this key.
    pub fn get(&self, key: &HostKey) -> Option<&HostEntry> {
        self.hosts.iter().find(|entry| entry.key == *key)
    }

    /// Sets the host's entry as the most recently set, so that past [`MAX_HOSTS`] the host
    /// dropped is the one set longest ago.
    pub fn set(&mut self, entry: HostEntry) {
        self.hosts.retain(|held| held.key != entry.key);
        self.hosts.push(entry);
        let surplus = self.hosts.len().saturating_sub(MAX_HOSTS);
        self.hosts.drain(..surplus);
    }
}

/// A quality file is a few kilobytes (64 hosts of about 250 bytes); anything larger is not
/// one this program wrote.
const MAX_BYTES: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedMode {
    Auto,
    Manual,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedFilter {
    Auto,
    Bilinear,
    Sharp,
}

#[derive(Serialize, Deserialize)]
struct SavedDefault {
    mode: SavedMode,
    priority: u8,
    reduce_audio: bool,
}

#[derive(Serialize, Deserialize)]
struct SavedHost {
    key: String,
    mode: SavedMode,
    scale_permille: u16,
    priority: u8,
    max_fps: u8,
    max_bitrate_kbps: u32,
    reduce_audio: bool,
    filter: SavedFilter,
    notices_off: bool,
}

#[derive(Serialize)]
struct Saved<'a> {
    schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<SavedDefault>,
    hosts: &'a [SavedHost],
}

impl From<Mode> for SavedMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Auto => Self::Auto,
            Mode::Manual => Self::Manual,
        }
    }
}

impl From<SavedMode> for Mode {
    fn from(mode: SavedMode) -> Self {
        match mode {
            SavedMode::Auto => Self::Auto,
            SavedMode::Manual => Self::Manual,
        }
    }
}

impl From<Filter> for SavedFilter {
    fn from(filter: Filter) -> Self {
        match filter {
            Filter::Auto => Self::Auto,
            Filter::Bilinear => Self::Bilinear,
            Filter::Sharp => Self::Sharp,
        }
    }
}

impl From<SavedFilter> for Filter {
    fn from(filter: SavedFilter) -> Self {
        match filter {
            SavedFilter::Auto => Self::Auto,
            SavedFilter::Bilinear => Self::Bilinear,
            SavedFilter::Sharp => Self::Sharp,
        }
    }
}

fn priority_in_range(priority: u8) -> bool {
    priority <= 4
}

fn settings_in_range(settings: &HostSettings) -> bool {
    (1..=1000).contains(&settings.scale_permille)
        && priority_in_range(settings.priority)
        && (settings.max_fps == 0 || (5..=240).contains(&settings.max_fps))
        && (settings.max_bitrate_kbps == 0 || settings.max_bitrate_kbps >= 500)
}

fn entry_from_saved(saved: SavedHost) -> Option<HostEntry> {
    let settings = HostSettings {
        mode: saved.mode.into(),
        scale_permille: saved.scale_permille,
        priority: saved.priority,
        max_fps: saved.max_fps,
        max_bitrate_kbps: saved.max_bitrate_kbps,
        reduce_audio: saved.reduce_audio,
        filter: saved.filter.into(),
    };
    Some(HostEntry {
        key: HostKey::from_hex(&saved.key)?,
        settings: settings_in_range(&settings).then_some(settings)?,
        notices_off: saved.notices_off,
    })
}

fn default_from_value(value: serde_json::Value) -> Option<DefaultEntry> {
    let saved: SavedDefault = serde_json::from_value(value).ok()?;
    priority_in_range(saved.priority).then(|| DefaultEntry {
        mode: saved.mode.into(),
        priority: saved.priority,
        reduce_audio: saved.reduce_audio,
    })
}

/// The newest [`MAX_HOSTS`] entries, oldest first, each key once at the place of its last
/// entry.
fn newest_distinct(entries: Vec<HostEntry>) -> Vec<HostEntry> {
    let mut seen = HashSet::new();
    let mut kept: Vec<HostEntry> = entries
        .into_iter()
        .rev()
        .filter(|entry| seen.insert(entry.key))
        .take(MAX_HOSTS)
        .collect();
    kept.reverse();
    kept
}

fn parse(bytes: &[u8]) -> Option<QualityFile> {
    let serde_json::Value::Object(mut object) = serde_json::from_slice(bytes).ok()? else {
        return None;
    };
    if object.get("schema_version")?.as_u64() != Some(u64::from(SCHEMA_VERSION)) {
        return None;
    }
    let serde_json::Value::Array(hosts) = object.remove("hosts")? else {
        return None;
    };
    // An entry that cannot be read is that host starting from the defaults, not a reason to
    // lose the others.
    let entries = hosts
        .into_iter()
        .filter_map(|value| entry_from_saved(serde_json::from_value(value).ok()?))
        .collect();
    Some(QualityFile {
        default: object.remove("default").and_then(default_from_value),
        hosts: newest_distinct(entries),
        unreadable: false,
    })
}

/// What is saved under `root`. A missing file is the plain defaults. A file that exists and
/// cannot be read (not JSON, another schema, too large, no list of hosts, or not a file), and
/// a root that is not a whole path from the top, where nothing is read, is
/// [`QualityFile::unreadable`]. An entry that cannot be read is dropped alone. Reading
/// creates and rewrites nothing: the file changes only in a [`save`].
pub fn load(root: &Path) -> QualityFile {
    if !root.is_absolute() {
        return QualityFile::unreadable();
    }
    match state_file::read_plain(&root.join(FILE_NAME), MAX_BYTES) {
        Ok(None) => QualityFile::default(),
        Ok(Some(bytes)) => parse(&bytes).unwrap_or_else(QualityFile::unreadable),
        Err(_) => QualityFile::unreadable(),
    }
}

/// Loads the file afresh, applies `edit` and saves at once, which is the narrowest window
/// for two writers (the app's sessions and `rdx quality`) to lose each other's change; the
/// settings file keeps no lock either. Refused like [`save`] when the file cannot be read.
pub fn update(root: &Path, edit: impl FnOnce(&mut QualityFile)) -> io::Result<()> {
    let mut file = load(root);
    edit(&mut file);
    save(root, &file)
}

/// Saves `file` like [`save`], over a file that cannot be read too: `rdx quality reset`.
pub fn reset(root: &Path, file: &QualityFile) -> io::Result<()> {
    write(root, file)
}

/// Saves `file` under `root`, and nowhere else: the file is replaced in one step, beyond
/// [`MAX_HOSTS`] the oldest entries are left out, and a root that is not there is not made,
/// since the folders on the way to it are outside it. A root that is not a whole path from
/// the top, or a value the reader would drop, is refused, and so is a `file` that was loaded
/// as unreadable (`InvalidData`): the bytes on disk stay.
pub fn save(root: &Path, file: &QualityFile) -> io::Result<()> {
    if file.unreadable {
        return Err(io::ErrorKind::InvalidData.into());
    }
    write(root, file)
}

fn write(root: &Path, file: &QualityFile) -> io::Result<()> {
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !root.is_dir() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let default_in_range = file
        .default
        .is_none_or(|default| priority_in_range(default.priority));
    if !default_in_range
        || !file
            .hosts
            .iter()
            .all(|host| settings_in_range(&host.settings))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let hosts: Vec<SavedHost> = newest_distinct(file.hosts.clone())
        .into_iter()
        .map(|host| SavedHost {
            key: host.key.to_hex(),
            mode: host.settings.mode.into(),
            scale_permille: host.settings.scale_permille,
            priority: host.settings.priority,
            max_fps: host.settings.max_fps,
            max_bitrate_kbps: host.settings.max_bitrate_kbps,
            reduce_audio: host.settings.reduce_audio,
            filter: host.settings.filter.into(),
            notices_off: host.notices_off,
        })
        .collect();
    let saved = Saved {
        schema_version: SCHEMA_VERSION,
        default: file.default.map(|default| SavedDefault {
            mode: default.mode.into(),
            priority: default.priority,
            reduce_audio: default.reduce_audio,
        }),
        hosts: &hosts,
    };
    let mut bytes = serde_json::to_vec_pretty(&saved)?;
    bytes.push(b'\n');
    state_file::replace(root, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::state_file::test_support::TempDir;
    use std::fs;

    fn hex(key: HostKey) -> String {
        key.to_hex()
    }

    const KEY_A: &str = "cf3f296e6810797d8608014b192ab98a";
    const KEY_B: &str = "0ae54d2985570b4f76b4a1b3be55c383";
    const ENTRY_B: &str = r#"{"key":"0ae54d2985570b4f76b4a1b3be55c383","mode":"auto","scale_permille":1000,"priority":2,"max_fps":0,"max_bitrate_kbps":0,"reduce_audio":false,"filter":"auto","notices_off":false}"#;

    /// A file as a run of this version saves it. The bytes are the contract the shell, the CLI
    /// and a later version read, so they are written out here and not made by `save`.
    const CHOSEN: &str = concat!(
        r#"{"schema_version":1,"default":{"mode":"manual","priority":3,"reduce_audio":true},"hosts":["#,
        r#"{"key":"cf3f296e6810797d8608014b192ab98a","mode":"manual","scale_permille":500,"priority":1,"max_fps":60,"max_bitrate_kbps":8000,"reduce_audio":true,"filter":"sharp","notices_off":true},"#,
        r#"{"key":"0ae54d2985570b4f76b4a1b3be55c383","mode":"auto","scale_permille":1000,"priority":2,"max_fps":0,"max_bitrate_kbps":0,"reduce_audio":false,"filter":"auto","notices_off":false}]}"#
    );

    fn entry(hex_key: &str, scale_permille: u16) -> HostEntry {
        HostEntry {
            key: HostKey::from_hex(hex_key).unwrap(),
            settings: HostSettings {
                mode: Mode::Manual,
                scale_permille,
                priority: 1,
                max_fps: 60,
                max_bitrate_kbps: 8000,
                reduce_audio: true,
                filter: Filter::Sharp,
            },
            notices_off: false,
        }
    }

    fn entry_json(hex_key: &str, scale_permille: u16) -> String {
        format!(
            r#"{{"key":"{hex_key}","mode":"manual","scale_permille":{scale_permille},"priority":1,"max_fps":60,"max_bitrate_kbps":8000,"reduce_audio":true,"filter":"sharp","notices_off":false}}"#
        )
    }

    fn chosen() -> QualityFile {
        let mut first = entry(KEY_A, 500);
        first.notices_off = true;
        let second = HostEntry {
            key: HostKey::from_hex(KEY_B).unwrap(),
            settings: HostSettings {
                mode: Mode::Auto,
                scale_permille: 1000,
                priority: 2,
                max_fps: 0,
                max_bitrate_kbps: 0,
                reduce_audio: false,
                filter: Filter::Auto,
            },
            notices_off: false,
        };
        QualityFile {
            default: Some(DefaultEntry {
                mode: Mode::Manual,
                priority: 3,
                reduce_audio: true,
            }),
            hosts: vec![first, second],
            ..QualityFile::default()
        }
    }

    fn names_in(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_key_goes_to_hex_and_back_and_nothing_else_is_a_key() {
        let key = HostKey::from_hex(KEY_A).unwrap();
        assert_eq!(key.to_hex(), KEY_A);
        for bad in [
            "",
            &KEY_A[..30],
            &format!("{KEY_A}00"),
            &KEY_A.to_uppercase(),
            &format!("zz{}", &KEY_A[2..]),
            &format!("+f{}", &KEY_A[2..]),
        ] {
            assert!(HostKey::from_hex(bad).is_none(), "{bad}");
        }
    }

    /// The file's layout is the contract, so a save is checked against the bytes written out
    /// above, and a file of those bytes reads back as what was saved. Host names and
    /// addresses have no field to be put in.
    #[test]
    fn a_saved_file_is_the_documented_layout_and_reads_back() {
        let state = TempDir::new();
        assert_eq!(load(&state.0), QualityFile::default(), "no file");
        save(&state.0, &chosen()).unwrap();
        let bytes = fs::read_to_string(state.0.join(FILE_NAME)).unwrap();
        let written: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        let documented: serde_json::Value = serde_json::from_str(CHOSEN).unwrap();
        assert_eq!(written, documented);
        assert_eq!(load(&state.0), chosen());
        assert_eq!(names_in(&state.0), [FILE_NAME], "no temporary file is left");
    }

    /// An entry is found by its key alone: one host's settings never reach another's, and a
    /// key the file does not hold has no entry, so the caller's defaults apply.
    #[test]
    fn each_host_keeps_its_own_settings() {
        let state = TempDir::new();
        save(&state.0, &chosen()).unwrap();
        let loaded = load(&state.0);
        let key = |hex_key| HostKey::from_hex(hex_key).unwrap();
        let a = loaded.get(&key(KEY_A)).unwrap();
        let b = loaded.get(&key(KEY_B)).unwrap();
        assert_eq!((a.settings.scale_permille, a.notices_off), (500, true));
        assert_eq!((b.settings.scale_permille, b.notices_off), (1000, false));
        assert!(loaded
            .get(&key("00000000000000000000000000000000"))
            .is_none());
    }

    /// A file that is not this version's, or not a file, is the defaults marked unreadable
    /// (a missing file is the plain defaults), and reading it changes nothing on disk.
    #[test]
    fn an_unreadable_file_means_defaults_and_is_not_rewritten() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let another_version = CHOSEN.replace(r#""schema_version":1"#, r#""schema_version":2"#);
        let too_large = format!("{CHOSEN}{}", " ".repeat(128 * 1024));
        let broken = [
            ("another version", another_version.as_str()),
            ("no version", r#"{"hosts":[]}"#),
            ("hosts not a list", r#"{"schema_version":1,"hosts":"x"}"#),
            ("cut short", &CHOSEN[..CHOSEN.len() / 2]),
            ("empty", ""),
            ("larger than a quality file", &too_large),
        ];
        for (what, bytes) in broken {
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0), QualityFile::unreadable(), "{what}");
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                bytes,
                "{what}: rewritten"
            );
        }
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert_eq!(load(&state.0), QualityFile::unreadable(), "a directory");
        assert_eq!(
            load(Path::new("rdx-quality-that-is-nowhere")),
            QualityFile::unreadable(),
            "a root that is not whole"
        );
    }

    /// One unreadable entry is that host starting from the defaults; the others, and the
    /// default entry, are kept. An entry is unreadable when a field is missing or of the
    /// wrong kind, a value is out of its range, or its key is not a key.
    #[test]
    fn an_unreadable_entry_is_dropped_and_the_rest_is_kept() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let variants = [
            ("missing field", ENTRY_B.replace(r#""priority":2,"#, "")),
            (
                "unknown mode",
                ENTRY_B.replace(r#""mode":"auto""#, r#""mode":"sideways""#),
            ),
            ("scale zero", ENTRY_B.replace("1000", "0")),
            ("scale past 1000", ENTRY_B.replace("1000", "1001")),
            (
                "priority past 4",
                ENTRY_B.replace(r#""priority":2"#, r#""priority":5"#),
            ),
            ("fps 4", ENTRY_B.replace(r#""max_fps":0"#, r#""max_fps":4"#)),
            (
                "fps 241",
                ENTRY_B.replace(r#""max_fps":0"#, r#""max_fps":241"#),
            ),
            (
                "bitrate 499",
                ENTRY_B.replace(r#""max_bitrate_kbps":0"#, r#""max_bitrate_kbps":499"#),
            ),
            ("bad key", ENTRY_B.replace("0ae5", "zzzz")),
            (
                "wrong kind",
                ENTRY_B.replace(r#""reduce_audio":false"#, r#""reduce_audio":"no""#),
            ),
        ];
        for (what, bad) in variants {
            let text = format!(
                r#"{{"schema_version":1,"default":{{"mode":"auto","priority":2,"reduce_audio":false}},"hosts":[{bad},{good}]}}"#,
                good = entry_json(KEY_A, 500),
            );
            fs::write(&file, &text).unwrap();
            let loaded = load(&state.0);
            assert!(loaded.default.is_some(), "{what}: default kept");
            let keys: Vec<String> = loaded.hosts.iter().map(|e| e.key.to_hex()).collect();
            assert_eq!(keys, [KEY_A], "{what}");
        }
        let bad_default = CHOSEN.replace(r#""priority":3,"#, r#""priority":9,"#);
        fs::write(&file, bad_default).unwrap();
        let loaded = load(&state.0);
        assert_eq!(loaded.default, None);
        assert_eq!(loaded.hosts.len(), 2);
    }

    /// A key twice in one file keeps the later entry, the newer, in the later place.
    #[test]
    fn a_key_twice_keeps_the_later_entry() {
        let state = TempDir::new();
        let text = format!(
            r#"{{"schema_version":1,"hosts":[{},{},{}]}}"#,
            entry_json(KEY_A, 500),
            entry_json(KEY_B, 400),
            entry_json(KEY_A, 600),
        );
        fs::write(state.0.join(FILE_NAME), text).unwrap();
        let seen: Vec<(String, u16)> = load(&state.0)
            .hosts
            .iter()
            .map(|e| (e.key.to_hex(), e.settings.scale_permille))
            .collect();
        assert_eq!(seen, [(KEY_B.to_string(), 400), (KEY_A.to_string(), 600)]);
    }

    /// The host past the cap drops the one set longest ago, not the first one ever added:
    /// a host changed again moves to the end. A file that holds more than the cap (not
    /// written by this version) keeps its newest.
    #[test]
    fn the_hosts_beyond_the_cap_drop_the_least_recently_set() {
        let state = TempDir::new();
        let key = |n: usize| format!("{n:032x}");
        let mut file = QualityFile::default();
        for n in 0..MAX_HOSTS {
            file.set(entry(&key(n), 100));
        }
        file.set(entry(&key(0), 200));
        file.set(entry(&key(MAX_HOSTS), 100));
        assert_eq!(file.hosts.len(), MAX_HOSTS);
        save(&state.0, &file).unwrap();
        let loaded = load(&state.0);
        let first = HostKey::from_hex(&key(0)).unwrap();
        let second = HostKey::from_hex(&key(1)).unwrap();
        assert_eq!(loaded.get(&first).unwrap().settings.scale_permille, 200);
        assert!(loaded.get(&second).is_none(), "the next-oldest went");
        assert_eq!(loaded.hosts.len(), MAX_HOSTS);

        let entries: Vec<String> = (0..MAX_HOSTS + 2)
            .map(|n| entry_json(&key(n), 100))
            .collect();
        let text = format!(r#"{{"schema_version":1,"hosts":[{}]}}"#, entries.join(","));
        fs::write(state.0.join(FILE_NAME), text).unwrap();
        let loaded = load(&state.0);
        assert_eq!(loaded.hosts.len(), MAX_HOSTS);
        assert_eq!(loaded.hosts.first().unwrap().key.to_hex(), key(2));
    }

    /// A file that exists and cannot be read is never replaced by an edit made on the
    /// defaults it read as: `update` and `save` refuse and keep its bytes (a newer version's
    /// settings survive an older one), and only `reset` replaces it.
    #[test]
    fn an_unreadable_file_is_replaced_only_by_a_reset() {
        let state = TempDir::new();
        let path = state.0.join(FILE_NAME);
        let newer = CHOSEN.replace(r#""schema_version":1"#, r#""schema_version":2"#);
        fs::write(&path, &newer).unwrap();
        let refused = update(&state.0, |file| file.set(entry(KEY_A, 300))).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        let mut loaded = load(&state.0);
        loaded.set(entry(KEY_A, 300));
        let refused = save(&state.0, &loaded).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);

        let mut fresh = QualityFile::default();
        fresh.set(entry(KEY_A, 300));
        reset(&state.0, &fresh).unwrap();
        assert_eq!(load(&state.0), fresh);
    }

    /// `update` reads the file afresh each time, so two edits made one after the other both
    /// stay, and a missing file is edited from the defaults.
    #[test]
    fn update_edits_what_is_on_disk_now() {
        let state = TempDir::new();
        update(&state.0, |file| file.set(entry(KEY_A, 100))).unwrap();
        update(&state.0, |file| file.set(entry(KEY_B, 200))).unwrap();
        let keys: Vec<String> = load(&state.0)
            .hosts
            .iter()
            .map(|e| e.key.to_hex())
            .collect();
        assert_eq!(keys, [KEY_A, KEY_B]);
    }

    /// A save replaces the file in one step, makes no folder, refuses a root that is not
    /// whole, and refuses a value the reader would drop, so the file never holds one.
    #[test]
    fn a_save_goes_only_where_it_is_told_and_only_with_values_the_reader_keeps() {
        let state = TempDir::new();
        let mut file = chosen();
        save(&state.0, &file).unwrap();
        file.hosts[0].settings.scale_permille = 0;
        assert_eq!(
            save(&state.0, &file).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(load(&state.0), chosen(), "the saved file is kept");
        assert_eq!(
            save(Path::new("rdx-quality-that-is-nowhere"), &chosen())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let absent = state.0.join("absent");
        assert_eq!(
            save(&absent, &chosen()).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!absent.exists());
    }

    /// The key is a format the shell and the CLI share, so its bytes are fixed here, from
    /// SHA-256 computed apart from this code; its `Debug` form holds none of them.
    #[test]
    fn a_hosts_key_is_the_first_16_bytes_of_the_domain_kind_and_identity_digest() {
        let node = "nExampleNode7CNTRL";
        assert_eq!(
            hex(host_key(Identity::Node(node))),
            "cf3f296e6810797d8608014b192ab98a"
        );
        let mut spki = [0x11; 44];
        spki[..12].copy_from_slice(&[
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ]);
        assert_eq!(
            hex(host_key(Identity::LanKey(&spki))),
            "0ae54d2985570b4f76b4a1b3be55c383"
        );
        assert_eq!(
            format!("{:?}", host_key(Identity::Node(node))),
            "HostKey(..)"
        );
    }
}
