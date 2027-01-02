//! The owner's devices that tried to reach this host over Tailscale and were refused.
//!
//! The list is for a person to read on the host. It decides nothing, so a list that is lost
//! or cannot be read costs only what it showed.
//!
//! Only the host of a channel saves it. Every device of the owner that lists its hosts asks
//! each of them for its status again and again, and each such check from a refused device is
//! a change to the list, so the list is small, forgets, and is saved seldom.
//!
//! A host that cannot have the list's directory keeps no list until it can. What a command
//! shows meanwhile is the list as an earlier host left it: the devices that this host
//! refused since are missing from it, and one that it let in since is still on it.
#[cfg(feature = "host")]
use super::off_loop;
#[cfg(feature = "host")]
use crate::access::{PeerView, Refusal};
use crate::{access::Asked, lan::sibling, peer_name, NodeId};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(feature = "host")]
use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

pub(super) const FILE_NAME: &str = "tailscale-asked.json";
const SCHEMA_VERSION: u8 = 1;
/// The devices kept. An owner has a handful, and the list must stay small enough to read.
const MAX_DEVICES: usize = 16;
/// A Tailscale device has one address of each family.
const MAX_ADDRESSES: usize = 2;
/// Room for [`MAX_DEVICES`] devices with the longest node id and name there can be.
const LIMIT: usize = 16 * 1024;
/// How long a device that did not try again stays listed, in seconds.
const KEPT: u64 = 30 * 24 * 60 * 60;
/// The least time between two saves, however many devices try in between.
#[cfg(feature = "host")]
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    devices: Vec<Asked>,
}

/// The installed channel's list, without the devices that last tried longer ago than the list
/// keeps one. None was kept yet when it is empty. An error when there is something in the
/// list's place that this program did not write.
pub fn asked() -> io::Result<Vec<Asked>> {
    asked_in(&sibling::channel_directory()?, today())
}

/// What the list saved in `directory` shows on the day `today`. A host takes a device that
/// did not try again off the list only when it next changes the list or starts, so the saved
/// list can still name devices that it no longer keeps.
fn asked_in(directory: &Path, today: u64) -> io::Result<Vec<Asked>> {
    let mut devices = read_in(directory)?;
    devices.retain(|device| is_kept(device, today));
    Ok(devices)
}

/// Whether the list still keeps a device on the day `today`.
fn is_kept(device: &Asked, today: u64) -> bool {
    today.saturating_sub(device.last_asked) <= KEPT
}

/// Everything in the list saved in `directory`, whenever its devices last tried.
fn read_in(directory: &Path) -> io::Result<Vec<Asked>> {
    match sibling::read_private(directory, FILE_NAME, LIMIT)? {
        None => Ok(Vec::new()),
        Some(bytes) => parse(&bytes).ok_or_else(|| io::ErrorKind::InvalidData.into()),
    }
}

/// The devices in a saved list, or None when this program did not write it.
fn parse(bytes: &[u8]) -> Option<Vec<Asked>> {
    let document: Document = serde_json::from_slice(bytes).ok()?;
    let is_ours =
        document.schema_version == SCHEMA_VERSION && document.devices.len() <= MAX_DEVICES;
    is_ours.then(|| document.devices.into_iter().filter_map(shown).collect())
}

/// A saved device as it may be shown to a person. The file is this user's, but what is in it
/// goes to a terminal, so it is held to the rules it was saved by: a device whose node id is
/// not one is left out, and a name that is not one is dropped.
fn shown(mut device: Asked) -> Option<Asked> {
    NodeId::try_from(device.node.clone()).ok()?;
    device.name = device.name.filter(|name| peer_name::accept(name).is_some());
    device.addresses.truncate(MAX_ADDRESSES);
    Some(device)
}

/// Lists a device that the host just refused. Returns at once.
#[cfg(feature = "host")]
pub(crate) fn note_refused(peer: &PeerView, reason: Refusal) {
    note(Change::Refused(peer.clone(), reason));
}

/// Takes a device that the host just let in off the list. Returns at once.
#[cfg(feature = "host")]
pub(crate) fn note_admitted(node: &NodeId) {
    note(Change::Admitted(node.as_str().to_owned()));
}

/// Takes the devices that the list no longer keeps out of the saved list, for a host that
/// starts. They are otherwise dropped with the next device that is refused or let in, and on
/// a host that none reaches over Tailscale that never comes, while what is saved of a device
/// is its name and its addresses. Returns at once.
#[cfg(feature = "host")]
pub(super) fn forget_old() {
    note(Change::Aged);
}

#[cfg(feature = "host")]
enum Change {
    Refused(PeerView, Refusal),
    Admitted(String),
    /// Nothing but the time that passed since the list was last changed.
    Aged,
}

/// Hands a change to the installed list. An admission and a host's start run on the thread
/// that serves connections, so the lock and the disk are waited for on another one. A change
/// that came too soon after the last save is saved when the rest of the interval has passed,
/// by a timer of the runtime that the host stops with. A host that stops before then calls
/// [`flush`].
#[cfg(feature = "host")]
fn note(change: Change) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let timer = runtime.clone();
    runtime.spawn_blocking(move || {
        let Some(ledger) = installed() else {
            return;
        };
        let Some(wait) = ledger.note(change, Instant::now(), today()) else {
            return;
        };
        timer.spawn(async move {
            tokio::time::sleep(wait).await;
            let save = move || ledger.save_waiting(Instant::now());
            let _ = tokio::task::spawn_blocking(save).await;
        });
    });
}

/// Saves what the installed list still held back for the rest of an interval. A host calls it
/// as it stops, once it takes no more connections: the timer that would have saved it ends
/// with the host's runtime. The save runs away from the calling thread and is waited for no
/// longer than `wait`, which is as long as the calling host lets the disk hold up its stop.
/// A save that is still going then may be lost with the process, and so is what waited in a
/// host that is ended without stopping: at most the refused devices of its last minute.
#[cfg(feature = "host")]
pub async fn flush(wait: Duration) {
    let save = || {
        if let Some(ledger) = INSTALLED.ledger.get() {
            ledger.flush(Instant::now());
        }
    };
    let _ = off_loop(tokio::time::Instant::now() + wait, save).await;
}

fn today() -> u64 {
    let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH);
    since_1970.map_or(0, |elapsed| elapsed.as_secs())
}

/// The one list of this process.
#[cfg(feature = "host")]
static INSTALLED: Installed = Installed::new();

/// The one list of this process, or None while it has no place to be kept.
#[cfg(feature = "host")]
fn installed() -> Option<&'static Ledger> {
    INSTALLED.open(Instant::now(), sibling::create_channel_directory)
}

/// The list of one process, from when its directory was there to keep it in.
#[cfg(feature = "host")]
struct Installed {
    ledger: OnceLock<Ledger>,
    /// When the directory was last asked for and not had.
    failed_at: Mutex<Option<Instant>>,
}

#[cfg(feature = "host")]
impl Installed {
    const fn new() -> Self {
        Self {
            ledger: OnceLock::new(),
            failed_at: Mutex::new(None),
        }
    }

    /// The list, kept in the directory that `place` gives. Only a directory that was had is
    /// kept: one that could not be had as the host started, while the system was busy, is
    /// asked for again, or the host would list nobody for as long as it runs. It is asked
    /// for no sooner than [`SAVE_INTERVAL`] after the try before, because every check from
    /// a refused device comes here and a try can walk the whole path to the directory.
    /// What was refused meanwhile is not listed.
    fn open(&self, now: Instant, place: impl FnOnce() -> io::Result<PathBuf>) -> Option<&Ledger> {
        if let Some(ledger) = self.ledger.get() {
            return Some(ledger);
        }
        // Held across the try, so that changes that come together make one. The lock
        // guards a time that is whole whenever it is set, so a poisoned one is still good.
        let mut failed_at = self
            .failed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let is_too_soon = |failed: Instant| now.saturating_duration_since(failed) < SAVE_INTERVAL;
        if failed_at.is_some_and(is_too_soon) {
            return None;
        }
        match place() {
            Ok(directory) => Some(self.ledger.get_or_init(|| Ledger::new(directory))),
            Err(_) => {
                *failed_at = Some(now);
                None
            }
        }
    }
}

/// The list as its one writer holds it between saves.
#[cfg(feature = "host")]
struct Ledger {
    directory: PathBuf,
    /// Held from the reading of the file until it is replaced. Admissions end at the same
    /// time, and each would otherwise save what it read without the other's change.
    state: Mutex<State>,
}

#[cfg(feature = "host")]
#[derive(Default)]
struct State {
    /// None until the file was read. After that this is the list, and the file follows it.
    devices: Option<Vec<Asked>>,
    is_unsaved: bool,
    saved_at: Option<Instant>,
    /// Whether a caller was told to wait and then call [`Ledger::save_waiting`], and nothing
    /// was saved since. A caller that never comes back must not keep later ones from being
    /// told: every save ends the wait.
    is_save_waiting: bool,
}

#[cfg(feature = "host")]
impl State {
    /// When the next save may be made, while that is still to come.
    fn held_until(&self, now: Instant) -> Option<Instant> {
        let due = self.saved_at.map(|saved| saved + SAVE_INTERVAL);
        due.filter(|due| *due > now)
    }
}

#[cfg(feature = "host")]
impl Ledger {
    fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            state: Mutex::default(),
        }
    }

    /// Makes `change` to the list and saves it, unless it was saved less than
    /// [`SAVE_INTERVAL`] ago. Then the first caller is told how long to wait before it calls
    /// [`Ledger::save_waiting`], and later callers are told nothing: their changes go with
    /// that one save.
    fn note(&self, change: Change, now: Instant, today: u64) -> Option<Duration> {
        // The lock guards a list that is whole after every change, so one left by a caller
        // that panicked is still good.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // A list that cannot be read starts again empty, and the next save replaces it.
        let read = || read_in(&self.directory).unwrap_or_default();
        let is_changed = apply(state.devices.get_or_insert_with(read), change, today);
        state.is_unsaved |= is_changed;
        if !state.is_unsaved {
            return None;
        }
        match state.held_until(now) {
            None => self.save(&mut state, now),
            Some(due) if !state.is_save_waiting => {
                state.is_save_waiting = true;
                return Some(due - now);
            }
            Some(_) => {}
        }
        None
    }

    /// Saves what [`Ledger::note`] held back, for the caller it told to wait. One that comes
    /// back after a later save finds a new interval running, which is not its own to end.
    fn save_waiting(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.is_unsaved && state.held_until(now).is_none() {
            self.save(&mut state, now);
        }
    }

    /// Saves what [`Ledger::note`] held back without waiting out the interval, for a host
    /// that stops.
    fn flush(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.is_unsaved {
            self.save(&mut state, now);
        }
    }

    fn save(&self, state: &mut State, now: Instant) {
        // A save that fails counts against the interval too, and is tried again with the
        // next change: a disk that refuses must not be asked on every admission.
        state.saved_at = Some(now);
        state.is_save_waiting = false;
        let document = Document {
            schema_version: SCHEMA_VERSION,
            devices: state.devices.clone().unwrap_or_default(),
        };
        let saved = serde_json::to_vec(&document)
            .map_err(io::Error::from)
            .and_then(|bytes| sibling::replace(&self.directory, FILE_NAME, &bytes));
        state.is_unsaved = saved.is_err();
    }
}

/// Makes `change` to `devices` and drops what the list no longer keeps. Whether anything
/// changed.
#[cfg(feature = "host")]
fn apply(devices: &mut Vec<Asked>, change: Change, today: u64) -> bool {
    let before = devices.len();
    devices.retain(|device| is_kept(device, today));
    let is_listed = match change {
        Change::Aged => false,
        Change::Admitted(node) => {
            devices.retain(|device| device.node != node);
            false
        }
        Change::Refused(peer, reason) => {
            list(devices, peer, reason, today);
            true
        }
    };
    is_listed || devices.len() != before
}

/// Lists a refused device, in the place of what was kept of it, and makes room for it by
/// dropping the device that tried longest ago.
#[cfg(feature = "host")]
fn list(devices: &mut Vec<Asked>, peer: PeerView, reason: Refusal, today: u64) {
    let node = peer.node.as_str();
    let known = devices.iter().position(|device| device.node == node);
    let first_asked = known.map_or(today, |index| devices.remove(index).first_asked);
    devices.push(Asked {
        node: node.to_owned(),
        name: peer.name,
        addresses: peer.addresses.into_iter().take(MAX_ADDRESSES).collect(),
        first_asked,
        last_asked: today,
        reason,
        os: peer.os,
    });
    if devices.len() > MAX_DEVICES {
        let tries = devices.iter().enumerate();
        let oldest = tries.min_by_key(|(_, device)| device.last_asked);
        let oldest = oldest.map_or(0, |(index, _)| index);
        devices.remove(oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        access::{Capability, DeviceOs, PeerStanding},
        lan::sibling::PrivateTestDirectory,
    };
    use serde_json::json;

    /// A day in 2026, in seconds since 1970.
    const TODAY: u64 = 1_790_000_000;

    fn peer(node: &str) -> PeerView {
        PeerView {
            node: NodeId::try_from(node.to_owned()).unwrap(),
            name: Some("Synthetic viewer".into()),
            addresses: ["192.0.2.10", "2001:db8::10", "198.51.100.10"]
                .map(|address| address.parse().unwrap())
                .to_vec(),
            capability: Capability::Absent,
            standing: PeerStanding::SameOwnerUntagged,
            os: Some(DeviceOs::Ios),
        }
    }

    fn refused(node: &str) -> Change {
        Change::Refused(peer(node), Refusal::NotGranted)
    }

    fn listed(directory: &PrivateTestDirectory) -> Vec<String> {
        let devices = read_in(directory.path()).unwrap();
        devices.into_iter().map(|device| device.node).collect()
    }

    #[test]
    fn a_device_that_tries_again_is_listed_once_until_it_is_let_in() {
        let directory = PrivateTestDirectory::new();
        let ledger = Ledger::new(directory.path().to_path_buf());
        let now = Instant::now();
        ledger.note(refused("node-a"), now, TODAY);
        let again = Change::Refused(peer("node-a"), Refusal::GrantNotUnderstood);
        ledger.note(again, now + SAVE_INTERVAL, TODAY + 60);
        let expected = Asked {
            node: "node-a".into(),
            name: Some("Synthetic viewer".into()),
            addresses: vec![
                "192.0.2.10".parse().unwrap(),
                "2001:db8::10".parse().unwrap(),
            ],
            first_asked: TODAY,
            last_asked: TODAY + 60,
            reason: Refusal::GrantNotUnderstood,
            os: Some(DeviceOs::Ios),
        };
        assert!(read_in(directory.path()).unwrap() == [expected]);
        let admitted = Change::Admitted("node-a".into());
        ledger.note(admitted, now + 2 * SAVE_INTERVAL, TODAY + 120);
        assert!(listed(&directory).is_empty());
    }

    #[test]
    fn the_list_keeps_the_devices_that_tried_last_and_forgets_old_tries() {
        let directory = PrivateTestDirectory::new();
        let ledger = Ledger::new(directory.path().to_path_buf());
        let now = Instant::now();
        for index in 0..=MAX_DEVICES as u32 {
            let (at, today) = (now + index * SAVE_INTERVAL, TODAY + u64::from(index));
            ledger.note(refused(&format!("node-{index}")), at, today);
        }
        let kept: Vec<String> = (1..=MAX_DEVICES)
            .map(|index| format!("node-{index}"))
            .collect();
        assert_eq!(listed(&directory), kept);
        // The oldest of them tried at TODAY + 1.
        let later = now + 20 * SAVE_INTERVAL;
        ledger.note(refused("node-late"), later, TODAY + 1 + KEPT);
        assert_eq!(listed(&directory).len(), MAX_DEVICES);
        ledger.note(
            refused("node-later"),
            later + SAVE_INTERVAL,
            TODAY + 17 + KEPT,
        );
        assert_eq!(listed(&directory), ["node-late", "node-later"]);
    }

    #[test]
    fn the_fullest_list_there_can_be_is_still_one_this_program_reads() {
        let directory = PrivateTestDirectory::new();
        let ledger = Ledger::new(directory.path().to_path_buf());
        let now = Instant::now();
        for index in 0..MAX_DEVICES as u32 {
            let node = format!("{index:0>256}");
            let peer = PeerView {
                node: NodeId::try_from(node).unwrap(),
                name: peer_name::shape(&"\u{1d4b3}".repeat(peer_name::MAX_CHARS)),
                addresses: vec!["2001:db8:1111:2222:3333:4444:5555:6666".parse().unwrap(); 2],
                capability: Capability::Absent,
                standing: PeerStanding::SameOwnerUntagged,
                os: Some(DeviceOs::Android),
            };
            let change = Change::Refused(peer, Refusal::GrantNotUnderstood);
            ledger.note(change, now + index * SAVE_INTERVAL, u64::MAX);
        }
        let devices = read_in(directory.path()).unwrap();
        assert_eq!(devices.len(), MAX_DEVICES);
        assert!(devices.iter().all(|device| device.name.is_some()));
    }

    #[test]
    fn the_list_is_saved_at_most_once_in_the_interval_and_what_waited_goes_with_the_next_save() {
        let directory = PrivateTestDirectory::new();
        let ledger = Ledger::new(directory.path().to_path_buf());
        let now = Instant::now();
        let seconds = Duration::from_secs;
        assert_eq!(ledger.note(refused("node-a"), now, TODAY), None);
        assert_eq!(listed(&directory), ["node-a"]);
        // The first that comes too soon is told to wait out the interval, and the next one
        // goes with it.
        let wait = ledger.note(refused("node-b"), now + seconds(10), TODAY);
        assert_eq!(wait, Some(SAVE_INTERVAL - seconds(10)));
        assert_eq!(
            ledger.note(refused("node-c"), now + seconds(20), TODAY),
            None
        );
        assert_eq!(listed(&directory), ["node-a"]);
        ledger.save_waiting(now + SAVE_INTERVAL);
        assert_eq!(listed(&directory), ["node-a", "node-b", "node-c"]);
        // A device that is let in and was never listed changes nothing, so it causes no save:
        // the interval still runs from the save before it.
        let unlisted = Change::Admitted("node-z".into());
        let at = now + SAVE_INTERVAL + seconds(1);
        assert_eq!(ledger.note(unlisted, at, TODAY), None);
        let wait = ledger.note(refused("node-d"), at + seconds(1), TODAY);
        assert_eq!(wait, Some(SAVE_INTERVAL - seconds(2)));
    }

    #[test]
    fn a_host_that_stops_saves_what_waited_without_waiting_out_the_interval() {
        let directory = PrivateTestDirectory::new();
        let ledger = Ledger::new(directory.path().to_path_buf());
        let now = Instant::now();
        ledger.note(refused("node-a"), now, TODAY);
        let soon = now + Duration::from_secs(10);
        assert!(ledger.note(refused("node-b"), soon, TODAY).is_some());
        assert_eq!(listed(&directory), ["node-a"]);
        ledger.flush(soon);
        assert_eq!(listed(&directory), ["node-a", "node-b"]);
    }

    /// A host starts at sign-in, while the system is busy, and the first try at the list's
    /// directory can fail for that alone.
    #[test]
    fn a_list_whose_directory_could_not_be_had_at_first_is_kept_once_it_can_be() {
        let directory = PrivateTestDirectory::new();
        let installed = Installed::new();
        let now = Instant::now();
        let unavailable = || Err(io::ErrorKind::NotFound.into());
        assert!(installed.open(now, unavailable).is_none());
        let unasked = || -> io::Result<PathBuf> { panic!("the directory was asked for") };
        let too_soon = now + SAVE_INTERVAL - Duration::from_secs(1);
        assert!(installed.open(too_soon, unasked).is_none());

        let later = now + SAVE_INTERVAL;
        let place = || Ok(directory.path().to_path_buf());
        let ledger = installed
            .open(later, place)
            .expect("the list was not opened");
        ledger.note(refused("node-a"), later, TODAY);
        assert_eq!(listed(&directory), ["node-a"]);
        // Had once, the directory is not asked for again.
        assert!(installed.open(later, unasked).is_some());
    }

    /// The wait is kept by a timer of the host's runtime, which can end before the wait does.
    #[test]
    fn a_wait_that_nobody_came_back_from_holds_no_later_change_back() {
        let directory = PrivateTestDirectory::new();
        let ledger = Ledger::new(directory.path().to_path_buf());
        let now = Instant::now();
        let seconds = Duration::from_secs;
        ledger.note(refused("node-a"), now, TODAY);
        let wait = ledger.note(refused("node-b"), now + seconds(10), TODAY);
        assert!(wait.is_some());
        // The first change after the interval is saved with what waited,
        let later = now + SAVE_INTERVAL + seconds(1);
        assert_eq!(ledger.note(refused("node-c"), later, TODAY), None);
        assert_eq!(listed(&directory), ["node-a", "node-b", "node-c"]);
        // and one that comes too soon after that save is given a wait of its own.
        let wait = ledger.note(refused("node-d"), later + seconds(1), TODAY);
        assert_eq!(wait, Some(SAVE_INTERVAL - seconds(1)));
        // The earlier wait may still be answered, late. It must not save inside the interval.
        ledger.save_waiting(later + seconds(2));
        assert_eq!(listed(&directory), ["node-a", "node-b", "node-c"]);
        ledger.save_waiting(later + SAVE_INTERVAL);
        assert_eq!(listed(&directory).len(), 4);
    }

    /// When the saved device of these tests last tried.
    const LAST_ASKED: u64 = 1_790_000_300;

    fn device(node: &str) -> serde_json::Value {
        json!({
            "node": node, "name": "Synthetic viewer", "addresses": ["192.0.2.10"],
            "first_asked": 1_790_000_000, "last_asked": LAST_ASKED, "reason": "not_granted",
        })
    }

    fn saved(directory: &PrivateTestDirectory, devices: &[serde_json::Value]) {
        let document = json!({"schema_version": 1, "devices": devices});
        let bytes = serde_json::to_vec(&document).unwrap();
        sibling::replace(directory.path(), FILE_NAME, &bytes).unwrap();
    }

    #[test]
    fn a_saved_list_is_read_back_as_the_devices_it_names() {
        let directory = PrivateTestDirectory::new();
        assert!(read_in(directory.path()).unwrap().is_empty());
        saved(&directory, &[device("node-fixture")]);
        let listed = read_in(directory.path()).unwrap();
        let expected = Asked {
            node: "node-fixture".into(),
            name: Some("Synthetic viewer".into()),
            addresses: vec!["192.0.2.10".parse().unwrap()],
            first_asked: 1_790_000_000,
            last_asked: LAST_ASKED,
            reason: Refusal::NotGranted,
            os: None,
        };
        assert!(listed == [expected]);
    }

    /// A host drops such a device when it next changes the list. One that no device reaches
    /// over Tailscale changes nothing, and a host that is not running cannot.
    #[test]
    fn a_device_that_did_not_try_again_is_not_shown_and_a_host_that_starts_forgets_it() {
        let directory = PrivateTestDirectory::new();
        let mut lately = device("node-lately");
        lately["last_asked"] = json!(LAST_ASKED + KEPT);
        saved(&directory, &[device("node-fixture"), lately]);
        let shown = |today| -> Vec<String> {
            let devices = asked_in(directory.path(), today).unwrap();
            devices.into_iter().map(|device| device.node).collect()
        };
        let last_day = LAST_ASKED + KEPT;
        assert_eq!(shown(last_day), ["node-fixture", "node-lately"]);
        assert_eq!(shown(last_day + 1), ["node-lately"]);
        // Its name and addresses are still in the file, until a host starts.
        assert_eq!(listed(&directory), ["node-fixture", "node-lately"]);
        let ledger = Ledger::new(directory.path().to_path_buf());
        ledger.note(Change::Aged, Instant::now(), last_day + 1);
        assert_eq!(listed(&directory), ["node-lately"]);
    }

    #[test]
    fn what_a_saved_list_shows_is_held_to_the_rules_it_was_saved_by() {
        let directory = PrivateTestDirectory::new();
        let mut hostile = device("node-hostile");
        hostile["name"] = json!("esc\u{1b}[31m");
        hostile["addresses"] = json!(["192.0.2.10", "2001:db8::10", "198.51.100.10"]);
        hostile["reason"] = json!("grant_not_understood");
        let mut unnamed = device("node-unnamed");
        unnamed.as_object_mut().unwrap().remove("name");
        saved(&directory, &[device("not a node id"), hostile, unnamed]);
        let listed = read_in(directory.path()).unwrap();
        let nodes: Vec<&str> = listed.iter().map(|device| device.node.as_str()).collect();
        assert_eq!(nodes, ["node-hostile", "node-unnamed"]);
        assert!(listed.iter().all(|device| device.name.is_none()));
        assert_eq!(listed[0].addresses.len(), MAX_ADDRESSES);
        assert_eq!(listed[0].reason, Refusal::GrantNotUnderstood);
    }

    #[test]
    fn a_list_this_program_did_not_write_is_an_error() {
        let directory = PrivateTestDirectory::new();
        let too_many: Vec<_> = (0..=MAX_DEVICES)
            .map(|index| device(&format!("node-{index}")))
            .collect();
        saved(&directory, &too_many);
        assert!(read_in(directory.path()).is_err());
        let mut unknown = device("node-fixture");
        unknown["login"] = json!("owner");
        saved(&directory, &[unknown]);
        assert!(read_in(directory.path()).is_err());
        for damaged in [
            &b"not json"[..],
            br#"{"schema_version":2,"devices":[]}"#,
            &[b' '; LIMIT + 1],
        ] {
            sibling::replace(directory.path(), FILE_NAME, damaged).unwrap();
            assert!(read_in(directory.path()).is_err());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = directory.path().join(FILE_NAME);
            saved(&directory, &[device("node-fixture")]);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
            assert!(read_in(directory.path()).is_err());
        }
    }
}
