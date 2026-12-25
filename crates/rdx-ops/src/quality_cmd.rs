//! `rdx quality`: the quality settings the RDX app remembers, shown, reset or defaulted from
//! the terminal (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`, "TUI and
//! CLI"). The interface's `/quality` runs these same commands. The live controls, the live
//! numbers and the notice belong to a session's window and stay in the viewer.
//!
//! The settings live in `viewer-quality.json` in the installed channel's folder, beside
//! `viewer-settings.json`, where the app keeps them. The file has one reader and one writer,
//! `rdx_devices::quality`, and this command changes it only through `update`: the file is
//! read again right before it is written, so what the app saved in the meantime stays. The one
//! exception is `reset --all` over a file that cannot be read, which replaces it with an
//! empty one and says so (`rdx_devices::quality::reset`). A file that cannot be read is shown
//! as such, and a command that would change it answers that nothing was changed; nothing here
//! tries again.
//!
//! A host is a key in the file and nothing else, so it is named from what this computer
//! already lists: its Tailscale machines and its saved LAN pairings, by computing the same key
//! a session of the app computes. An entry that matches no listed device reads "a device no
//! longer listed" and is removed only by `reset --all`. No key and no address is printed.
//!
//! The settings are the installed RDX's: a run that `RDX_STATE_DIR` isolates neither reads nor
//! changes them.
use crate::discovery::safe_text;
use rdx_devices::quality::{
    self, DefaultEntry, Filter, HostEntry, HostKey, HostSettings, Identity, Mode, QualityFile,
};
use rdx_words::quality as words;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

/// What `rdx quality` answers to any words but the ones it takes.
pub const USAGE: &str = "Run rdx quality to see the remembered quality settings, rdx quality default auto|manual [--priority 0-4], or rdx quality reset <device> or rdx quality reset --all.";

/// What every form answers in a run that `RDX_STATE_DIR` isolates.
pub const ISOLATED: &str = "The quality settings belong to the installed RDX, so they are not read or changed while RDX_STATE_DIR is set.";

/// What every form answers in a build whose channel or platform has no RDX app.
const NO_APP: &str = "The RDX app is not part of this build, so it has no saved quality settings.";

/// The channel's folder is made by the pairing store alone, and a save makes none.
const NO_FOLDER: &str = "The quality settings could not be saved: RDX has no folder on this computer yet. The first pairing makes it.";

/// A view of a file that exists and cannot be read: not JSON, another schema, or too large.
const UNREADABLE: &str = "The saved quality settings cannot be read, so every device starts from the built-in defaults. Nothing was changed. rdx quality reset --all replaces the file with an empty one, which also drops the default.";

/// A change that needs the file's entries, over a file that cannot be read.
pub const UNREADABLE_NOT_CHANGED: &str = "The saved quality settings cannot be read, so nothing was changed. rdx quality reset --all replaces the file with an empty one, which also drops the default.";

/// What `reset --all` says after it replaced a file that could not be read.
const REPLACED: &str = "The saved quality settings could not be read, so the file was replaced with an empty one: the default and every device's settings it held are gone.";

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
const TAILSCALE_UNREAD: &str = "Tailscale devices could not be read, so an entry for one may show as a device no longer listed.";
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
const PAIRINGS_UNREAD: &str = "Saved LAN pairings could not be read, so an entry for one may show as a device no longer listed.";

/// What a host with no entry and no saved default starts with: Manual, priority 2 ("Controls").
const BUILT_IN_PRIORITY: u8 = 2;
const HIGHEST_PRIORITY: u8 = 4;

/// The words after `rdx quality`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// None: the default and every remembered device. `--json` is the script form.
    Show { json: bool },
    /// `default auto|manual [--priority n]`: saves the `default` entry. Without a priority
    /// the saved default's stays, else the built-in one.
    Default { mode: Mode, priority: Option<u8> },
    /// `reset <device>` or `reset --all`.
    Reset(Target),
}

/// What a reset removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The entry of the device with this name or pairing id, its notice choice included.
    Device(String),
    /// Every device's entry; the default stays.
    All,
}

fn mode_of(word: &str) -> Result<Mode, &'static str> {
    match word {
        "auto" => Ok(Mode::Auto),
        "manual" => Ok(Mode::Manual),
        _ => Err(USAGE),
    }
}

fn priority_of(word: &str) -> Result<u8, &'static str> {
    match word.parse::<u8>() {
        Ok(priority) if priority <= HIGHEST_PRIORITY => Ok(priority),
        _ => Err(USAGE),
    }
}

/// What the words after `rdx quality` ask for, or the usage line.
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Show { json: false }),
        ["--json"] => Ok(Command::Show { json: true }),
        ["default", mode] => Ok(Command::Default {
            mode: mode_of(mode)?,
            priority: None,
        }),
        ["default", mode, "--priority", priority] => Ok(Command::Default {
            mode: mode_of(mode)?,
            priority: Some(priority_of(priority)?),
        }),
        ["reset", "--all"] => Ok(Command::Reset(Target::All)),
        ["reset", device @ ..] if !device.is_empty() && !device[0].starts_with("--") => {
            Ok(Command::Reset(Target::Device(device.join(" "))))
        }
        _ => Err(USAGE),
    }
}

/// A device this computer lists, with the key a session of the app saves its settings under.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
pub struct Known {
    key: HostKey,
    name: String,
    /// The id `rdx devices` lists a saved pairing under, which also names it to `reset`.
    id: Option<String>,
}

/// A saved LAN pairing with a host this computer joins.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
pub struct SavedHost {
    pub id: String,
    pub key: [u8; 44],
    /// The name it is saved under on this computer, if any.
    pub name: Option<String>,
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
impl Known {
    /// The key bytes come from `rdx_devices::quality::Identity`, which a session of the app
    /// makes from the `rdx_session::PeerIdentity` its host proved (`Identity::from(&PeerIdentity)`,
    /// the source of truth for them): a test builds the key both ways.
    fn tailscale(node: &str, name: &str) -> Self {
        Self {
            key: quality::host_key(Identity::Node(node)),
            name: safe_text(name),
            id: None,
        }
    }

    fn saved(host: &SavedHost) -> Self {
        let name = match &host.name {
            Some(name) => safe_text(name),
            None => format!("(unnamed host {})", host.id),
        };
        Self {
            key: quality::host_key(Identity::LanKey(&host.key)),
            name,
            id: Some(host.id.clone()),
        }
    }
}

/// The devices this computer lists, and what could not be read of them.
#[derive(Debug, Default)]
pub struct Hosts {
    known: Vec<Known>,
    notes: Vec<&'static str>,
}

impl Hosts {
    fn name_of(&self, key: &HostKey) -> Option<&str> {
        let found = self.known.iter().find(|known| known.key == *key);
        found.map(|known| known.name.as_str())
    }

    /// The devices `typed` names: by name in any case, or by the whole or the beginning of
    /// a saved pairing's id, as `devices forget` takes it. One computer listed twice, over
    /// Tailscale and as a saved pairing, is two devices with two keys, and both match a name
    /// they share.
    fn matching(&self, typed: &str) -> Vec<&Known> {
        let wanted = typed.to_lowercase();
        let is_named = |known: &&Known| known.name.to_lowercase() == wanted;
        let is_id = |known: &&Known| {
            crate::devices::is_id_prefix(&wanted)
                && known
                    .id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(&wanted))
        };
        self.known
            .iter()
            .filter(|known| is_named(known) || is_id(known))
            .collect()
    }
}

fn mode_word(mode: Mode) -> &'static str {
    match mode {
        Mode::Auto => "auto",
        Mode::Manual => "manual",
    }
}

fn filter_word(filter: Filter) -> &'static str {
    match filter {
        Filter::Auto => "auto",
        Filter::Bilinear => "bilinear",
        Filter::Sharp => "sharp",
    }
}

fn summary(settings: &HostSettings) -> String {
    words::quality_summary(
        settings.mode == Mode::Manual,
        settings.priority,
        settings.scale_permille,
        settings.max_fps,
        settings.max_bitrate_kbps,
    )
}

/// A host's line: its settings in the spec's words, and the notice choice where it is set.
fn summary_line(entry: &HostEntry) -> String {
    let summary = summary(&entry.settings);
    if entry.notices_off {
        format!("{summary}, {}", words::NOTICES_OFF)
    } else {
        summary
    }
}

/// The default entry in one phrase. Its scale and limits are not saved: a host with no entry
/// starts from the built-in ones.
fn default_summary(mode: Mode, priority: u8) -> String {
    match mode {
        Mode::Auto => words::quality_summary(false, priority, 1000, 0, 0),
        Mode::Manual => format!("Manual, priority {priority}"),
    }
}

fn default_line(default: Option<DefaultEntry>) -> String {
    match default {
        Some(saved) => format!("Default: {}", default_summary(saved.mode, saved.priority)),
        None => format!(
            "Default: {} (built in)",
            default_summary(Mode::Manual, BUILT_IN_PRIORITY)
        ),
    }
}

/// How a device that matches no listed one is called.
fn shown_name<'a>(hosts: &'a Hosts, key: &HostKey) -> &'a str {
    hosts.name_of(key).unwrap_or(words::DEVICE_NO_LONGER_LISTED)
}

fn show_text(file: &QualityFile, hosts: &Hosts, output: &mut impl Write) -> io::Result<()> {
    if file.is_unreadable() {
        writeln!(output, "{UNREADABLE}")?;
    }
    writeln!(output, "{}", default_line(file.default))?;
    if file.hosts.is_empty() {
        writeln!(output, "No device has remembered quality settings.")?;
    }
    // The file keeps the least recently set first; the newest is the one a person looks for.
    for entry in file.hosts.iter().rev() {
        let name = shown_name(hosts, &entry.key);
        writeln!(output, "{name}: {}", summary_line(entry))?;
    }
    for note in &hosts.notes {
        writeln!(output, "{note}")?;
    }
    Ok(())
}

/// The script form: numbers and words, versioned, and no key.
fn show_json(file: &QualityFile, hosts: &Hosts, output: &mut impl Write) -> io::Result<()> {
    let default = file.default.map(|saved| {
        serde_json::json!({
            "mode": mode_word(saved.mode),
            "priority": saved.priority,
            "reduce_audio": saved.reduce_audio,
        })
    });
    let listed: Vec<serde_json::Value> = file
        .hosts
        .iter()
        .rev()
        .map(|entry| {
            let settings = &entry.settings;
            serde_json::json!({
                "name": hosts.name_of(&entry.key),
                "mode": mode_word(settings.mode),
                "scale_permille": settings.scale_permille,
                "priority": settings.priority,
                "max_fps": settings.max_fps,
                "max_bitrate_kbps": settings.max_bitrate_kbps,
                "reduce_audio": settings.reduce_audio,
                "filter": filter_word(settings.filter),
                "notices_off": entry.notices_off,
                "summary": summary(settings),
            })
        })
        .collect();
    let report = serde_json::json!({
        "schema_version": 1,
        "readable": !file.is_unreadable(),
        "default": default,
        "hosts": listed,
    });
    serde_json::to_writer_pretty(&mut *output, &report)?;
    writeln!(output)
}

/// Why a change could not be saved, in a sentence.
fn not_saved(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::InvalidData => UNREADABLE_NOT_CHANGED.to_owned(),
        io::ErrorKind::NotFound => NO_FOLDER.to_owned(),
        _ => format!("The quality settings could not be saved: {error}."),
    }
}

fn say(output: &mut impl Write, line: impl std::fmt::Display) -> Result<(), String> {
    writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
}

fn save_default(
    root: &Path,
    (mode, priority): (Mode, Option<u8>),
    output: &mut impl Write,
) -> Result<(), String> {
    let mut saved = None;
    quality::update(root, |file| {
        let kept = file.default.map_or(BUILT_IN_PRIORITY, |held| held.priority);
        let priority = priority.unwrap_or(kept);
        // The sound control is on in auto and off in manual until a person changes it.
        file.default = Some(DefaultEntry {
            mode,
            priority,
            reduce_audio: mode == Mode::Auto,
        });
        saved = Some(priority);
    })
    .map_err(|error| not_saved(&error))?;
    let priority = saved.unwrap_or(BUILT_IN_PRIORITY);
    say(
        output,
        format!(
            "Saved: a device with no remembered settings starts as {} in the RDX app's next session.",
            default_summary(mode, priority)
        ),
    )
}

fn reset_all(root: &Path, output: &mut impl Write) -> Result<(), String> {
    let file = quality::load(root);
    if file.is_unreadable() {
        quality::reset(root, &QualityFile::default()).map_err(|error| not_saved(&error))?;
        return say(output, REPLACED);
    }
    if file.hosts.is_empty() {
        return say(output, "No device has remembered quality settings.");
    }
    quality::update(root, |file| file.hosts.clear()).map_err(|error| not_saved(&error))?;
    say(
        output,
        "Reset: every device starts from the default again, and every notice choice is cleared. The default is kept.",
    )
}

fn reset_device(
    root: &Path,
    typed: &str,
    hosts: &Hosts,
    output: &mut impl Write,
) -> Result<(), String> {
    let file = quality::load(root);
    if file.is_unreadable() {
        return Err(UNREADABLE_NOT_CHANGED.to_owned());
    }
    let matched = hosts.matching(typed);
    let Some(first) = matched.first() else {
        let notes: Vec<&str> = hosts.notes.to_vec();
        let said = format!(
            "No listed device is called {}. Run rdx quality to see the remembered settings, or rdx devices for the saved pairings.",
            safe_text(typed)
        );
        return Err(std::iter::once(said.as_str())
            .chain(notes)
            .collect::<Vec<_>>()
            .join(" "));
    };
    if let Some(refused) = ambiguity(typed, &matched) {
        return Err(refused);
    }
    let held: Vec<HostKey> = matched
        .iter()
        .map(|known| known.key)
        .filter(|key| file.get(key).is_some())
        .collect();
    if held.is_empty() {
        return say(
            output,
            format!("{} has no remembered quality settings.", first.name),
        );
    }
    quality::update(root, |file| {
        file.hosts.retain(|entry| !held.contains(&entry.key))
    })
    .map_err(|error| not_saved(&error))?;
    let count = match held.len() {
        1 => String::new(),
        entries => format!(" ({entries} entries reset)"),
    };
    say(
        output,
        format!(
            "Reset: {} starts from the default again, and its notice choice is cleared{count}.",
            first.name
        ),
    )
}

/// What to tell a person whose word names more than one device, as `devices forget` does.
/// One Tailscale machine and its saved pairing are one computer; two Tailscale machines, or
/// two saved pairings, are two.
fn ambiguity(typed: &str, matched: &[&Known]) -> Option<String> {
    let (pairings, machines): (Vec<&&Known>, Vec<&&Known>) =
        matched.iter().partition(|known| known.id.is_some());
    if pairings.len() < 2 && machines.len() < 2 {
        return None;
    }
    let shown: Vec<&str> = matched
        .iter()
        .map(|known| known.id.as_deref().unwrap_or(&known.name))
        .collect();
    Some(format!(
        "{} matches more than one device: {}. Use a longer id.",
        safe_text(typed),
        shown.join(", ")
    ))
}

/// The lines `command` answers with for the settings under `root`, after changing what it
/// changes.
fn answer(
    root: &Path,
    hosts: impl FnOnce() -> Hosts,
    command: Command,
    output: &mut impl Write,
) -> Result<(), String> {
    match command {
        Command::Show { json } => {
            let file = quality::load(root);
            let hosts = hosts();
            let written = if json {
                show_json(&file, &hosts, output)
            } else {
                show_text(&file, &hosts, output)
            };
            written.map_err(|_| crate::OUTPUT_ERROR.to_string())
        }
        Command::Default { mode, priority } => save_default(root, (mode, priority), output),
        Command::Reset(Target::All) => reset_all(root, output),
        Command::Reset(Target::Device(typed)) => reset_device(root, &typed, &hosts(), output),
    }
}

/// Why no form of the command reads or saves anything here, if none does. An isolated run
/// comes first: it learns nothing of the installed RDX.
fn refusal(is_isolated: bool, has_app: bool) -> Option<&'static str> {
    if is_isolated {
        Some(ISOLATED)
    } else if !has_app {
        Some(NO_APP)
    } else {
        None
    }
}

/// The command for a run that is isolated or not, in a build with the app or without, with
/// the settings' folder and the listed devices looked up only once nothing turns the command
/// away and the form needs them.
fn run_in(
    (is_isolated, has_app): (bool, bool),
    root: impl FnOnce() -> io::Result<PathBuf>,
    hosts: impl FnOnce() -> Hosts,
    command: Command,
    output: &mut impl Write,
) -> Result<(), String> {
    if let Some(refusal) = refusal(is_isolated, has_app) {
        return Err(refusal.into());
    }
    let root =
        root().map_err(|error| format!("The quality settings could not be found: {error}."))?;
    answer(&root, hosts, command, output)
}

/// The app's own rule says which builds have it (`component::has_app`).
fn has_app() -> bool {
    crate::component::has_app()
}

/// The Tailscale machines and the saved pairings this computer lists now, read as `rdx list`
/// and `rdx devices` read them.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn listed_hosts() -> Hosts {
    let mut hosts = Hosts::default();
    match crate::discovery::tailscale_machines() {
        Ok(machines) => hosts.known.extend(
            machines
                .iter()
                .map(|machine| Known::tailscale(&machine.node, &machine.name)),
        ),
        Err(_) => hosts.notes.push(TAILSCALE_UNREAD),
    }
    match saved_hosts() {
        Some(saved) => hosts.known.extend(saved.iter().map(Known::saved)),
        None => hosts.notes.push(PAIRINGS_UNREAD),
    }
    hosts
}

/// The hosts this computer joins that are paired, by their pinned keys. None when the
/// pairings cannot be read. A name is the one `rdx devices` shows, and a host without one is
/// left unnamed.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn saved_hosts() -> Option<Vec<SavedHost>> {
    use rdx_session::lan::pairings::{installed_pairings, PairingRole, PairingStatus};
    let pairings = installed_pairings().ok()?;
    let listed = crate::devices::saved().ok();
    let name_of = |id: &str| {
        let pairings = listed.as_ref().map(|listed| listed.pairings.as_slice());
        let found = pairings?.iter().find(|pairing| {
            pairing.id == id && pairing.relationship == crate::devices::Relationship::JoinableHost
        });
        found?.name.clone()
    };
    let hosts = pairings
        .iter()
        .filter(|pairing| {
            pairing.role() == PairingRole::Viewer && pairing.status() == PairingStatus::Paired
        })
        .filter_map(|pairing| {
            let key = <[u8; 44]>::try_from(pairing.peer_key()).ok()?;
            let id = pairing.id();
            Some(SavedHost {
                name: name_of(&id),
                id,
                key,
            })
        })
        .collect();
    Some(hosts)
}

/// The installed channel's folder, where the app keeps the file.
fn installed_root() -> io::Result<PathBuf> {
    crate::viewer_settings_cmd::installed_root()
}

pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    let result = run_in(
        (is_isolated, has_app()),
        installed_root,
        listed_hosts,
        command,
        output,
    );
    // The detail pane of the interface reads the file again after any of these.
    forget_view();
    result
}

/// The default entry as the interface's Settings card shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultRead {
    pub mode: Mode,
    pub priority: u8,
    /// The file exists and cannot be read: the built-in default stands in for it, and
    /// `default` changes nothing until `rdx quality reset --all` replaces the file.
    pub is_unreadable: bool,
}

/// The default a device with no entry starts from, or why every form of the command turns
/// the settings away here (see [`refusal`]). Nothing is listed: the default needs no device.
pub fn read_default() -> Result<DefaultRead, String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    if let Some(refusal) = refusal(is_isolated, has_app()) {
        return Err(refusal.into());
    }
    let root = installed_root()
        .map_err(|error| format!("The quality settings could not be found: {error}."))?;
    let file = quality::load(&root);
    let (mode, priority) = match file.default {
        Some(saved) => (saved.mode, saved.priority),
        None => (Mode::Manual, BUILT_IN_PRIORITY),
    };
    Ok(DefaultRead {
        mode,
        priority,
        is_unreadable: file.is_unreadable(),
    })
}

// What the Devices tab's detail pane shows of the selected device.

/// What the file's modification and size were when it was read; a different pair means the
/// app or a command saved since.
type Stamp = (SystemTime, u64);

fn stamp_of(root: &Path) -> Option<Stamp> {
    let found = std::fs::metadata(root.join(quality::FILE_NAME)).ok()?;
    Some((found.modified().ok()?, found.len()))
}

/// The file and the keys of the saved hosts by their handle, as one read left them.
struct Loaded {
    root: PathBuf,
    stamp: Option<Stamp>,
    file: QualityFile,
    lan: Vec<([u8; 16], HostKey)>,
    /// Whether the saved pairings were read. When they were not, `lan` is empty for want of a
    /// read and not for want of pairings, so this view is read again at the next render.
    is_complete: bool,
}

impl Loaded {
    fn read(root: PathBuf) -> Self {
        Self::read_with(root, lan_keys())
    }

    fn read_with(root: PathBuf, lan: Option<Vec<([u8; 16], HostKey)>>) -> Self {
        let stamp = stamp_of(&root);
        let file = quality::load(&root);
        Self {
            is_complete: lan.is_some(),
            lan: lan.unwrap_or_default(),
            root,
            stamp,
            file,
        }
    }

    fn is_current(&self) -> bool {
        self.is_complete && stamp_of(&self.root) == self.stamp
    }
}

/// The keys of the hosts this computer joins, by the handle the device list names their row
/// with. None when the pairings cannot be read.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn lan_keys() -> Option<Vec<([u8; 16], HostKey)>> {
    use rdx_session::lan::pairings::{installed_pairings, PairingRole, PairingStatus};
    let pairings = installed_pairings().ok()?;
    let keys = pairings
        .iter()
        .filter(|pairing| {
            pairing.role() == PairingRole::Viewer && pairing.status() != PairingStatus::Forgotten
        })
        .filter_map(|pairing| {
            let key = <&[u8; 44]>::try_from(pairing.peer_key()).ok()?;
            let handle = *pairing.handle()?;
            Some((handle, quality::host_key(Identity::LanKey(key))))
        })
        .collect();
    Some(keys)
}

static VIEW: Mutex<Option<Arc<Loaded>>> = Mutex::new(None);

fn forget_view() {
    *VIEW.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// The file as it is now, read again only when it changed or a command ran. Nothing is held
/// while it is read.
fn current_view() -> Option<Arc<Loaded>> {
    let held = VIEW.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(view) = held.filter(|view| view.is_current()) {
        return Some(view);
    }
    let fresh = Arc::new(Loaded::read(installed_root().ok()?));
    *VIEW.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&fresh));
    Some(fresh)
}

/// The key of the device whose row has this id: a Tailscale machine by its node id, a saved
/// LAN computer by the handle in its row's id.
///
/// The key bytes are `rdx_devices::quality::Identity`'s, as `Identity::from(&PeerIdentity)`
/// (`rdx_session::PeerIdentity`) makes them for a session: that conversion is their source of
/// truth, and a test builds a Tailscale key both ways.
fn key_of(device_id: &str, lan: &[([u8; 16], HostKey)]) -> Option<HostKey> {
    if let Some(node) = crate::discovery::tailscale_node(device_id) {
        return Some(quality::host_key(Identity::Node(node)));
    }
    let handle = handle_of(device_id.strip_prefix("lan:")?)?;
    lan.iter()
        .find(|(held, _)| *held == handle)
        .map(|(_, key)| *key)
}

fn handle_of(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut handle = [0; 16];
    for (byte, pair) in handle.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(handle)
}

fn line_in(view: &Loaded, device_id: &str) -> Option<String> {
    let key = key_of(device_id, &view.lan)?;
    view.file.get(&key).map(summary_line)
}

/// The line the detail pane shows for the device with this row id: its remembered settings,
/// or None where it has none, where the file cannot be read, and while `RDX_STATE_DIR` is
/// set or the build has no app. The file is read once and again when it changes.
pub fn device_line(device_id: &str) -> Option<String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    line_for((is_isolated, has_app()), current_view, device_id)
}

/// The line for a run that is isolated or not, in a build with the app or without, reading
/// the file only where nothing turns the pane away.
fn line_for(
    (is_isolated, has_app): (bool, bool),
    view: impl FnOnce() -> Option<Arc<Loaded>>,
    device_id: &str,
) -> Option<String> {
    if refusal(is_isolated, has_app).is_some() {
        return None;
    }
    let view = view()?;
    line_in(&view, device_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A folder of one test's own, standing in for the channel's folder.
    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let count = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("rdx-quality-cmd-{}-{count}", std::process::id());
            // The canonical path: a root is a whole path from the top.
            let base = fs::canonicalize(std::env::temp_dir()).unwrap();
            let path = base.join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join(quality::FILE_NAME)
        }

        fn bytes(&self) -> Vec<u8> {
            fs::read(self.file()).unwrap()
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const INSTALLED: (bool, bool) = (false, true);
    const NODE_STUDIO: &str = "node-studio";
    const NODE_LAPTOP: &str = "node-laptop";
    const GONE: &str = "node-gone";
    const SAVED_KEY: [u8; 44] = [7; 44];
    const SAVED_ID: &str = "0a1b2c3d4e5f";

    fn key_of_node(node: &str) -> HostKey {
        quality::host_key(Identity::Node(node))
    }

    fn hosts() -> Hosts {
        let saved = SavedHost {
            id: SAVED_ID.into(),
            key: SAVED_KEY,
            name: None,
        };
        Hosts {
            known: vec![
                Known::tailscale(NODE_STUDIO, "Studio Mac"),
                Known::tailscale(NODE_LAPTOP, "Laptop"),
                Known::saved(&saved),
            ],
            notes: Vec::new(),
        }
    }

    fn auto(priority: u8) -> HostSettings {
        HostSettings {
            mode: Mode::Auto,
            scale_permille: 1000,
            priority,
            max_fps: 0,
            max_bitrate_kbps: 0,
            reduce_audio: true,
            filter: Filter::Auto,
        }
    }

    fn manual() -> HostSettings {
        HostSettings {
            mode: Mode::Manual,
            scale_permille: 700,
            priority: 2,
            max_fps: 60,
            max_bitrate_kbps: 0,
            reduce_audio: false,
            filter: Filter::Sharp,
        }
    }

    fn entry(node: &str, settings: HostSettings, notices_off: bool) -> HostEntry {
        HostEntry {
            key: key_of_node(node),
            settings,
            notices_off,
        }
    }

    /// The file as the app leaves it after sessions with three devices: the oldest first.
    fn save_sessions(root: &Root) {
        quality::update(&root.0, |file| {
            file.default = Some(DefaultEntry {
                mode: Mode::Auto,
                priority: 4,
                reduce_audio: true,
            });
            file.set(entry(GONE, auto(4), false));
            file.set(entry(NODE_STUDIO, manual(), true));
            file.set(entry(NODE_LAPTOP, auto(0), false));
        })
        .unwrap();
    }

    fn said(root: &Root, words: &[&str]) -> Result<String, String> {
        said_with(root, INSTALLED, hosts, words)
    }

    fn said_with(
        root: &Root,
        place: (bool, bool),
        listed: impl FnOnce() -> Hosts,
        words: &[&str],
    ) -> Result<String, String> {
        let command = parse(words).map_err(str::to_owned)?;
        let mut output = Vec::new();
        run_in(place, || Ok(root.0.clone()), listed, command, &mut output)?;
        Ok(String::from_utf8(output).unwrap())
    }

    #[test]
    fn the_words_are_a_view_a_default_or_a_reset() {
        let show = Command::Show { json: false };
        assert_eq!(parse(&[]), Ok(show));
        assert_eq!(parse(&["--json"]), Ok(Command::Show { json: true }));
        assert_eq!(
            parse(&["default", "manual"]),
            Ok(Command::Default {
                mode: Mode::Manual,
                priority: None
            })
        );
        assert_eq!(
            parse(&["default", "auto", "--priority", "4"]),
            Ok(Command::Default {
                mode: Mode::Auto,
                priority: Some(4)
            })
        );
        assert_eq!(parse(&["reset", "--all"]), Ok(Command::Reset(Target::All)));
        // A nickname may hold blanks; the shell split it at them.
        assert_eq!(
            parse(&["reset", "Studio", "Mac"]),
            Ok(Command::Reset(Target::Device("Studio Mac".into())))
        );
        for words in [
            vec!["default"],
            vec!["default", "Auto"],
            vec!["default", "auto", "--priority"],
            vec!["default", "auto", "--priority", "5"],
            vec!["default", "auto", "--priority", "-1"],
            vec!["default", "auto", "4"],
            vec!["reset"],
            vec!["reset", "--everything"],
            vec!["reset", "--all", "x"],
            vec!["--json", "x"],
            vec!["scale", "50"],
        ] {
            assert_eq!(parse(&words), Err(USAGE), "{words:?}");
        }
    }

    /// The view names each device by what this computer lists it as, newest first, says what
    /// is not listed, and prints neither a key nor an address.
    #[test]
    fn the_view_names_devices_and_prints_no_key_or_address() {
        let root = Root::new();
        save_sessions(&root);
        let shown = said(&root, &[]).unwrap();
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines,
            [
                "Default: Automatic, favouring quality",
                "Laptop: Automatic, favouring performance",
                "Studio Mac: Manual, 70 %, up to 60 fps, notices off",
                "a device no longer listed: Automatic, favouring quality",
            ]
        );
        for key in [GONE, NODE_STUDIO, NODE_LAPTOP] {
            assert!(!shown.contains(&key_of_node(key).to_hex()), "{shown}");
        }
    }

    #[test]
    fn a_device_listed_as_an_unnamed_saved_pairing_is_named_by_its_id() {
        let root = Root::new();
        let saved = HostEntry {
            key: quality::host_key(Identity::LanKey(&SAVED_KEY)),
            settings: auto(2),
            notices_off: false,
        };
        quality::update(&root.0, |file| file.set(saved)).unwrap();
        let shown = said(&root, &[]).unwrap();
        assert!(
            shown.contains(&format!("(unnamed host {SAVED_ID}): Automatic, balanced")),
            "{shown}"
        );
    }

    #[test]
    fn with_nothing_remembered_the_view_says_the_built_in_default() {
        let root = Root::new();
        assert_eq!(
            said(&root, &[]).unwrap(),
            "Default: Manual, priority 2 (built in)\nNo device has remembered quality settings.\n"
        );
    }

    /// Devices that could not be listed are not "no longer listed": the view says it could
    /// not tell.
    #[test]
    fn a_view_says_what_it_could_not_list() {
        let root = Root::new();
        save_sessions(&root);
        let unread = || Hosts {
            known: Vec::new(),
            notes: vec![TAILSCALE_UNREAD],
        };
        let shown = said_with(&root, INSTALLED, unread, &[]).unwrap();
        assert!(shown.ends_with(&format!("{TAILSCALE_UNREAD}\n")), "{shown}");
    }

    #[test]
    fn the_script_form_is_versioned_and_holds_no_key() {
        let root = Root::new();
        save_sessions(&root);
        let shown = said(&root, &["--json"]).unwrap();
        let json: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["readable"], true);
        assert_eq!(json["default"]["mode"], "auto");
        assert_eq!(json["default"]["priority"], 4);
        let hosts = json["hosts"].as_array().unwrap();
        assert_eq!(hosts.len(), 3);
        assert_eq!(hosts[0]["name"], "Laptop");
        assert_eq!(hosts[1]["name"], "Studio Mac");
        assert_eq!(hosts[1]["mode"], "manual");
        assert_eq!(hosts[1]["scale_permille"], 700);
        assert_eq!(hosts[1]["max_fps"], 60);
        assert_eq!(hosts[1]["notices_off"], true);
        assert_eq!(hosts[2]["name"], serde_json::Value::Null);
        for key in [GONE, NODE_STUDIO, NODE_LAPTOP] {
            assert!(!shown.contains(&key_of_node(key).to_hex()), "{shown}");
        }
    }

    /// A file that cannot be read is shown as such, and nothing that would change it does:
    /// each answers once, the bytes stay.
    #[test]
    fn a_file_that_cannot_be_read_is_shown_and_not_changed_by_a_default_or_one_reset() {
        let root = Root::new();
        let damaged = b"not a quality file".to_vec();
        fs::write(root.file(), &damaged).unwrap();
        let shown = said(&root, &[]).unwrap();
        assert!(shown.starts_with(UNREADABLE), "{shown}");
        assert!(shown.contains("Default: Manual, priority 2 (built in)"));
        assert!(said(&root, &["--json"])
            .unwrap()
            .contains("\"readable\": false"));
        for words in [vec!["default", "manual"], vec!["reset", "Studio", "Mac"]] {
            assert_eq!(said(&root, &words), Err(UNREADABLE_NOT_CHANGED.to_owned()));
            assert_eq!(root.bytes(), damaged, "{words:?}");
        }
    }

    #[test]
    fn reset_all_replaces_a_file_that_cannot_be_read_and_says_so() {
        let root = Root::new();
        fs::write(root.file(), b"not a quality file").unwrap();
        assert_eq!(
            said(&root, &["reset", "--all"]).unwrap(),
            format!("{REPLACED}\n")
        );
        let file = quality::load(&root.0);
        assert!(!file.is_unreadable() && file.hosts.is_empty() && file.default.is_none());
    }

    /// The spec's test: the host's entry and its notice choice go, every other host's entry
    /// and the default stay.
    #[test]
    fn a_reset_removes_the_hosts_entry_and_notice_choice_and_nothing_else() {
        let root = Root::new();
        save_sessions(&root);
        let before = quality::load(&root.0);
        let answer = said(&root, &["reset", "studio", "mac"]).unwrap();
        assert_eq!(
            answer,
            "Reset: Studio Mac starts from the default again, and its notice choice is cleared.\n"
        );
        let after = quality::load(&root.0);
        assert!(after.get(&key_of_node(NODE_STUDIO)).is_none());
        assert_eq!(after.default, before.default);
        for node in [GONE, NODE_LAPTOP] {
            let key = key_of_node(node);
            assert_eq!(after.get(&key), before.get(&key), "{node}");
        }
        // The device is remembered again from scratch: no notice choice came back.
        quality::update(&root.0, |file| {
            file.set(entry(NODE_STUDIO, manual(), false))
        })
        .unwrap();
        assert!(
            !quality::load(&root.0)
                .get(&key_of_node(NODE_STUDIO))
                .unwrap()
                .notices_off
        );
    }

    #[test]
    fn a_reset_of_a_device_with_no_entry_writes_nothing() {
        let root = Root::new();
        quality::update(&root.0, |file| {
            file.set(entry(NODE_STUDIO, manual(), false))
        })
        .unwrap();
        let before = root.bytes();
        assert_eq!(
            said(&root, &["reset", "Laptop"]).unwrap(),
            "Laptop has no remembered quality settings.\n"
        );
        // A saved pairing is reached by the beginning of its id.
        assert_eq!(
            said(&root, &["reset", &SAVED_ID[..6]]).unwrap(),
            format!("(unnamed host {SAVED_ID}) has no remembered quality settings.\n")
        );
        assert_eq!(root.bytes(), before);
    }

    #[test]
    fn a_device_is_named_by_its_name_in_any_case_or_by_the_beginning_of_its_pairing_id() {
        let listed = hosts();
        let names = |typed: &str| -> Vec<&str> {
            listed
                .matching(typed)
                .iter()
                .map(|known| known.name.as_str())
                .collect()
        };
        assert_eq!(names("STUDIO MAC"), ["Studio Mac"]);
        assert_eq!(names("0a1b"), [format!("(unnamed host {SAVED_ID})")]);
        // Too short to be an id, and not a name.
        assert!(names("0a1").is_empty());
        // An entry for no listed device has no name to be reset by.
        assert!(names(words::DEVICE_NO_LONGER_LISTED).is_empty());
        assert!(names("node-studio").is_empty());
    }

    fn saved(id: &str, key_byte: u8, name: Option<&str>) -> Known {
        Known::saved(&SavedHost {
            id: id.into(),
            key: [key_byte; 44],
            name: name.map(str::to_owned),
        })
    }

    fn saved_entry(key_byte: u8) -> HostEntry {
        HostEntry {
            key: quality::host_key(Identity::LanKey(&[key_byte; 44])),
            settings: auto(1),
            notices_off: false,
        }
    }

    /// `devices forget`'s rule: a word that names more than one device resets none of them.
    #[test]
    fn a_word_that_names_more_than_one_device_resets_none() {
        let root = Root::new();
        quality::update(&root.0, |file| {
            file.set(entry(NODE_STUDIO, manual(), true));
            file.set(entry(NODE_LAPTOP, auto(0), false));
            file.set(saved_entry(1));
            file.set(saved_entry(2));
        })
        .unwrap();
        let before = root.bytes();
        let twins = || Hosts {
            known: vec![
                Known::tailscale(NODE_STUDIO, "Desk"),
                Known::tailscale(NODE_LAPTOP, "desk"),
            ],
            notes: Vec::new(),
        };
        let refused = said_with(&root, INSTALLED, twins, &["reset", "DESK"]).unwrap_err();
        assert_eq!(
            refused,
            "DESK matches more than one device: Desk, desk. Use a longer id."
        );
        let pairings = || Hosts {
            known: vec![
                saved("0a1b2c3d4e5f", 1, None),
                saved("0a1b99999999", 2, None),
            ],
            notes: Vec::new(),
        };
        let refused = said_with(&root, INSTALLED, pairings, &["reset", "0a1b"]).unwrap_err();
        assert_eq!(
            refused,
            "0a1b matches more than one device: 0a1b2c3d4e5f, 0a1b99999999. Use a longer id."
        );
        assert_eq!(root.bytes(), before);
        // A longer id names one of them.
        said_with(&root, INSTALLED, pairings, &["reset", "0a1b2c"]).unwrap();
        let after = quality::load(&root.0);
        assert!(after.get(&key_of_node(NODE_STUDIO)).is_some());
        assert!(after.get(&key_of_node(NODE_LAPTOP)).is_some());
        assert!(after.get(&saved_entry(1).key).is_none());
        assert!(after.get(&saved_entry(2).key).is_some());
    }

    /// One computer listed over Tailscale and as a saved pairing is two keys and one device.
    #[test]
    fn a_computer_listed_twice_is_reset_whole_and_the_answer_counts_its_entries() {
        let root = Root::new();
        quality::update(&root.0, |file| {
            file.set(entry(NODE_STUDIO, manual(), true));
            file.set(saved_entry(1));
            file.set(entry(NODE_LAPTOP, auto(0), false));
        })
        .unwrap();
        let both = || Hosts {
            known: vec![
                Known::tailscale(NODE_STUDIO, "Studio Mac"),
                saved("0a1b2c3d4e5f", 1, Some("Studio Mac")),
                Known::tailscale(NODE_LAPTOP, "Laptop"),
            ],
            notes: Vec::new(),
        };
        let answer = said_with(&root, INSTALLED, both, &["reset", "studio", "mac"]).unwrap();
        assert_eq!(
            answer,
            "Reset: Studio Mac starts from the default again, and its notice choice is cleared (2 entries reset).\n"
        );
        let after = quality::load(&root.0);
        assert_eq!(after.hosts.len(), 1);
        assert!(after.get(&key_of_node(NODE_LAPTOP)).is_some());
    }

    #[test]
    fn a_name_that_matches_no_device_says_so_and_what_could_not_be_listed() {
        let root = Root::new();
        save_sessions(&root);
        let before = root.bytes();
        let unread = || Hosts {
            known: Vec::new(),
            notes: vec![TAILSCALE_UNREAD],
        };
        let refused = said_with(&root, INSTALLED, unread, &["reset", "Ghost"]).unwrap_err();
        assert!(
            refused.starts_with("No listed device is called Ghost."),
            "{refused}"
        );
        assert!(refused.ends_with(TAILSCALE_UNREAD), "{refused}");
        assert_eq!(root.bytes(), before);
    }

    #[test]
    fn reset_all_removes_every_entry_and_keeps_the_default() {
        let root = Root::new();
        save_sessions(&root);
        said(&root, &["reset", "--all"]).unwrap();
        let after = quality::load(&root.0);
        assert!(after.hosts.is_empty());
        assert_eq!(
            after.default,
            Some(DefaultEntry {
                mode: Mode::Auto,
                priority: 4,
                reduce_audio: true
            })
        );
        // Nothing left to reset is not written again.
        let bytes = root.bytes();
        assert_eq!(
            said(&root, &["reset", "--all"]).unwrap(),
            "No device has remembered quality settings.\n"
        );
        assert_eq!(root.bytes(), bytes);
    }

    #[test]
    fn a_default_keeps_the_devices_and_its_priority_unless_one_is_given() {
        let root = Root::new();
        save_sessions(&root);
        let before = quality::load(&root.0);
        let answer = said(&root, &["default", "manual"]).unwrap();
        assert_eq!(
            answer,
            "Saved: a device with no remembered settings starts as Manual, priority 4 in the RDX app's next session.\n"
        );
        let after = quality::load(&root.0);
        assert_eq!(after.hosts, before.hosts);
        assert_eq!(
            after.default,
            Some(DefaultEntry {
                mode: Mode::Manual,
                priority: 4,
                reduce_audio: false
            })
        );
        said(&root, &["default", "auto", "--priority", "1"]).unwrap();
        assert_eq!(
            quality::load(&root.0).default,
            Some(DefaultEntry {
                mode: Mode::Auto,
                priority: 1,
                reduce_audio: true
            })
        );
    }

    #[test]
    fn a_first_default_starts_from_the_built_in_priority() {
        let root = Root::new();
        said(&root, &["default", "auto"]).unwrap();
        assert_eq!(
            quality::load(&root.0).default.unwrap().priority,
            BUILT_IN_PRIORITY
        );
    }

    /// A save makes no folder: the channel's folder is the pairing store's to make.
    #[test]
    fn a_save_where_rdx_has_no_folder_yet_says_so_and_makes_none() {
        let root = Root::new();
        let absent = Root(root.0.join("absent"));
        for words in [vec!["default", "auto"], vec!["reset", "--all"]] {
            let outcome = said(&absent, &words);
            // Nothing is remembered where there is no folder, so a reset has nothing to do.
            if words[0] == "default" {
                assert_eq!(outcome, Err(NO_FOLDER.to_owned()));
            } else {
                assert_eq!(
                    outcome,
                    Ok("No device has remembered quality settings.\n".to_owned())
                );
            }
            assert!(!absent.0.exists());
        }
    }

    /// The spec's "must fail when": the file is touched while `RDX_STATE_DIR` is set. An
    /// isolated run and a build without the app are turned away before the folder, the
    /// devices or the file are looked at, for every form.
    #[test]
    fn an_isolated_run_and_a_build_without_the_app_read_and_save_nothing() {
        let root = Root::new();
        save_sessions(&root);
        let before = root.bytes();
        let forms: [&[&str]; 6] = [
            &[],
            &["--json"],
            &["default", "manual"],
            &["default", "auto", "--priority", "0"],
            &["reset", "Laptop"],
            &["reset", "--all"],
        ];
        for (place, refusal) in [
            ((true, true), ISOLATED),
            ((true, false), ISOLATED),
            ((false, false), NO_APP),
        ] {
            for words in forms {
                let mut output = Vec::new();
                let command = parse(words).unwrap();
                let answer = run_in(
                    place,
                    || -> io::Result<PathBuf> { panic!("the folder was looked for") },
                    || -> Hosts { panic!("the devices were listed") },
                    command,
                    &mut output,
                );
                assert_eq!(answer, Err(refusal.to_owned()), "{place:?} {words:?}");
                assert!(output.is_empty());
            }
        }
        assert_eq!(root.bytes(), before);
    }

    /// Only the forms that name a device list the devices, so a default or a reset of all
    /// never waits for Tailscale.
    #[test]
    fn only_a_view_and_a_reset_of_one_device_list_the_devices() {
        let root = Root::new();
        for words in [vec!["default", "auto"], vec!["reset", "--all"]] {
            let answer = said_with(
                &root,
                INSTALLED,
                || panic!("the devices were listed"),
                &words,
            );
            assert!(answer.is_ok(), "{words:?}");
        }
    }

    #[test]
    fn a_row_id_names_the_key_its_sessions_save_under() {
        let handle = [0xab; 16];
        let lan_key = quality::host_key(Identity::LanKey(&SAVED_KEY));
        let lan = [(handle, lan_key)];
        let row = |id: &str| key_of(id, &lan);
        assert_eq!(
            row(&format!("tailscale:{NODE_STUDIO}")),
            Some(key_of_node(NODE_STUDIO))
        );
        assert_eq!(row(&format!("lan:{}", "ab".repeat(16))), Some(lan_key));
        // A saved computer the store does not list, and ids of no device row.
        assert_eq!(row(&format!("lan:{}", "cd".repeat(16))), None);
        assert_eq!(row("lan:abc"), None);
        assert_eq!(row(&format!("lan:{}", "zz".repeat(16))), None);
        assert_eq!(row("id-Synthetic"), None);
    }

    /// A session's host proves a `PeerIdentity`, and the app keys its settings on
    /// `Identity::from(&PeerIdentity)`: the key this command computes for a listed Tailscale
    /// machine must be that one. (The LAN key has no public constructor of a `PeerIdentity`
    /// from outside `rdx_session`, so it has no such test here.)
    #[test]
    fn a_tailscale_machines_key_is_the_one_its_session_saves_under() {
        let peer = rdx_session::PeerIdentity::Tailscale(
            rdx_session::NodeId::try_from(NODE_STUDIO.to_owned()).unwrap(),
        );
        assert_eq!(
            quality::host_key(Identity::from(&peer)),
            Known::tailscale(NODE_STUDIO, "Studio Mac").key
        );
    }

    #[test]
    fn the_pane_reads_nothing_where_it_is_turned_away() {
        let root = Root::new();
        save_sessions(&root);
        let id = format!("tailscale:{NODE_STUDIO}");
        let read = || Some(Arc::new(Loaded::read(root.0.clone())));
        assert!(line_for(INSTALLED, read, &id).is_some());
        for place in [(true, true), (true, false), (false, false)] {
            let line = line_for(place, || panic!("the file was read"), &id);
            assert_eq!(line, None, "{place:?}");
        }
    }

    /// Pairings that could not be read are not "no pairings": a view made without them is read
    /// again at the next render, so a saved computer's line comes once they can be read.
    #[test]
    fn a_view_made_without_the_pairings_is_read_again() {
        let root = Root::new();
        save_sessions(&root);
        assert!(!Loaded::read_with(root.0.clone(), None).is_current());
        assert!(Loaded::read_with(root.0.clone(), Some(Vec::new())).is_current());
    }

    #[test]
    fn the_pane_shows_a_devices_line_only_where_it_has_an_entry() {
        let root = Root::new();
        save_sessions(&root);
        let view = Loaded::read(root.0.clone());
        let line = |node: &str| line_in(&view, &format!("tailscale:{node}"));
        assert_eq!(
            line(NODE_STUDIO).as_deref(),
            Some("Manual, 70 %, up to 60 fps, notices off")
        );
        assert_eq!(
            line(NODE_LAPTOP).as_deref(),
            Some("Automatic, favouring performance")
        );
        assert_eq!(line("node-never-joined"), None);
    }

    /// The pane reads the file again when it changed under it, as when a session of the app
    /// saved, and not before.
    #[test]
    fn the_pane_notices_a_file_saved_since_it_was_read() {
        let root = Root::new();
        let view = Loaded::read(root.0.clone());
        assert!(view.is_current());
        save_sessions(&root);
        assert!(!view.is_current());
        let fresh = Loaded::read(root.0.clone());
        assert!(fresh.is_current());
        assert!(line_in(&fresh, &format!("tailscale:{NODE_LAPTOP}")).is_some());
    }

    /// A rewrite that keeps the size is told by its modification time alone. The time is set
    /// outright, so no test waits on the clock.
    #[test]
    fn the_pane_notices_a_same_size_rewrite_with_a_new_modification_time() {
        let root = Root::new();
        save_sessions(&root);
        let view = Loaded::read(root.0.clone());
        assert!(view.is_current());
        let bytes = root.bytes();
        let saved_at = fs::metadata(root.file()).unwrap().modified().unwrap();
        fs::write(root.file(), &bytes).unwrap();
        let file = fs::File::options().write(true).open(root.file()).unwrap();
        file.set_modified(saved_at).unwrap();
        assert!(view.is_current(), "same size, same time");
        file.set_modified(saved_at + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(root.bytes().len(), bytes.len());
        assert!(!view.is_current());
    }
}
