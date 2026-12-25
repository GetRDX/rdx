//! Who joined the running host, for the commands on its own computer to say so.
//!
//! The host saves the device it let in as a session begins, and clears it as the session
//! ends. It names its hosting instance, which every host process makes anew, so a record
//! that names the instance a running host answers with was written by that very host, and a
//! command says nothing of a record left by another one. The record decides nothing: a
//! host admits by its rule alone, and reads this file for nothing.
//!
//! What it holds is what the host itself saw of the device: for one let in over Tailscale its
//! node, and the name and system its own whois gave; for one paired over the local network
//! the id its pairing is listed under. A name is somebody's own, so it is shown to a person
//! at the host and never goes into a log.
use crate::{
    access::{HostPeer, Joined},
    lan::{pairings, sibling},
    peer_name, HostInstance, NodeId,
};
#[cfg(feature = "host")]
use crate::{PeerIdentity, Session};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};
#[cfg(feature = "host")]
use std::{
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

pub(super) const FILE_NAME: &str = "host-peer.json";
const SCHEMA_VERSION: u8 = 1;
/// Room for the longest node id and name there can be, several times over.
const LIMIT: usize = 2048;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    instance: HostInstance,
    session: u64,
    /// None once the session ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peer: Option<Joined>,
}

/// The device a session was made with, taken from the session before it is handed on.
#[cfg(feature = "host")]
pub struct JoinedPeer(Joined);

#[cfg(feature = "host")]
impl JoinedPeer {
    pub fn of(session: &Session) -> Self {
        Self(match session.peer_identity() {
            PeerIdentity::Tailscale(node) => {
                let view = session.tailscale_view();
                Joined::Tailscale {
                    node: node.as_str().to_owned(),
                    name: view.and_then(|view| view.name.clone()),
                    os: view.and_then(|view| view.os),
                }
            }
            PeerIdentity::Lan(key) => Joined::Lan {
                device: pairings::device_id(key.as_bytes()),
            },
        })
    }
}

/// The device that joined the host of the installed channel, while its session lasts. None
/// when none is saved: no session is open, or the host keeps no record. An error when what
/// is in the record's place is nothing this program wrote, or could have been put there by
/// another user.
pub fn host_peer() -> io::Result<Option<HostPeer>> {
    read_in(&sibling::channel_directory()?)
}

fn read_in(directory: &Path) -> io::Result<Option<HostPeer>> {
    // Read under the rule a save holds the directory to: a command says on its word who
    // joined this host.
    match sibling::read_private(directory, FILE_NAME, LIMIT)? {
        None => Ok(None),
        Some(bytes) => parse(&bytes).ok_or_else(|| io::ErrorKind::InvalidData.into()),
    }
}

/// The device a saved record names, or None inside when its session ended. None outside
/// when this program did not write it.
fn parse(bytes: &[u8]) -> Option<Option<HostPeer>> {
    let document: Document = serde_json::from_slice(bytes).ok()?;
    if document.schema_version != SCHEMA_VERSION {
        return None;
    }
    let Some(joined) = document.peer else {
        return Some(None);
    };
    Some(Some(HostPeer {
        instance: document.instance,
        session: document.session,
        joined: shown(joined)?,
    }))
}

/// A saved device as it may be shown to a person, by the rules it was saved by. The record
/// goes to a terminal, so a node or a device id that is not one is not taken, and a name
/// that is not one is dropped.
fn shown(joined: Joined) -> Option<Joined> {
    match joined {
        Joined::Tailscale { node, name, os } => {
            let node = NodeId::try_from(node).ok()?.as_str().to_owned();
            let name = name.filter(|name| peer_name::accept(name).is_some());
            Some(Joined::Tailscale { node, name, os })
        }
        Joined::Lan { device } => pairings::is_device_id(&device).then_some(Joined::Lan { device }),
    }
}

/// Saves that the host with this instance let `peer` in, as its session begins. Returns at
/// once with the session number the record will carry: the save runs on a thread of its
/// own, and is not waited for. The host publishes that number in its status while the
/// session is in use, so a reader names the device only when the record on disk is this
/// session's, never one a save has not yet replaced.
#[cfg(feature = "host")]
pub fn note_joined(instance: &HostInstance, peer: JoinedPeer) -> Option<u64> {
    Some(WRITER.note(instance, Some(peer.0)))
}

/// Clears what [`note_joined`] saved, as the session ends. Returns at once. Saves take
/// turns, and the last one noted is the one the file is left with.
#[cfg(feature = "host")]
pub fn note_left(instance: &HostInstance) {
    WRITER.note(instance, None);
}

/// The one writer of this process's record.
#[cfg(feature = "host")]
static WRITER: Writer = Writer::new();

/// Hands the latest record to one thread at a time, which saves it. A record noted while
/// another is being saved replaces any still waiting, so the file ends with the last one
/// noted, and no more than one thread ever waits for the disk.
#[cfg(feature = "host")]
struct Writer {
    turn: Mutex<Turn>,
}

#[cfg(feature = "host")]
#[derive(Default)]
struct Turn {
    /// The sessions noted so far.
    sessions: u64,
    waiting: Option<Document>,
    is_saving: bool,
}

#[cfg(feature = "host")]
impl Writer {
    const fn new() -> Self {
        Self {
            turn: Mutex::new(Turn {
                sessions: 0,
                waiting: None,
                is_saving: false,
            }),
        }
    }

    /// Everything under the lock is replaced whole, so a poisoned one is still good.
    fn turn(&self) -> std::sync::MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts the record in line and starts its save. The session number it carries.
    fn note(&'static self, instance: &HostInstance, peer: Option<Joined>) -> u64 {
        let (session, start) = self.wait(instance, peer);
        if start {
            let started = std::thread::Builder::new()
                .name("rdx-host-peer".into())
                .spawn(move || self.save_waiting(sibling::create_channel_directory));
            if started.is_err() {
                self.turn().is_saving = false;
            }
        }
        session
    }

    /// Puts the record in line. The session number it carries, and whether a thread has to
    /// be started to save it: none is saving yet.
    fn wait(&self, instance: &HostInstance, peer: Option<Joined>) -> (u64, bool) {
        let mut turn = self.turn();
        if peer.is_some() {
            turn.sessions += 1;
        }
        turn.waiting = Some(Document {
            schema_version: SCHEMA_VERSION,
            instance: instance.clone(),
            session: turn.sessions,
            peer,
        });
        (turn.sessions, !std::mem::replace(&mut turn.is_saving, true))
    }

    /// Saves what waits, until nothing does, in the directory `place` gives.
    fn save_waiting(&self, place: impl Fn() -> io::Result<PathBuf>) {
        loop {
            let document = {
                let mut turn = self.turn();
                match turn.waiting.take() {
                    Some(document) => document,
                    None => {
                        turn.is_saving = false;
                        return;
                    }
                }
            };
            // A save that fails leaves what was there. A record that names an instance no
            // host answers with any more says nothing, and one of a session that ended
            // while its clearing failed names a device that may have left: the next save
            // of this host replaces it, and nothing is admitted by it.
            let _ = serde_json::to_vec(&document)
                .map_err(io::Error::from)
                .and_then(|bytes| sibling::replace(&place()?, FILE_NAME, &bytes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::DeviceOs, lan::sibling::PrivateTestDirectory};
    use serde_json::json;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    fn instance() -> HostInstance {
        INSTANCE.parse().unwrap()
    }

    fn phone() -> Joined {
        Joined::Tailscale {
            node: "node-phone".into(),
            name: Some("synthetic-phone".into()),
            os: Some(DeviceOs::Ios),
        }
    }

    /// Saves what waits in `directory`, as the writer's thread does in the installed one.
    fn save(writer: &Writer, directory: &PrivateTestDirectory) {
        writer.save_waiting(|| Ok(directory.path().to_path_buf()));
    }

    fn saved(directory: &PrivateTestDirectory, document: serde_json::Value) {
        let bytes = serde_json::to_vec(&document).unwrap();
        // Saved as a host saves it: a file written any other way is one a read refuses for
        // that alone on Windows, where an elevated process owns what it makes as
        // Administrators and not as this user.
        sibling::replace(directory.path(), FILE_NAME, &bytes).unwrap();
    }

    #[test]
    fn a_session_is_saved_as_it_begins_and_cleared_as_it_ends() {
        let directory = PrivateTestDirectory::new();
        let writer = Writer::new();
        assert!(read_in(directory.path()).unwrap().is_none());
        assert_eq!(writer.wait(&instance(), Some(phone())), (1, true));
        save(&writer, &directory);
        let first = HostPeer {
            instance: instance(),
            session: 1,
            joined: phone(),
        };
        assert!(read_in(directory.path()).unwrap() == Some(first));
        assert_eq!(writer.wait(&instance(), None), (1, true));
        save(&writer, &directory);
        assert!(read_in(directory.path()).unwrap().is_none());
        // The next session is another one, also of the same device.
        let lan = Joined::Lan {
            device: "a1b2c3d4e5f6".into(),
        };
        assert_eq!(writer.wait(&instance(), Some(lan.clone())), (2, true));
        save(&writer, &directory);
        let read = read_in(directory.path()).unwrap().unwrap();
        assert!((read.session, read.joined) == (2, lan));
    }

    /// A session can end before the save of its beginning ran. The file must not be left
    /// saying that the device is there.
    #[test]
    fn what_is_noted_while_a_save_waits_replaces_it_and_the_last_word_is_kept() {
        let directory = PrivateTestDirectory::new();
        let writer = Writer::new();
        assert_eq!(writer.wait(&instance(), Some(phone())), (1, true));
        // A thread is saving now: the next record waits for it, and starts none.
        assert_eq!(writer.wait(&instance(), None), (1, false));
        save(&writer, &directory);
        assert!(read_in(directory.path()).unwrap().is_none());
        let saved: Document =
            serde_json::from_slice(&std::fs::read(directory.path().join(FILE_NAME)).unwrap())
                .unwrap();
        assert!((saved.session, saved.peer) == (1, None));
        // Once nothing waits, the next record needs a thread again.
        assert_eq!(writer.wait(&instance(), Some(phone())), (2, true));
    }

    #[test]
    fn what_a_record_shows_is_held_to_the_rules_it_was_saved_by() {
        let directory = PrivateTestDirectory::new();
        let tailscale = |name: &str| {
            json!({"schema_version": 1, "instance": INSTANCE, "session": 3,
                "peer": {"tailscale": {"node": "node-phone", "name": name, "os": "android"}}})
        };
        saved(&directory, tailscale("esc\u{1b}[31m"));
        let read = read_in(directory.path()).unwrap().unwrap();
        let expected = Joined::Tailscale {
            node: "node-phone".into(),
            name: None,
            os: Some(DeviceOs::Android),
        };
        assert!((read.session, read.joined) == (3, expected));
        for hostile in [
            json!({"schema_version": 2, "instance": INSTANCE, "session": 1}),
            json!({"schema_version": 1, "instance": "not an instance", "session": 1}),
            json!({"schema_version": 1, "instance": INSTANCE, "session": 1, "login": "x"}),
            json!({"schema_version": 1, "instance": INSTANCE, "session": 1,
                "peer": {"tailscale": {"node": "not a node id"}}}),
            json!({"schema_version": 1, "instance": INSTANCE, "session": 1,
                "peer": {"tailscale": {"node": "node-phone", "address": "192.0.2.10"}}}),
            json!({"schema_version": 1, "instance": INSTANCE, "session": 1,
                "peer": {"lan": {"device": "A1B2C3D4E5F6"}}}),
            json!({"schema_version": 1, "instance": INSTANCE, "session": 1,
                "peer": {"lan": {"device": "a1b2c3"}}}),
            json!({"schema_version": 1, "instance": INSTANCE, "session": 1,
                "peer": {"bluetooth": {}}}),
        ] {
            saved(&directory, hostile.clone());
            assert!(read_in(directory.path()).is_err(), "{hostile}");
        }
        sibling::replace(directory.path(), FILE_NAME, &vec![b' '; LIMIT + 1]).unwrap();
        assert!(read_in(directory.path()).is_err());
    }
}
