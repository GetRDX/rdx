//! The Tailscale machines that answered a status check as an RDX host, kept in the installed
//! channel's directory beside the other small files, as `rdx-hosts-seen.json` (the Tailscale
//! integration design, §4.7).
//!
//! It exists so that a list can say "Was an RDX host" of a machine that is offline or has not
//! answered yet. It decides nothing: a machine named here is probed like any other, is
//! admitted, joined or trusted for no reason found here, and no host reads the file. It holds
//! stable node ids and the day each last answered, and no name and no address. The ids are
//! the owner's own devices, so it is private to this user and never logged.
//!
//! A file that cannot be read, is of another version or is not one this program wrote is
//! read as empty and replaced by the next save: the list loses only what it showed. Nothing
//! here makes the channel directory: one made outside the store's own path is one the store
//! later refuses, which would turn LAN off, so a computer without it keeps no file.
use super::{node_of, valid_id, Device, Source};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

const FILE_NAME: &str = "rdx-hosts-seen.json";
const SCHEMA_VERSION: u8 = 1;
/// The machines kept. An owner has a handful; the file stays small enough to read whole.
const MAX_HOSTS: usize = 64;
/// How long a machine that did not answer again stays listed, in days.
const KEPT_DAYS: u64 = 30;
/// Room for [`MAX_HOSTS`] entries of the longest node id there can be.
const LIMIT: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    /// Node id to the day (since 1970) it last answered as an RDX host.
    hosts: BTreeMap<String, u64>,
}

/// The machines that answered as an RDX host, by Tailscale node id.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Seen(BTreeMap<String, u64>);

impl Seen {
    /// Whether the machine on `node` answered as an RDX host within the days the file keeps.
    pub fn was_host(&self, node: &str) -> bool {
        self.0.contains_key(node)
    }

    /// Notes that `node` answered on `today`. Returns whether the file would change: a second
    /// answer on the same day does not, so a list that repeats writes nothing.
    fn note(&mut self, node: &str, today: u64) -> bool {
        if self.0.get(node) == Some(&today) {
            return false;
        }
        self.0.insert(node.to_owned(), today);
        while self.0.len() > MAX_HOSTS {
            let oldest = self.0.iter().min_by_key(|(_, day)| **day);
            let Some(oldest) = oldest.map(|(node, _)| node.clone()) else {
                break;
            };
            self.0.remove(&oldest);
        }
        true
    }

    /// The machines in a saved file, or None when this program did not write it. A machine
    /// whose day is further from `today` than the file keeps one is left out, a day in the
    /// future included: a clock that was set back must not keep a machine for ever.
    fn parse(bytes: &[u8], today: u64) -> Option<Self> {
        let document: Document = serde_json::from_slice(bytes).ok()?;
        let is_ours = document.schema_version == SCHEMA_VERSION
            && document.hosts.len() <= MAX_HOSTS
            && document.hosts.keys().all(|node| valid_id(node));
        let is_kept = |day: &u64| today.abs_diff(*day) <= KEPT_DAYS;
        is_ours.then(|| {
            let hosts = document.hosts.into_iter();
            Self(hosts.filter(|(_, day)| is_kept(day)).collect())
        })
    }

    fn to_bytes(&self) -> io::Result<Vec<u8>> {
        let document = Document {
            schema_version: SCHEMA_VERSION,
            hosts: self.0.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&document)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// The file in `directory` as it reads on `today`. Anything but a file this program wrote
/// reads as empty.
pub fn read_in(directory: &Path, today: u64) -> Seen {
    let bytes = state_file::read_plain(&directory.join(FILE_NAME), LIMIT);
    let seen = bytes
        .ok()
        .flatten()
        .and_then(|bytes| Seen::parse(&bytes, today));
    seen.unwrap_or_default()
}

/// Notes that the machines on `nodes` answered on `today`, saving the file in `directory`
/// only when that changes it. The directory is never made.
pub fn record_in(directory: &Path, nodes: &[&str], today: u64) -> io::Result<()> {
    // Two workers of this process can save at once, and a save reads the file, adds to it and
    // replaces it under a temporary name that only the process id tells apart.
    static SAVING: Mutex<()> = Mutex::new(());
    let _saving = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut seen = read_in(directory, today);
    let mut is_changed = false;
    for node in nodes {
        is_changed |= seen.note(node, today);
    }
    if !is_changed {
        return Ok(());
    }
    if !directory.is_dir() {
        return Err(io::ErrorKind::NotFound.into());
    }
    state_file::replace(directory, FILE_NAME, &seen.to_bytes()?)
}

fn today() -> u64 {
    let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH);
    since_1970.map_or(0, |elapsed| elapsed.as_secs() / (24 * 60 * 60))
}

/// The installed file, read now. Empty when there is none or this run is isolated.
pub(super) fn installed(directory: Option<&Path>) -> Seen {
    directory.map_or_else(Seen::default, |directory| read_in(directory, today()))
}

/// Notes the machines among `devices` whose host answered the check that was just made.
/// Best effort: a file that cannot be saved costs only what the next list would have shown.
pub(super) fn record_answers(devices: &[Device], directory: Option<&Path>) {
    let nodes = answered_nodes(devices);
    if nodes.is_empty() {
        return;
    }
    if let Some(directory) = directory {
        let _ = record_in(directory, &nodes, today());
    }
}

/// The Tailscale machines among `devices` whose host answered a status check. A machine
/// listed as not allowed without being asked answered nothing.
fn answered_nodes(devices: &[Device]) -> Vec<&str> {
    let is_answered = |device: &&Device| {
        matches!(device.source, Source::Tailscale) && device.status_observed_at.is_some()
    };
    let answered = devices.iter().filter(is_answered);
    answered
        .filter_map(node_of)
        .filter(|node| valid_id(node))
        .collect()
}

/// Marks the Tailscale machines among `devices` that `seen` names.
pub fn mark(devices: &mut [Device], seen: &Seen) {
    for device in devices {
        device.was_rdx_host = node_of(device).is_some_and(|node| seen.was_host(node));
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_peers, Status};
    use super::*;
    use crate::state_file::test_support::TempDir;
    use std::fs;

    const DAY: u64 = 20_000;

    fn saved(directory: &Path) -> Vec<u8> {
        fs::read(directory.join(FILE_NAME)).unwrap()
    }

    fn file(directory: &Path, contents: &[u8]) {
        fs::write(directory.join(FILE_NAME), contents).unwrap();
    }

    #[test]
    fn a_machine_that_answered_stays_listed_for_thirty_days_and_no_longer() {
        let state = TempDir::new();
        record_in(&state.0, &["node-a"], DAY).unwrap();
        assert!(read_in(&state.0, DAY).was_host("node-a"));
        assert!(read_in(&state.0, DAY + 30).was_host("node-a"));
        assert!(!read_in(&state.0, DAY + 31).was_host("node-a"));
        assert!(!read_in(&state.0, DAY).was_host("node-b"));
    }

    #[test]
    fn a_later_answer_keeps_a_machine_listed_from_that_day() {
        let state = TempDir::new();
        record_in(&state.0, &["node-a", "node-b"], DAY).unwrap();
        record_in(&state.0, &["node-a"], DAY + 20).unwrap();
        let seen = read_in(&state.0, DAY + 40);
        assert!(seen.was_host("node-a"));
        assert!(!seen.was_host("node-b"));
    }

    #[test]
    fn the_file_keeps_sixty_four_machines_and_gives_up_the_one_that_answered_longest_ago() {
        let state = TempDir::new();
        for index in 0..65 {
            let node = format!("node-{index:02}");
            record_in(&state.0, &[node.as_str()], DAY + index / 3).unwrap();
        }
        let seen = read_in(&state.0, DAY + 21);
        assert_eq!(seen.0.len(), MAX_HOSTS);
        assert!(!seen.was_host("node-00"));
        assert!(seen.was_host("node-01") && seen.was_host("node-64"));
    }

    #[test]
    fn a_file_this_program_did_not_write_is_ignored_and_the_next_save_replaces_it() {
        let wide = (0..=MAX_HOSTS)
            .map(|index| format!(r#""node-{index}":{DAY}"#))
            .collect::<Vec<_>>()
            .join(",");
        let too_many = format!(r#"{{"schema_version":1,"hosts":{{{wide}}}}}"#);
        let too_large = vec![b' '; LIMIT + 1];
        let cases: [(&str, &[u8]); 6] = [
            ("not json", b"not json"),
            ("another version", br#"{"schema_version":2,"hosts":{}}"#),
            (
                "an unknown field",
                br#"{"schema_version":1,"hosts":{},"name":"x"}"#,
            ),
            (
                "an id that is none",
                br#"{"schema_version":1,"hosts":{"a b/c":20000}}"#,
            ),
            ("too many machines", too_many.as_bytes()),
            ("too large", &too_large),
        ];
        for (name, contents) in cases {
            let state = TempDir::new();
            file(&state.0, contents);
            assert_eq!(read_in(&state.0, DAY), Seen::default(), "{name}");
            record_in(&state.0, &["node-a"], DAY).unwrap();
            assert!(read_in(&state.0, DAY).was_host("node-a"), "{name}");
        }
    }

    /// A list repeats every few seconds; it must not write the same file each time. A
    /// directory that cannot be written to shows whether a save was tried.
    #[cfg(unix)]
    #[test]
    fn a_second_answer_on_the_same_day_saves_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let state = TempDir::new();
        record_in(&state.0, &["node-a"], DAY).unwrap();
        let set_mode = |mode| fs::set_permissions(&state.0, fs::Permissions::from_mode(mode));
        set_mode(0o500).unwrap();
        let same_day = record_in(&state.0, &["node-a"], DAY);
        let next_day = record_in(&state.0, &["node-a"], DAY + 1);
        set_mode(0o700).unwrap();
        assert!(same_day.is_ok());
        assert!(next_day.is_err(), "the directory did not stop a save");
    }

    #[test]
    fn the_file_holds_node_ids_and_days_only_and_is_the_owners_alone() {
        let state = TempDir::new();
        record_in(&state.0, &["node-a"], DAY).unwrap();
        let document: serde_json::Value = serde_json::from_slice(&saved(&state.0)).unwrap();
        assert_eq!(
            document,
            serde_json::json!({"schema_version": 1, "hosts": {"node-a": DAY}})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(state.0.join(FILE_NAME)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
    }

    /// The channel directory is made by the LAN store, which refuses one made any other way.
    #[test]
    fn a_computer_without_the_channel_directory_keeps_no_file_and_makes_none() {
        let state = TempDir::new();
        let absent = state.0.join("channel");
        assert!(record_in(&absent, &["node-a"], DAY).is_err());
        assert!(!absent.exists());
        assert_eq!(read_in(&absent, DAY), Seen::default());
    }

    /// The devices worker reads this file on every list. A link put in its place is no file
    /// this program wrote, and what it leads to is not read.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_link_in_the_files_place_reads_as_empty() {
        let state = TempDir::new();
        let elsewhere = state.0.join("elsewhere.json");
        fs::write(
            &elsewhere,
            br#"{"schema_version":1,"hosts":{"node-a":20000}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.0.join(FILE_NAME)).unwrap();
        assert_eq!(read_in(&state.0, DAY), Seen::default());
    }

    /// A FIFO that is opened for reading waits for a writer, and the devices worker would
    /// wait with it for ever.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_fifo_in_the_files_place_reads_as_empty_and_does_not_hang() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, sync::mpsc, time::Duration};
        let state = TempDir::new();
        let place = state.0.join(FILE_NAME);
        let fifo = CString::new(place.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (done, waiting) = mpsc::channel();
        let directory = state.0.clone();
        std::thread::spawn(move || done.send(read_in(&directory, DAY)));
        let read = waiting.recv_timeout(Duration::from_secs(10));
        assert_eq!(read, Ok(Seen::default()), "a FIFO held the read");
    }

    /// Two workers of one process can note answers at once. Each save reads the file, adds
    /// its machines and replaces it, so none may be lost to another and none may fail on the
    /// other's temporary file, which is named by the process alone.
    #[test]
    fn saves_at_once_in_one_process_lose_no_machine_and_none_fails() {
        let state = TempDir::new();
        let nodes: Vec<String> = (0..16).map(|index| format!("node-{index:02}")).collect();
        std::thread::scope(|scope| {
            let saves: Vec<_> = nodes
                .iter()
                .map(|node| scope.spawn(|| record_in(&state.0, &[node.as_str()], DAY)))
                .collect();
            for save in saves {
                save.join().unwrap().unwrap();
            }
        });
        let seen = read_in(&state.0, DAY);
        assert!(nodes.iter().all(|node| seen.was_host(node)), "{seen:?}");
    }

    /// The parser reads the whole file as empty when one id is odd, so an id that is not one
    /// is never noted, whatever the device's row holds.
    #[test]
    fn a_machine_whose_id_the_file_would_refuse_is_not_noted() {
        let mut devices = listed();
        devices[0].id = "tailscale:a b/c".to_owned();
        devices[1].id = "tailscale:".to_owned();
        for device in &mut devices[..3] {
            device.status_observed_at = Some(1);
        }
        assert_eq!(answered_nodes(&devices), ["c"]);
    }

    fn listed() -> Vec<Device> {
        let address = |last| std::net::Ipv4Addr::new(192, 0, 2, last).to_string();
        let status = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"Online":true,"TailscaleIPs":[address(1)]},
            "b":{"ID":"b","UserID":1,"Online":true,"TailscaleIPs":[address(2)]},
            "c":{"ID":"c","UserID":1,"Online":true,"TailscaleIPs":[address(3)]},
            "d":{"ID":"d","UserID":1,"Online":false,"TailscaleIPs":[address(4)]}
        }});
        parse_peers(&serde_json::to_vec(&status).unwrap()).unwrap()
    }

    #[test]
    fn only_a_machine_whose_host_answered_is_noted() {
        let mut devices = listed();
        // Answered with its status, answered that it refuses this device, was listed as
        // refusing without being asked, and was never asked.
        devices[0].status_observed_at = Some(1);
        devices[0].status = Status::Available;
        devices[1].status_observed_at = Some(1);
        devices[1].status = Status::NotAllowed;
        devices[2].status = Status::NotAllowed;
        assert_eq!(answered_nodes(&devices), ["a", "b"]);
    }

    #[test]
    fn a_listed_machine_is_marked_by_its_node_and_the_note_is_for_one_that_has_not_answered() {
        let mut devices = listed();
        let seen = Seen(BTreeMap::from([
            ("a".to_owned(), DAY),
            ("d".to_owned(), DAY),
        ]));
        mark(&mut devices, &seen);
        let marked: Vec<_> = devices.iter().map(|device| device.was_rdx_host).collect();
        assert_eq!(marked, [true, false, false, true]);
        assert_eq!(devices[3].seen_line(), Some("Was an RDX host"));
        assert_eq!(devices[1].seen_line(), None);
        // A host that answers this list's check is said by its status and not by the note.
        devices[0].status_observed_at = Some(1);
        assert_eq!(devices[0].seen_line(), None);
    }
}
