//! The names that computers allowed to control this one reported for themselves.
//!
//! A name is a label for a person to read beside a pairing. It is untrusted and authorizes
//! nothing, so it is kept apart from pairing state: in one small private file beside the
//! store's directory, which an older build never opens and whose loss costs only labels.
//! The file is written only by the process that owns the inbound half of the store, which is
//! a running host, or a command that forgets a pairing while no host runs. A save holds that
//! ownership until it ends, and a process that ends first can leave the save's temporary
//! file, which the next change by an owner removes. The file is read without a lock. A name
//! is somebody's machine name and is never logged.
#[cfg(feature = "host")]
use super::ExperimentalLanHost;
use super::{
    pairings::{self, PairingRole, PairingStatus},
    sibling, ExperimentalStoreChannel,
};
use crate::peer_name;
#[cfg(feature = "host")]
use crate::{peer_name::Report, PeerIdentity};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};
#[cfg(feature = "host")]
use tokio::time::Instant;

const FILE_NAME: &str = "lan-viewer-names.json";
const SCHEMA_VERSION: u8 = 1;
/// As many names as the store holds pairings.
const MAX_ENTRIES: usize = 256;
/// Room for [`MAX_ENTRIES`] names of the greatest length in the widest characters.
const LIMIT: usize = 64 * 1024;

/// Names by device id. The order is fixed, so equal names are equal bytes when saved.
pub(in crate::lan) type Names = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    names: Names,
}

/// The names in a saved file, or None when this program did not write it. An entry that is
/// not a device id with a name is left out by itself: a build with another rule for names
/// may have saved it, and the names beside it are still good.
fn parse(bytes: &[u8]) -> Option<Names> {
    let document: Document = serde_json::from_slice(bytes).ok()?;
    let is_ours = document.schema_version == SCHEMA_VERSION && document.names.len() <= MAX_ENTRIES;
    let is_entry = |(id, name): &(String, String)| {
        pairings::is_device_id(id) && peer_name::accept(name).is_some()
    };
    is_ours.then(|| document.names.into_iter().filter(is_entry).collect())
}

/// The names saved beside the store at `root`. None saved, a file this program did not write
/// and a store with no place beside it all read as no names. Nothing is created.
pub(in crate::lan) fn read_beside(root: &Path) -> Names {
    let Some(directory) = sibling::beside(root) else {
        return Names::new();
    };
    match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(Some(bytes)) => parse(&bytes).unwrap_or_default(),
        _ => Names::new(),
    }
}

/// The names file of one store, for the process that owns the store's inbound half.
pub(in crate::lan) struct Sidecar {
    directory: PathBuf,
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    /// Held from reading the file until it is replaced. Two changes made at once would
    /// otherwise each save what they read, and one of them would be lost.
    turn: Mutex<()>,
}
impl Sidecar {
    /// None for a store that has no place beside it, which then keeps no names.
    pub(in crate::lan) fn beside(root: &Path, channel: ExperimentalStoreChannel) -> Option<Self> {
        Some(Self {
            directory: sibling::beside(root)?.to_path_buf(),
            root: root.to_path_buf(),
            channel,
            turn: Mutex::new(()),
        })
    }

    /// Keeps the name the computer with this device id reported, or drops the one kept when
    /// it withheld its name. A computer that said nothing either way changes nothing.
    #[cfg(feature = "host")]
    pub(in crate::lan) fn record(&self, id: &str, report: &Report) -> io::Result<()> {
        match report {
            Report::NotNegotiated => Ok(()),
            Report::Withheld => self.forget(id),
            // Admission already took the name as it stands. Whatever else is handed in is
            // refused here too, so nothing reaches the file that is not a name.
            Report::Named(name) => match peer_name::accept(name) {
                Some(name) => self.change(|names| {
                    names.insert(id.to_owned(), name.to_owned());
                }),
                None => Err(io::ErrorKind::InvalidInput.into()),
            },
        }
    }

    pub(in crate::lan) fn forget(&self, id: &str) -> io::Result<()> {
        self.change(|names| {
            names.remove(id);
        })
    }

    /// Saves the names after `change`, and only when that leaves the file different. A host
    /// that keeps no names never gets a file, and a file this program did not write is
    /// replaced by one it did.
    fn change(&self, change: impl FnOnce(&mut Names)) -> io::Result<()> {
        // The lock guards no value, so one left by a change that panicked is still good.
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        // A save that its process did not live to finish left the names it was writing in a
        // temporary file, which would outlast the forgetting of every one of them. Whoever
        // changes the names owns the store, so no other process is midway through a save.
        // This comes before the change is known to need a save: the name left behind may be
        // the very one that is being dropped, with nothing of it in the file itself.
        sibling::clear_interrupted(&self.directory, FILE_NAME);
        let saved = sibling::read_private(&self.directory, FILE_NAME, LIMIT);
        let mut names = match &saved {
            Ok(Some(bytes)) => parse(bytes).unwrap_or_default(),
            _ => Names::new(),
        };
        change(&mut names);
        self.keep_paired(&mut names);
        if names.len() > MAX_ENTRIES {
            // A file with more would read as not this program's, and every name would go.
            return Err(io::Error::other("no room for another name"));
        }
        let has_nothing_to_say = names.is_empty() && matches!(saved, Ok(None));
        let bytes = serde_json::to_vec(&Document {
            schema_version: SCHEMA_VERSION,
            names,
        })?;
        let is_as_saved = matches!(&saved, Ok(Some(saved)) if *saved == bytes);
        if has_nothing_to_say || is_as_saved {
            return Ok(());
        }
        sibling::replace(&self.directory, FILE_NAME, &bytes)
    }

    /// Drops every name whose computer is no longer paired to control this one. A pairing
    /// may have been forgotten by a build that knows nothing of this file, or between a
    /// viewer's acceptance and this save. A store that cannot be read just now drops nothing.
    fn keep_paired(&self, names: &mut Names) {
        let Ok(pairings) = pairings::pairings_at(&self.root, self.channel) else {
            return;
        };
        let paired: HashSet<String> = pairings
            .iter()
            .filter(|pairing| pairing.role() == PairingRole::Host)
            .filter(|pairing| pairing.status() != PairingStatus::Forgotten)
            .map(pairings::LocalPairing::id)
            .collect();
        names.retain(|id, _| paired.contains(id));
    }
}

#[cfg(feature = "host")]
impl ExperimentalLanHost {
    /// Keeps what a viewer this host just accepted said about its own name: the name it
    /// reported, or no name once it withheld one. A viewer that said nothing either way, and
    /// one admitted through Tailscale, change nothing. The name is shown beside the viewer's
    /// pairing and decides nothing. This replaces a file, so call it away from whatever
    /// serves connections.
    pub fn record_viewer_name(&self, peer: &PeerIdentity, report: &Report) -> io::Result<()> {
        let (Some(names), PeerIdentity::Lan(key)) = (&self.viewer_names, peer) else {
            return Ok(());
        };
        names.record(&pairings::device_id(key.as_bytes()), report)
    }

    /// Drops the name kept for a viewer whose pairing was just revoked, waiting no longer
    /// than the revocation was given.
    pub(in crate::lan) async fn forget_viewer_name(&self, peer: &[u8; 44], until: Instant) {
        let Some(names) = self.viewer_names.clone() else {
            return;
        };
        let id = pairings::device_id(peer);
        // Off the caller's thread: a running host revokes on the loop that serves its
        // connections, and this waits for a save in progress and for the disk. A failure
        // or a save still going at the deadline is not the caller's: the pairing is
        // revoked, which is what was asked. A name left behind belongs to no pairing any
        // more and goes with the next save.
        //
        // A save still going at the deadline goes on after this host is dropped, as it is
        // by a command that forgets with no host running. The save holds the store's owner
        // until it ends, and with it the lock that makes this process the only one to write
        // the file: a host started meanwhile waits for the lock instead of saving a name
        // that this save would then replace with what it read earlier.
        let owner = self.budget.clone();
        let forgetting = tokio::task::spawn_blocking(move || {
            let _owner = owner;
            names.forget(&id)
        });
        let _ = tokio::time::timeout_at(until, forgetting).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    const CHANNEL: ExperimentalStoreChannel = ExperimentalStoreChannel::Development;
    const ID: &str = "a1b2c3d4e5f6";

    /// A store's directory whose pairings cannot be read, so that no name is dropped for
    /// having no pairing: these tests are about the file, and pairing takes a real exchange.
    fn unreadable_store(directory: &PrivateTestDirectory) -> PathBuf {
        let root = directory.path().join(sibling::STORE_DIRECTORY);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        std::fs::write(root.join("identity.json"), b"not an identity").unwrap();
        assert!(pairings::pairings_at(&root, CHANNEL).is_err());
        root
    }

    fn named(name: &str) -> Report {
        Report::Named(name.into())
    }

    #[test]
    fn a_file_this_program_did_not_write_holds_no_names_and_is_replaced_by_the_next_save() {
        let directory = PrivateTestDirectory::new();
        let root = unreadable_store(&directory);
        let path = directory.path().join(FILE_NAME);
        let too_many: Names = (0..=MAX_ENTRIES)
            .map(|index| (format!("{index:012x}"), "studio-mac".to_owned()))
            .collect();
        let too_many = serde_json::json!({"schema_version": 1, "names": too_many}).to_string();
        for invalid in [
            &b"not json"[..],
            br#"{"schema_version":2,"names":{}}"#,
            br#"{"schema_version":1,"names":{},"extra":1}"#,
            br#"{"schema_version":1,"names":{"a1b2c3d4e5f6":7}}"#,
            too_many.as_bytes(),
            &[b' '; LIMIT + 1],
        ] {
            sibling::replace(directory.path(), FILE_NAME, invalid).unwrap();
            assert!(read_beside(&root).is_empty());
        }
        let names = Sidecar::beside(&root, CHANNEL).unwrap();
        names.record(ID, &named("studio-mac")).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            br#"{"schema_version":1,"names":{"a1b2c3d4e5f6":"studio-mac"}}"#
        );
    }

    #[test]
    fn an_entry_that_is_not_a_device_and_a_name_is_left_out_by_itself() {
        let directory = PrivateTestDirectory::new();
        let root = unreadable_store(&directory);
        let saved = serde_json::json!({"schema_version": 1, "names": {
            ID: "studio-mac",
            "A1B2C3D4E5F6": "upper-case id",
            "a1b2c3": "short id",
            "0123456789ab": "esc\u{1b}[31m",
            "0123456789ac": " padded",
            "0123456789ad": "--clear",
            "0123456789ae": "",
        }});
        sibling::replace(directory.path(), FILE_NAME, saved.to_string().as_bytes()).unwrap();
        let kept = Names::from([(ID.to_owned(), "studio-mac".to_owned())]);
        assert_eq!(read_beside(&root), kept);
        // What is handed in for saving is held to the same rule.
        let names = Sidecar::beside(&root, CHANNEL).unwrap();
        assert!(names.record("0123456789ab", &named("two\nlines")).is_err());
        assert_eq!(read_beside(&root), kept);
    }

    #[test]
    fn a_link_in_the_files_place_is_not_followed() {
        let directory = PrivateTestDirectory::new();
        let root = unreadable_store(&directory);
        let path = directory.path().join(FILE_NAME);
        let elsewhere = directory.path().join("elsewhere");
        let theirs = br#"{"schema_version":1,"names":{"a1b2c3d4e5f6":"theirs"}}"#;
        std::fs::write(&elsewhere, theirs).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert!(read_beside(&root).is_empty());
        let names = Sidecar::beside(&root, CHANNEL).unwrap();
        names.record(ID, &named("studio-mac")).unwrap();
        // The save took the link's place and left what it pointed to alone.
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), theirs);
        assert_eq!(read_beside(&root)[ID], "studio-mac");
        // A file another user could write to is not trusted either.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert!(read_beside(&root).is_empty());
        names.record(ID, &named("studio-mac")).unwrap();
        assert_eq!(read_beside(&root)[ID], "studio-mac");
    }

    #[test]
    fn as_many_of_the_longest_names_as_there_can_be_pairings_are_kept_and_no_more() {
        let directory = PrivateTestDirectory::new();
        let root = unreadable_store(&directory);
        // The widest characters a name can hold, each four bytes.
        let longest = "\u{10348}".repeat(peer_name::MAX_CHARS);
        let full: Names = (0..MAX_ENTRIES)
            .map(|index| (format!("{index:012x}"), longest.clone()))
            .collect();
        let saved = serde_json::json!({"schema_version": 1, "names": full}).to_string();
        sibling::replace(directory.path(), FILE_NAME, saved.as_bytes()).unwrap();
        let names = Sidecar::beside(&root, CHANNEL).unwrap();
        // One more computer has no room, and what is kept stays readable.
        assert!(names.record(ID, &named("studio-mac")).is_err());
        assert_eq!(read_beside(&root), full);
        // A computer already kept may change its name, and a full file is still read whole.
        let renamed = "\u{10349}".repeat(peer_name::MAX_CHARS);
        names.record("000000000000", &named(&renamed)).unwrap();
        let kept = read_beside(&root);
        assert_eq!(kept.len(), MAX_ENTRIES);
        assert_eq!(kept["000000000000"], renamed);
    }

    #[test]
    fn a_save_that_changes_nothing_writes_nothing() {
        let directory = PrivateTestDirectory::new();
        let root = unreadable_store(&directory);
        let path = directory.path().join(FILE_NAME);
        let names = Sidecar::beside(&root, CHANNEL).unwrap();
        // A host that was told no name keeps no file.
        names.record(ID, &Report::Withheld).unwrap();
        names.record(ID, &Report::NotNegotiated).unwrap();
        names.forget(ID).unwrap();
        assert!(!path.exists());
        names.record(ID, &named("studio-mac")).unwrap();
        // Every save puts a new file under the name, so the same file means nothing was
        // saved. Holding it open keeps its number from being given to a new one.
        let saved = std::fs::File::open(&path).unwrap();
        names.record(ID, &named("studio-mac")).unwrap();
        names.record(ID, &Report::NotNegotiated).unwrap();
        names.forget("0123456789ab").unwrap();
        let under_the_name = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(under_the_name, saved.metadata().unwrap().ino());
        names.record(ID, &Report::Withheld).unwrap();
        assert!(read_beside(&root).is_empty());
    }

    #[test]
    fn what_a_save_ended_midway_left_goes_with_the_next_change_whichever_process_made_it() {
        let directory = PrivateTestDirectory::new();
        let root = unreadable_store(&directory);
        let beside = |name: &str| directory.path().join(name);
        // A save that never took the file's place leaves the names it was about to keep
        // under its own process id, which no later process has.
        let left = beside(&format!(".{FILE_NAME}.{}", u64::from(u32::MAX) + 1));
        // Not this file's to remove: the sharing setting is saved without the store's lock,
        // so a save of it may be going on, and the last is nothing this program made.
        let others = [
            beside(".lan-name-sharing.json.1"),
            beside(&format!(".{FILE_NAME}.bak")),
        ];
        for path in others.iter().chain([&left]) {
            std::fs::write(path, b"a name").unwrap();
        }
        let names = Sidecar::beside(&root, CHANNEL).unwrap();
        // A change that has nothing to save clears it too: the name it holds may be the very
        // one being forgotten.
        names.forget(ID).unwrap();
        assert!(!left.exists());
        assert!(!beside(FILE_NAME).exists());
        std::fs::write(&left, b"a name").unwrap();
        names.record(ID, &named("studio-mac")).unwrap();
        assert!(!left.exists());
        assert_eq!(read_beside(&root)[ID], "studio-mac");
        assert!(others.iter().all(|path| path.exists()));
    }

    #[test]
    fn a_store_with_no_place_of_its_own_beside_it_keeps_and_reads_no_names() {
        let directory = PrivateTestDirectory::new();
        // Laid out as test stores are: straight in a directory that is not the store's alone.
        let root = directory.path().join("rdx-lan-store");
        assert!(Sidecar::beside(&root, CHANNEL).is_none());
        let somebody_elses = br#"{"schema_version":1,"names":{"a1b2c3d4e5f6":"studio-mac"}}"#;
        std::fs::write(directory.path().join(FILE_NAME), somebody_elses).unwrap();
        assert!(read_beside(&root).is_empty());
    }
}

/// With a real store under the host, which the file's own tests above do without.
#[cfg(all(test, feature = "host"))]
mod owner_tests {
    use super::*;
    use crate::lan::StoreError;
    use std::time::Duration;

    /// A Windows test root is already laid out as the installed store is.
    #[cfg(windows)]
    use crate::lan::store::ProtectedTestRoot as Place;

    #[cfg(unix)]
    use crate::lan::sibling::TestStorePlace as Place;

    /// Opens the store with `wait` to do it in. A process owns only a few stores at once,
    /// and tests that run beside this one own some: being refused for want of room says
    /// nothing of whether this store can be owned, so that is asked again, for a while.
    async fn open(place: &Place, wait: Duration) -> Result<ExperimentalLanHost, StoreError> {
        let channel = ExperimentalStoreChannel::Development;
        let give_up = Instant::now() + Duration::from_secs(30);
        loop {
            let opened = ExperimentalLanHost::open(place.root(), channel, Instant::now() + wait);
            match opened.await {
                Err(StoreError::Busy) if Instant::now() < give_up => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                opened => return opened,
            }
        }
    }

    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "The save that waits for it runs on another thread, and nothing here takes it."
    )]
    async fn a_names_save_that_outlasts_a_forget_keeps_the_store_until_it_ends() {
        // This owns up to three stores at once, which would leave the tests that take this
        // lock no room for theirs.
        let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
        let place = Place::new();
        let (soon, in_time) = (Duration::from_millis(300), Duration::from_secs(15));
        let host = open(&place, in_time).await.unwrap();
        let names = host.viewer_names.clone().unwrap();
        // Every save takes its turn first, so one that starts now waits as it would for a
        // disk that stalls.
        let stalled = names.turn.lock().unwrap();
        // The forget waits for the save no longer than it was given, and its host is then
        // closed, as `rdx devices forget` closes the one it opened.
        host.forget_viewer_name(&[7; 44], Instant::now() + soon)
            .await;
        drop(host);

        // The save may still replace the names file. A host started now must not own the
        // store yet: a name it saved could be replaced by what the old save read before it.
        assert_eq!(open(&place, soon).await.err(), Some(StoreError::Timeout));
        drop(stalled);
        open(&place, in_time).await.unwrap();
    }
}
