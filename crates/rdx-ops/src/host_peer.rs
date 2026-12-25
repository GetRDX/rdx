//! What a host start says of the devices that just tried to reach its host or joined it: one
//! line each, in its terminal or the interface's Host tab and never in a log (the QR
//! Tailscale pairing design, §4).
//!
//! Every line comes from the host's own records. A device that joined comes from the record
//! the host saves as a session begins (`host-peer.json`), and is said only of the host that
//! answers with the instance the record names. A device the host refused comes from the list
//! of refused devices that only the running host of a channel saves, and is said when it is
//! listed anew or tries again after this start first read the list. A pairing comes from the
//! store's approved records, which only the running host adds to, and is said when it is
//! new since this start first read them. A record that cannot be read says nothing.
//!
//! The same kind of line names a device at most once in five minutes: a refused device's own
//! device list asks the host for its status again and again.
use crate::discovery::tailnet::{self, OwnDevice};
use crate::host_access::snippet;
use rdx_session::access::{self, Asked, DeviceOs, HostPeer, Joined, Refusal};
use rdx_session::lan::pairings::{self, PairingRole, PairingStatus};
use rdx_words::peer::{self, Device, LetIn};
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

/// How long a line about one device keeps the same kind of line about it unsaid.
const QUIET: Duration = Duration::from_secs(5 * 60);
/// How often the store's records are read while the host listens on this network.
const PAIRINGS_EVERY: Duration = Duration::from_secs(2);

/// What the host's records say at one turn. Each is None where it could not be read, or was
/// not read this turn.
#[derive(Default)]
pub(crate) struct Records {
    pub(crate) peer: Option<HostPeer>,
    pub(crate) asked: Option<Vec<Asked>>,
    /// The approved pairings of devices that may control this computer, by id and generation.
    pub(crate) paired: Option<HashSet<(String, u64)>>,
    /// The names that computers paired over the local network reported for themselves.
    pub(crate) reported: BTreeMap<String, String>,
}

impl Records {
    /// Reads the installed channel's records, the store's only with `reads_pairings`.
    fn read(reads_pairings: bool) -> Self {
        Self {
            peer: access::host_peer().ok().flatten(),
            asked: access::asked().ok(),
            paired: reads_pairings.then(paired).flatten(),
            reported: pairings::installed_viewer_names(),
        }
    }
}

fn paired() -> Option<HashSet<(String, u64)>> {
    let listed = pairings::installed_pairings().ok()?;
    let is_approved = |pairing: &&pairings::LocalPairing| {
        pairing.role() == PairingRole::Host && pairing.status() == PairingStatus::Paired
    };
    let approved = listed.iter().filter(is_approved);
    Some(
        approved
            .map(|pairing| (pairing.id(), pairing.generation()))
            .collect(),
    )
}

/// The lines of one turn, and whether one of them says that a device joined.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct Said {
    pub(crate) lines: Vec<String>,
    pub(crate) has_joined: bool,
}

/// Which kind of line a device was named in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Joined,
    Refused,
    Paired,
}

/// What one host start has read of the records and said of them.
#[derive(Default)]
pub(crate) struct PeerLines {
    /// The last session said or passed over, of the instance that answered.
    session: Option<(String, u64)>,
    /// When each refused device last tried, as the list said when it was last read.
    asked: Option<HashMap<String, u64>>,
    paired: Option<HashSet<(String, u64)>>,
    said: HashMap<(Kind, String), Instant>,
    pairings_read_at: Option<Instant>,
}

impl PeerLines {
    /// Reads the records and says what is new in them, for the host that answers with
    /// `instance`. `has_lan` is whether that host listens on this network, where alone a
    /// pairing can be made. A run that `RDX_STATE_DIR` isolates reads nothing of the
    /// installed RDX.
    pub(crate) fn turn(&mut self, instance: &str, has_lan: bool) -> Said {
        if crate::discovery::state_dir_override().is_some() {
            return Said::default();
        }
        let now = Instant::now();
        let is_due = |at: Instant| now.saturating_duration_since(at) >= PAIRINGS_EVERY;
        let reads_pairings = has_lan && self.pairings_read_at.is_none_or(is_due);
        if reads_pairings {
            self.pairings_read_at = Some(now);
        }
        self.observe(instance, Records::read(reads_pairings), now, own_devices)
    }

    /// What is new in `records`. `tailnet` reads the owner's other devices as the local
    /// Tailscale lists them now. It is called at most once, and only for the command under
    /// the line of a refused device.
    fn observe(
        &mut self,
        instance: &str,
        records: Records,
        now: Instant,
        tailnet: impl FnOnce() -> Option<Vec<OwnDevice>>,
    ) -> Said {
        let mut said = Said::default();
        if let Some(paired) = records.paired {
            for id in self.paired_anew(paired) {
                self.say(&mut said, (Kind::Paired, id.clone()), now, || {
                    peer::paired_over_lan(&id)
                });
            }
        }
        if let Some(joined) = self.joined_anew(instance, records.peer) {
            let key = (Kind::Joined, joined_key(&joined).to_owned());
            let is_said = self.say(&mut said, key, now, || {
                joined_line(&joined, &records.reported)
            });
            said.has_joined |= is_said;
        }
        if let Some(asked) = records.asked {
            let (mut tailnet, peers) = (Some(tailnet), OnceCell::new());
            for refused in self.asked_anew(asked) {
                let key = (Kind::Refused, refused.node.clone());
                let mut own = || peers.get_or_init(|| tailnet.take().and_then(|read| read()));
                self.say(&mut said, key, now, || {
                    refused_line(&refused, || own().as_deref())
                });
            }
        }
        said
    }

    /// Says `line` unless a line of the same kind named the same device in the last five
    /// minutes. Whether it was said.
    fn say(
        &mut self,
        said: &mut Said,
        key: (Kind, String),
        now: Instant,
        line: impl FnOnce() -> String,
    ) -> bool {
        let is_quiet = |at: &Instant| now.saturating_duration_since(*at) < QUIET;
        if self.said.get(&key).is_some_and(is_quiet) {
            return false;
        }
        self.said.insert(key, now);
        said.lines.push(line());
        true
    }

    /// The device of a session of the host that answers with `instance` that was not looked
    /// at before.
    fn joined_anew(&mut self, instance: &str, peer: Option<HostPeer>) -> Option<Joined> {
        let peer = peer.filter(|peer| peer.instance.as_str() == instance)?;
        let session = Some((instance.to_owned(), peer.session));
        (std::mem::replace(&mut self.session, session.clone()) != session).then_some(peer.joined)
    }

    /// The devices listed anew, or that tried again, since the list was first read. The
    /// first read is what was so before: none of it is said.
    fn asked_anew(&mut self, asked: Vec<Asked>) -> Vec<Asked> {
        let earlier = self.asked.replace(
            asked
                .iter()
                .map(|device| (device.node.clone(), device.last_asked))
                .collect(),
        );
        let Some(earlier) = earlier else {
            return Vec::new();
        };
        let is_anew = |device: &Asked| {
            earlier
                .get(&device.node)
                .is_none_or(|last| device.last_asked > *last)
        };
        asked.into_iter().filter(is_anew).collect()
    }

    /// The pairings approved since the store's records were first read.
    fn paired_anew(&mut self, paired: HashSet<(String, u64)>) -> Vec<String> {
        let Some(earlier) = self.paired.replace(paired.clone()) else {
            return Vec::new();
        };
        let mut anew: Vec<String> = paired
            .difference(&earlier)
            .map(|(id, _)| id.clone())
            .collect();
        anew.sort();
        anew
    }
}

/// The owner's other devices as the local Tailscale lists them now, read as
/// `rdx host access snippet` reads them. None where they cannot be read.
fn own_devices() -> Option<Vec<OwnDevice>> {
    tailnet::read().ok().map(|reading| reading.tailnet.peers)
}

fn joined_key(joined: &Joined) -> &str {
    match joined {
        Joined::Tailscale { node, .. } => node,
        Joined::Lan { device } => device,
    }
}

fn device(name: Option<&str>, os: Option<DeviceOs>) -> Device<'_> {
    Device {
        name,
        os: os.map(DeviceOs::word),
    }
}

fn joined_line(joined: &Joined, reported: &BTreeMap<String, String>) -> String {
    match joined {
        Joined::Tailscale { name, os, .. } => {
            peer::joined_over_tailscale(device(name.as_deref(), *os))
        }
        Joined::Lan { device } => {
            peer::joined_over_lan(reported.get(device).map(String::as_str), device)
        }
    }
}

/// The line of a device that was refused. `own_devices` gives the owner's other devices as
/// Tailscale lists them now, and is asked only for the command that lets the device in.
fn refused_line<'a>(
    refused: &Asked,
    own_devices: impl FnOnce() -> Option<&'a [OwnDevice]>,
) -> String {
    let device = device(refused.name.as_deref(), refused.os);
    match refused.reason {
        Refusal::GrantNotUnderstood => peer::refused_not_understood(device),
        Refusal::NotGranted => {
            let word = own_devices().and_then(|peers| command_word(&refused.node, peers));
            let let_in = word.as_deref().map_or(LetIn::Choose, LetIn::Command);
            peer::refused_not_granted(device, let_in)
        }
    }
}

/// The word that `rdx host access snippet` takes for the device with `node` and for no
/// other of `peers`, as its own list of the devices gives it (`snippet::offer`). The name
/// the list of refused devices kept is not that word: it can stand for another device by
/// now, or be the beginning of another's name. None where Tailscale lists the device no
/// longer, or no name of it stands for it alone and can be typed as one word.
fn command_word(node: &str, peers: &[OwnDevice]) -> Option<String> {
    let device = peers.iter().find(|peer| peer.node == node)?;
    snippet::name_of(device, peers).and_then(snippet::shell_word)
}

/// The device in a session with the host that answers with `instance`, for the app's page of
/// this computer. Said only while the host's own word `occupancy` is `in_use` and the record
/// `peer` names that same instance: a record of another instance is an earlier host's, and a
/// record beside any other word is of a session that is not open now. A LAN device's name is
/// the one it reported of itself, and only while its pairing is among `paired` (approved and
/// not forgotten); otherwise it has no name.
pub fn viewer_of(
    instance: &str,
    occupancy: &str,
    session: Option<u64>,
    peer: Option<HostPeer>,
    reported: &BTreeMap<String, String>,
    paired: Option<&HashSet<(String, u64)>>,
) -> Option<rdx_control::app_bridge::HostViewer> {
    use rdx_control::app_bridge::{HostViewer, ViewerRoute};
    if occupancy != "in_use" {
        return None;
    }
    // The record must be of the session the host says is in: a save it has not yet made
    // leaves the record of the session before, which names a device that left.
    let session = session?;
    let peer = peer.filter(|peer| peer.instance.as_str() == instance && peer.session == session)?;
    Some(match peer.joined {
        Joined::Tailscale { name, .. } => HostViewer {
            name,
            route: ViewerRoute::Tailscale,
        },
        Joined::Lan { device } => {
            let is_listed = paired.is_some_and(|paired| paired.iter().any(|(id, _)| *id == device));
            HostViewer {
                name: is_listed.then(|| reported.get(&device).cloned()).flatten(),
                route: ViewerRoute::Lan,
            }
        }
    })
}

/// [`viewer_of`] with the installed channel's records, read now.
pub fn installed_viewer(
    instance: &str,
    occupancy: &str,
    session: Option<u64>,
) -> Option<rdx_control::app_bridge::HostViewer> {
    if occupancy != "in_use" || session.is_none() {
        return None;
    }
    let peer = access::host_peer().ok().flatten()?;
    // The pairing store and the names devices reported are read only for a LAN device.
    let (reported, paired) = match peer.joined {
        Joined::Lan { .. } => (pairings::installed_viewer_names(), paired()),
        Joined::Tailscale { .. } => (BTreeMap::new(), None),
    };
    viewer_of(
        instance,
        occupancy,
        session,
        Some(peer),
        &reported,
        paired.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
    const OTHER: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";

    fn joined(instance: &str, session: u64, joined: Joined) -> Records {
        Records {
            peer: Some(HostPeer {
                instance: instance.parse().unwrap(),
                session,
                joined,
            }),
            ..Records::default()
        }
    }

    fn phone() -> Joined {
        Joined::Tailscale {
            node: "node-phone".into(),
            name: Some("synthetic-phone".into()),
            os: Some(DeviceOs::Ios),
        }
    }

    /// The page names the device of the open session only of the host that answers, only
    /// while that host says a device is in and the record is of the session it says is in,
    /// and a LAN device's own name only while its pairing is listed.
    #[test]
    fn the_viewer_is_named_only_for_the_answering_host_while_a_device_is_in() {
        use rdx_control::app_bridge::{HostViewer, ViewerRoute};
        let peer = |instance: &str, joined: Joined| HostPeer {
            instance: instance.parse().unwrap(),
            session: 1,
            joined,
        };
        let none = BTreeMap::new();
        assert_eq!(
            viewer_of(
                INSTANCE,
                "in_use",
                Some(1),
                Some(peer(INSTANCE, phone())),
                &none,
                None
            ),
            Some(HostViewer {
                name: Some("synthetic-phone".into()),
                route: ViewerRoute::Tailscale
            })
        );
        // Another instance's record is an earlier host's.
        assert_eq!(
            viewer_of(
                INSTANCE,
                "in_use",
                Some(1),
                Some(peer(OTHER, phone())),
                &none,
                None
            ),
            None
        );
        // Any word but in_use names nobody, the record left from a session that ended too.
        for word in [
            "vacant",
            "admitting",
            "draining",
            "cleanup_uncertain",
            "new_word",
        ] {
            assert_eq!(
                viewer_of(
                    INSTANCE,
                    word,
                    Some(1),
                    Some(peer(INSTANCE, phone())),
                    &none,
                    None
                ),
                None,
                "{word}"
            );
        }
        assert_eq!(
            viewer_of(INSTANCE, "in_use", Some(1), None, &none, None),
            None
        );
        // The record of the session before, which a save has not yet replaced, names nobody
        // while the next session is in; nor does any record beside a host that gives no
        // session number.
        for session in [Some(2), None] {
            assert_eq!(
                viewer_of(
                    INSTANCE,
                    "in_use",
                    session,
                    Some(peer(INSTANCE, phone())),
                    &none,
                    None
                ),
                None,
                "{session:?}"
            );
        }

        let lan = || Joined::Lan {
            device: "device-1".into(),
        };
        let reported = BTreeMap::from([("device-1".to_owned(), "synthetic-laptop".to_owned())]);
        let listed = HashSet::from([("device-1".to_owned(), 1)]);
        let other = HashSet::from([("device-2".to_owned(), 1)]);
        let named = |paired: Option<&HashSet<(String, u64)>>| {
            viewer_of(
                INSTANCE,
                "in_use",
                Some(1),
                Some(peer(INSTANCE, lan())),
                &reported,
                paired,
            )
        };
        assert_eq!(
            named(Some(&listed)),
            Some(HostViewer {
                name: Some("synthetic-laptop".into()),
                route: ViewerRoute::Lan
            })
        );
        // A name outlasting its pairing, or a store that could not be read, names nobody.
        for paired in [Some(&other), None] {
            assert_eq!(
                named(paired),
                Some(HostViewer {
                    name: None,
                    route: ViewerRoute::Lan
                })
            );
        }
    }

    fn lines(said: Said) -> Vec<String> {
        said.lines
    }

    /// The tailnet of a turn whose lines need none of the owner's devices.
    fn unread() -> Option<Vec<OwnDevice>> {
        panic!("the tailnet is read only for a line about a refused device")
    }

    /// One of the owner's devices as the local Tailscale lists it.
    fn own(node: &str, name: &str, tailscale_name: &str) -> OwnDevice {
        OwnDevice {
            node: node.into(),
            name: name.into(),
            tailscale_name: tailscale_name.into(),
            addresses: Vec::new(),
        }
    }

    #[test]
    fn a_device_that_joins_the_answering_host_is_named_once_in_five_minutes() {
        let mut lines_of = PeerLines::default();
        let start = Instant::now();
        let mut at = |records, after: u64| {
            lines_of.observe(
                INSTANCE,
                records,
                start + Duration::from_secs(after),
                unread,
            )
        };
        // A record of another host says nothing of this one.
        assert!(at(joined(OTHER, 1, phone()), 0) == Said::default());
        let first = at(joined(INSTANCE, 1, phone()), 1);
        assert!(first.has_joined);
        assert_eq!(
            lines(first),
            ["synthetic-phone (iOS) joined over Tailscale."]
        );
        // The same session, read again, and the next one within five minutes.
        assert!(at(joined(INSTANCE, 1, phone()), 2) == Said::default());
        assert!(at(joined(INSTANCE, 2, phone()), 60) == Said::default());
        let later = at(joined(INSTANCE, 3, phone()), 1 + QUIET.as_secs());
        assert_eq!(
            lines(later),
            ["synthetic-phone (iOS) joined over Tailscale."]
        );

        let lan = || Joined::Lan {
            device: "3f9a0b1c2d3e".into(),
        };
        let mut named = joined(INSTANCE, 4, lan());
        named
            .reported
            .insert("3f9a0b1c2d3e".into(), "iPhone".into());
        let said = lines(at(named, 400));
        assert_eq!(
            said,
            ["~iPhone (device 3f9a…) joined over the local network."]
        );
        let mut lines_of = PeerLines::default();
        let unnamed = lines_of.observe(INSTANCE, joined(INSTANCE, 1, lan()), start, unread);
        let line = "A paired device (device 3f9a…) joined over the local network.";
        assert_eq!(lines(unnamed), [line]);
    }

    fn asked(node: &str, name: Option<&str>, last_asked: u64, reason: Refusal) -> Asked {
        Asked {
            node: node.into(),
            name: name.map(str::to_owned),
            addresses: vec![IpAddr::from([192, 0, 2, 10])],
            first_asked: 1_790_000_000,
            last_asked,
            reason,
            os: Some(DeviceOs::Ios),
        }
    }

    fn listed(devices: Vec<Asked>) -> Records {
        Records {
            asked: Some(devices),
            ..Records::default()
        }
    }

    #[test]
    fn a_refused_device_is_said_when_the_host_lists_it_anew_and_not_for_what_was_listed() {
        let mut lines_of = PeerLines::default();
        let start = Instant::now();
        let tailnet = || {
            Some(vec![
                own("node-a", "synthetic-phone", "synthetic-phone"),
                own("node-b", "Synthetic Tablet", ""),
                own("node-c", "$(odd)", ""),
            ])
        };
        let mut at = |records, after: u64| {
            let at = start + Duration::from_secs(after);
            lines(lines_of.observe(INSTANCE, records, at, tailnet))
        };
        let earlier = asked("node-a", Some("synthetic-phone"), 100, Refusal::NotGranted);
        assert!(at(listed(vec![earlier.clone()]), 0).is_empty());
        // A list that could not be read changes nothing of what was read before.
        assert!(at(Records::default(), 1).is_empty());
        let tried = asked("node-a", Some("synthetic-phone"), 160, Refusal::NotGranted);
        let blank = asked("node-b", Some("Synthetic Tablet"), 160, Refusal::NotGranted);
        let said = at(listed(vec![tried.clone(), blank]), 2);
        let command = "synthetic-phone (iOS), one of your Tailscale devices, tried to join and \
            has no RDX grant. To let it in: rdx host access snippet synthetic-phone, then add \
            the lines in the Tailscale admin console.";
        let quoted = "rdx host access snippet \"Synthetic Tablet\", then add";
        assert_eq!(said[0], command);
        assert!(said[1].contains(quoted), "{}", said[1]);
        // It tries again within five minutes: nothing more is said of it.
        let again = asked("node-a", Some("synthetic-phone"), 220, Refusal::NotGranted);
        assert!(at(listed(vec![again]), 70).is_empty());
        // A device whose name no shell takes as one word, and one whose grant is unreadable.
        let odd = asked("node-c", Some("$(odd)"), 300, Refusal::NotGranted);
        let unnamed = asked("node-d", None, 300, Refusal::GrantNotUnderstood);
        let said = at(listed(vec![odd, unnamed]), 80);
        assert!(said[0].ends_with(CHOOSE), "{}", said[0]);
        assert_eq!(
            said[1],
            "One of your Tailscale devices (iOS) tried to join, and its RDX \
            grant has a value this RDX cannot read. Run rdx host access to see it."
        );
    }

    fn approved(pairs: &[(&str, u64)]) -> Records {
        let paired = pairs
            .iter()
            .map(|(id, generation)| ((*id).to_owned(), *generation));
        Records {
            paired: Some(paired.collect()),
            ..Records::default()
        }
    }

    const CHOOSE: &str = "To let it in: run rdx host access snippet, find it there and add its \
        lines in the Tailscale admin console.";

    /// The command under a refused device's line is the word `rdx host access snippet`
    /// takes for that device and no other, among the owner's devices as Tailscale lists
    /// them now. The name the list of refused devices kept can stand for another one: two
    /// devices report one host name and Tailscale gives each its own, a kept name is cut
    /// short to the beginning of another device's, a device is renamed or gone.
    #[test]
    fn a_refused_devices_command_names_that_device_and_never_another() {
        let peers = vec![
            own("node-a", "garden-shed", "garden-shed"),
            own("node-b", "garden-shed", "garden-shed-1"),
            own("node-c", "studio-mac-mini", "studio-mac-mini"),
        ];
        let mut lines_of = PeerLines::default();
        let start = Instant::now();
        let mut at = |devices, after: u64, tailnet: Option<Vec<OwnDevice>>| {
            let at = start + Duration::from_secs(after);
            lines(lines_of.observe(INSTANCE, listed(devices), at, || tailnet))
        };
        assert!(at(Vec::new(), 0, None).is_empty());
        // `garden-shed` is the name Tailscale gives node-a, and `studio` the beginning of
        // node-c's: typed, each would print the lines for that other device.
        let shared = asked("node-b", Some("garden-shed"), 100, Refusal::NotGranted);
        let gone = asked("node-x", Some("studio"), 100, Refusal::NotGranted);
        let said = at(vec![shared, gone], 1, Some(peers));
        let its_own = "To let it in: rdx host access snippet garden-shed-1, then add";
        assert!(said[0].contains(its_own), "{}", said[0]);
        assert!(said[1].ends_with(CHOOSE), "{}", said[1]);
        // Where the tailnet cannot be read, no name is known to stand for the device.
        let listed_a = asked("node-a", Some("garden-shed"), 100, Refusal::NotGranted);
        let said = at(vec![listed_a], 2, None);
        assert!(said[0].ends_with(CHOOSE), "{}", said[0]);
    }

    #[test]
    fn a_pairing_is_said_once_it_is_approved_and_the_ones_there_before_are_not() {
        let mut lines_of = PeerLines::default();
        let now = Instant::now();
        let mut at = |records| lines(lines_of.observe(INSTANCE, records, now, unread));
        assert!(at(approved(&[("a1b2c3d4e5f6", 1)])).is_empty());
        // A turn that did not read the store changes nothing of what was read before.
        assert!(at(Records::default()).is_empty());
        let said = at(approved(&[("a1b2c3d4e5f6", 1), ("3f9a0b1c2d3e", 1)]));
        assert_eq!(
            said,
            ["A device paired over the local network (device 3f9a…)."]
        );
        // Paired again, which makes another generation.
        let said = at(approved(&[("a1b2c3d4e5f6", 2), ("3f9a0b1c2d3e", 1)]));
        assert_eq!(
            said,
            ["A device paired over the local network (device a1b2…)."]
        );
    }
}
