//! The home window's list and its pairing, through the facade, with the system stood in for
//! only at its edge: which Tailscale answers and with what status, what a machine's host
//! answers a status check, and which hosts announce themselves on this network. The
//! pairing store is a real one of the test's own, and a pairing is the real exchange with
//! the host end in process.

use super::host::{Host, HostOptions};
use super::{pair, paired, wait_for, wait_for_within, Lines, Root, Shell, Viewer, CODE, TURN};
use crate::directory::{Holding, Nearby, NearbyHost, Probe, Search, Sources};
use crate::facade::*;
use crate::pairing::{self, StoreRole, CHECK_WITHIN};
use crate::store::pairing_store;
use rdx_devices::discovery::{NoProgram, SavedDeviceState, SavedLanDevice};
use rdx_session::lan::discovery::key_digest;
use rdx_session::lan::{
    ExperimentalLanHelper, ExperimentalStoreChannel, SavedPairing, SavedPairingState, StoreError,
};
use rdx_session::{
    Answer, Asked, Changes, Error, HostIdentity, HostObservation, HostStatus, LocalTailscale,
    NoAnswer, NodeId, PeerPath, Peers, PublicTarget,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// What `rdx join` says of a code the host did not take, written out: the sentence is the
/// contract, and the app must not word the outcome another way.
const PAIRING_FAILED: &str = "Pairing failed. Check the host code and try again.";
/// What it says of a host that could not be reached.
const CONNECTION_FAILED: &str =
    "The host connection failed. Check that the host is on and reachable, \
    then try again. If it still fails, forget the host and pair again with a new code.";

/// An address of the tailnet's own range, put together here so that no such address stands
/// in the source.
fn tailnet_address(last: u8) -> String {
    Ipv4Addr::new(100, 64, 0, last).to_string()
}

fn machine(node: &str, name: &str, last: u8, is_online: bool) -> String {
    let address = tailnet_address(last);
    format!(
        r#""{node}":{{"ID":"{node}","UserID":1,"HostName":"{name}","Online":{is_online},"TailscaleIPs":["{address}"]}}"#
    )
}

fn status(machines: &[String]) -> String {
    let machines = machines.join(",");
    format!(
        r#"{{"BackendState":"Running","Self":{{"ID":"self","UserID":1}},"Peer":{{{machines}}}}}"#
    )
}

/// A local Tailscale that gives the status it holds, counts how often it was asked for it,
/// and ticks when the test says.
struct Tailnet {
    status: Mutex<String>,
    reads: AtomicU32,
    ticks: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Tailnet {
    fn with(status: String) -> (Arc<Self>, mpsc::Sender<()>) {
        let (tick, ticks) = mpsc::channel(1);
        let tailnet = Self {
            status: Mutex::new(status),
            reads: AtomicU32::new(0),
            ticks: Mutex::new(Some(ticks)),
        };
        (Arc::new(tailnet), tick)
    }

    /// Whether the directory follows its changes, which it asks for once its lookup gave it.
    fn is_followed(&self) -> bool {
        self.ticks.lock().unwrap().is_none()
    }
}

impl LocalTailscale for Tailnet {
    fn status(&self, _peers: Peers) -> Asked<'_, Answer> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let status = Answer::new(self.status.lock().unwrap().clone().into_bytes());
        Box::pin(async move { status })
    }
    fn whois(&self, _proto: rdx_session::Proto, _about: rdx_session::Subject) -> Asked<'_, Answer> {
        Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
    }
    fn path<'a>(&'a self, _node: &'a NodeId) -> Asked<'a, PeerPath> {
        Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
    }
    fn changes(&self) -> Changes {
        let ticks = self.ticks.lock().unwrap().take();
        ticks.map_or_else(Changes::none, Changes::new)
    }
}

/// What a machine's host answers a status check.
#[derive(Clone, Copy)]
enum Says {
    Available,
    /// It knows this device for one of its owner's and does not let it in.
    Refuses,
}

/// The surroundings of a test: its Tailscale, its hosts' answers and its network.
struct Around {
    tailscale: Result<Arc<Tailnet>, NoProgram>,
    /// By Tailscale node. A machine that is not named gives no answer.
    says: Mutex<BTreeMap<&'static str, Says>>,
    /// The nodes whose hosts were asked, in order.
    asked: Mutex<Vec<String>>,
    /// False while the hosts' answers are held back.
    answering: watch::Sender<bool>,
    hosts: Vec<NearbyHost>,
    search: Search,
    /// While true, the lookup of the local Tailscale panics, as a library call of a pass
    /// may: the pass's read then fails.
    is_failing: AtomicBool,
    /// How many lookups the test failed.
    failed: AtomicU32,
    /// While the test holds it, the search of this network, and with it a pass, waits.
    searching: Mutex<()>,
    /// How many searches of this network began: one for each pass's first half.
    searches: AtomicU32,
}

impl Around {
    fn new(tailscale: Result<Arc<Tailnet>, NoProgram>) -> Self {
        Self {
            tailscale,
            says: Mutex::default(),
            asked: Mutex::default(),
            answering: watch::channel(true).0,
            hosts: Vec::new(),
            search: Search::Whole,
            is_failing: AtomicBool::new(false),
            failed: AtomicU32::new(0),
            searching: Mutex::default(),
            searches: AtomicU32::new(0),
        }
    }

    fn asked(&self, node: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|asked| *asked == node).count()
    }
}

impl Sources for Around {
    fn tailscale(&self) -> Result<Arc<dyn LocalTailscale>, NoProgram> {
        if self.is_failing.load(Ordering::SeqCst) {
            self.failed.fetch_add(1, Ordering::SeqCst);
            panic!("the test fails this read");
        }
        let tailnet = self.tailscale.clone()?;
        Ok(tailnet)
    }

    /// A check asks the Tailscale it was handed who this computer is, as a real one does,
    /// before its host answers.
    fn probe(&self, target: PublicTarget, tailscale: Arc<dyn LocalTailscale>) -> Probe {
        let node = target.expected_node().unwrap_or_default().to_owned();
        self.asked.lock().unwrap().push(node.clone());
        let says = self.says.lock().unwrap().get(node.as_str()).copied();
        let address = target.endpoints()[0].socket_addr();
        let mut answering = self.answering.subscribe();
        Box::pin(async move {
            let _ = tailscale.status(Peers::Omitted).await;
            let _ = answering.wait_for(|is_answering| *is_answering).await;
            match says {
                Some(Says::Available) => Ok(HostObservation {
                    address,
                    host: HostIdentity {
                        node,
                        instance: "a".repeat(64).parse().unwrap(),
                    },
                    status: HostStatus {
                        availability: Default::default(),
                        listener: "listening".into(),
                        screen_capture: "granted".into(),
                        accessibility: "granted".into(),
                        desktop: "verification_pending".into(),
                        occupancy: "vacant".into(),
                    },
                }),
                Some(Says::Refuses) => Err(Error::NotPermitted),
                None => Err(Error::ConnectionTimeout),
            }
        })
    }

    fn nearby(&self) -> Nearby {
        self.searches.fetch_add(1, Ordering::SeqCst);
        drop(self.searching.lock().unwrap());
        Nearby {
            hosts: self.hosts.clone(),
            search: self.search,
        }
    }
}

/// What a shell was told.
#[derive(Default)]
struct Told {
    rows: AtomicU32,
    pairing: Mutex<Vec<PairingState>>,
}

impl DirectoryEvents for Told {
    fn on_rows(&self) {
        self.rows.fetch_add(1, Ordering::AcqRel);
    }
    fn on_pairing(&self, state: PairingState) {
        self.pairing.lock().unwrap().push(state);
    }
}

impl Told {
    fn pairing(&self) -> Vec<PairingState> {
        self.pairing.lock().unwrap().clone()
    }

    fn wait_for_pairing(&self, state: &PairingState) {
        wait_for("a pairing state", || self.pairing().last() == Some(state));
    }

    /// What the code that was sent came to.
    fn answer(&self) -> PairingState {
        let is_answer = |state: &PairingState| {
            matches!(state, PairingState::Paired | PairingState::Failed { .. })
        };
        wait_for("the end of the code exchange", || {
            self.pairing().last().is_some_and(is_answer)
        });
        self.pairing().pop().unwrap()
    }
}

fn entering(shown: &str, is_complete: bool) -> PairingState {
    PairingState::Entering {
        shown: shown.to_owned(),
        is_complete,
    }
}

/// A shell with the pairing store at `root`, no interface of its own and no settings.
fn shell(root: &str) -> (Arc<Shell>, Arc<Lines>) {
    let lines = Arc::new(Lines::default());
    let shell = Shell {
        root: root.to_owned(),
        lines: lines.clone(),
        has_interface: AtomicBool::new(false),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    };
    (Arc::new(shell), lines)
}

fn started(shell: Arc<Shell>, around: &Arc<Around>) -> (Arc<DeviceDirectory>, Arc<Told>) {
    started_holding(shell, around, Holding::Shared)
}

/// [`started`] for a directory that borrows the pairing store's outbound role, as the RDX
/// interface's does (`DeviceDirectory::start_borrowing`).
fn borrowing(shell: Arc<Shell>, around: &Arc<Around>) -> (Arc<DeviceDirectory>, Arc<Told>) {
    started_holding(shell, around, Holding::Borrowed)
}

fn started_holding(
    shell: Arc<Shell>,
    around: &Arc<Around>,
    holding: Holding,
) -> (Arc<DeviceDirectory>, Arc<Told>) {
    let told = Arc::new(Told::default());
    let directory = DeviceDirectory::started(shell, told.clone(), around.clone(), holding);
    (directory.unwrap(), told)
}

/// Closes `directory` and waits for its thread to end, which lets go of `told`: the shell is
/// told nothing more after this.
fn closed(directory: &DeviceDirectory, told: &Arc<Told>) {
    directory.close();
    wait_for("the directory's thread to end", || {
        Arc::strong_count(told) == 1
    });
}

/// A process owns four pairing stores at a time, so a test that opens one takes its turn
/// with the tests that run a host (which take it by starting theirs).
fn turn() -> MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The code the host shows, as a person pastes it.
fn code() -> String {
    String::from_utf8(CODE.to_vec()).unwrap()
}

/// A host that announces itself on this network at `route`.
fn announced(name: &str, route: SocketAddr) -> NearbyHost {
    NearbyHost {
        id: 7,
        name: name.to_owned(),
        routes: vec![route],
        key_hint: None,
    }
}

/// The row with a Pair button, once the list has one.
fn pairable(directory: &DeviceDirectory) -> DeviceRow {
    let find = || {
        directory
            .rows(String::new())
            .into_iter()
            .find(|row| row.can_pair)
    };
    wait_for("a row with a Pair button", || find().is_some());
    find().unwrap()
}

/// Opens the store at `root` as another holder would, `rdx tui` for one, once whoever
/// held it has let go. A holder lets go on a thread of its own, a moment after it said so.
pub(super) async fn other_holder(root: &Path) -> ExperimentalLanHelper {
    let channel = ExperimentalStoreChannel::Development;
    let until = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        match ExperimentalLanHelper::open(root.to_owned(), channel, until).await {
            Err(StoreError::Busy) => tokio::time::sleep(Duration::from_millis(20)).await,
            opened => break opened.expect("the store, once it was let go of"),
        }
    }
}

/// What the store at `root` holds, read by another holder: so the directory has let go.
fn saved_in(root: &Path) -> Vec<SavedPairing> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let other = other_holder(root).await;
        let until = tokio::time::Instant::now() + Duration::from_secs(10);
        other.saved_pairings(until).await.unwrap()
    })
}

/// The list as a shell draws it: the library's groups in its order, each row with the
/// library's label and with what a click on it does. A host that refused this device has
/// its row say so in full and offers nothing to join; an offline machine is in the last
/// group; the name narrows the rows whatever its case; and a group that lists nothing says
/// so, except Offline. A person's refresh asks every host again, also the one that refused.
#[test]
fn the_list_shows_the_librarys_groups_labels_and_what_a_click_joins() {
    let machines = [
        machine("n-studio", "studio-mac", 1, true),
        machine("n-attic", "attic-pc", 2, true),
        machine("n-garage", "garage-mini", 3, false),
    ];
    let (tailnet, _tick) = Tailnet::with(status(&machines));
    let around = Arc::new(Around::new(Ok(tailnet)));
    *around.says.lock().unwrap() =
        BTreeMap::from([("n-studio", Says::Available), ("n-attic", Says::Refuses)]);
    let (_turn, root) = (turn(), Root::new("viewer"));
    let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &around);
    wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);

    let rows = directory.rows(String::new());
    let shown: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.name.as_str(),
                row.group,
                row.status,
                row.status_label.as_str(),
            )
        })
        .collect();
    let (available, refused, offline) = (
        rdx_words::AVAILABLE.full,
        rdx_words::NOT_AUTHORIZED.full,
        rdx_words::OFFLINE.full,
    );
    assert_eq!(
        shown,
        [
            (
                "studio-mac",
                DeviceGroup::Tailscale,
                DeviceStatus::Available,
                available
            ),
            (
                "attic-pc",
                DeviceGroup::Tailscale,
                DeviceStatus::NotAuthorized,
                refused
            ),
            (
                "garage-mini",
                DeviceGroup::Offline,
                DeviceStatus::Offline,
                offline
            ),
        ]
    );
    let joins = Target::Tailscale {
        device: tailnet_address(1),
    };
    assert_eq!(rows[0].target, Some(joins));
    assert_eq!(rows[0].refusal, None);
    assert_eq!(
        rows[1].target, None,
        "a host that refused offers no Connect"
    );
    assert_eq!(rows[1].refusal.as_deref(), Some(rdx_words::NOT_ALLOWED));
    assert_eq!(rows[2].target, None);
    assert!(rows.iter().all(|row| !row.can_pair));

    let narrowed = directory.rows("STUDIO".to_owned());
    assert_eq!(narrowed, [rows[0].clone()]);
    let on_this_network = GroupNotice {
        group: DeviceGroup::Local,
        sentence: "None found on this network.".to_owned(),
    };
    assert_eq!(directory.notices(), [on_this_network]);

    assert_eq!(around.asked("n-attic"), 1);
    directory.refresh();
    wait_for("the host that refused to be asked again", || {
        around.asked("n-attic") == 2
    });
    directory.close();
}

/// A machine online in Tailscale whose RDX host gives no answer is listed under Not
/// responding, and the Tailscale group it left says that none there answers. A group the
/// person hides leaves the rows and the notices, says how many rows it holds, and stays
/// hidden for the next directory over the same settings, which `rdx tui` reads too.
#[test]
fn a_silent_host_has_its_own_group_and_a_hidden_group_stays_hidden_for_the_next_directory() {
    let machines = [
        machine("n-attic", "attic-pc", 2, true),
        machine("n-garage", "garage-mini", 3, false),
    ];
    let (tailnet, _tick) = Tailnet::with(status(&machines));
    let around = Arc::new(Around::new(Ok(tailnet)));
    let (_turn, root) = (turn(), Root::new("viewer"));
    let settings = Root::new("settings");
    let shell_with_settings = || {
        let (shell, _) = shell(root.0.to_str().unwrap());
        let mut shell = Arc::into_inner(shell).unwrap();
        shell.settings = Some(settings.0.to_str().unwrap().to_owned());
        Arc::new(shell)
    };
    let (directory, told) = started(shell_with_settings(), &around);
    wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);
    let groups = |directory: &DeviceDirectory| -> Vec<(String, DeviceGroup)> {
        let rows = directory.rows(String::new()).into_iter();
        rows.map(|row| (row.name, row.group)).collect()
    };
    assert_eq!(
        groups(&directory),
        [
            ("attic-pc".to_owned(), DeviceGroup::NotResponding),
            ("garage-mini".to_owned(), DeviceGroup::Offline),
        ]
    );
    let none_answering = GroupNotice {
        group: DeviceGroup::Tailscale,
        sentence: rdx_words::NONE_ANSWERING.to_owned(),
    };
    assert!(directory.notices().contains(&none_answering));
    assert_eq!(directory.hidden_groups(), []);

    let told_before = told.rows.load(Ordering::Acquire);
    directory.set_group_hidden(DeviceGroup::NotResponding, true);
    assert_eq!(
        groups(&directory),
        [("garage-mini".to_owned(), DeviceGroup::Offline)],
        "at once"
    );
    let hidden = HiddenGroup {
        group: DeviceGroup::NotResponding,
        count: 1,
        sentence: "1 device hidden".to_owned(),
    };
    assert_eq!(directory.hidden_groups(), [hidden]);
    wait_for("the shell to be told", || {
        told.rows.load(Ordering::Acquire) > told_before
    });
    directory.set_group_hidden(DeviceGroup::Tailscale, true);
    wait_for("the second change to be saved", || {
        rdx_devices::device_groups::load(&settings.0).is_hidden(rdx_devices::rows::Group::Tailscale)
    });
    assert!(!directory
        .notices()
        .iter()
        .any(|n| n.group == DeviceGroup::Tailscale));
    directory.close();

    // The shell is told of the saved groups before a pass reads, so this waits for the pass.
    let (next, _told) = started(shell_with_settings(), &around);
    wait_for("the next list", || next.list_read() == ListRead::Read);
    let hidden_now: Vec<DeviceGroup> = next.hidden_groups().into_iter().map(|h| h.group).collect();
    assert_eq!(
        hidden_now,
        [DeviceGroup::Tailscale, DeviceGroup::NotResponding]
    );
    next.set_group_hidden(DeviceGroup::NotResponding, false);
    assert_eq!(
        groups(&next)[0],
        ("attic-pc".to_owned(), DeviceGroup::NotResponding)
    );
    next.close();
}

/// A pass whose read fails tells the shell that the list could not be read, and lists
/// nothing. A pass that then reads lists its rows, says the list was read, and tells the
/// shell again.
#[test]
fn a_pass_that_fails_says_so_and_a_pass_that_reads_after_it_lists() {
    let (tailnet, _tick) = Tailnet::with(status(&[machine("n-studio", "studio-mac", 1, true)]));
    let around = Arc::new(Around::new(Ok(tailnet)));
    *around.says.lock().unwrap() = BTreeMap::from([("n-studio", Says::Available)]);
    around.is_failing.store(true, Ordering::SeqCst);
    let (directory, told) = started(shell("").0, &around);
    wait_for("the failure to be told", || {
        told.rows.load(Ordering::Acquire) > 0
    });
    assert_eq!(directory.list_read(), ListRead::Failed);
    assert!(directory.rows(String::new()).is_empty());

    let told_before = told.rows.load(Ordering::Acquire);
    around.is_failing.store(false, Ordering::SeqCst);
    directory.refresh();
    wait_for("a pass that reads", || {
        directory.list_read() == ListRead::Read
    });
    let names: Vec<String> = directory
        .rows(String::new())
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(names, ["studio-mac"]);
    wait_for("the shell to be told", || {
        told.rows.load(Ordering::Acquire) > told_before
    });
    directory.close();
}

/// A refresh turns a failed list back to waiting at once, on the caller's thread, so a
/// failure the shell has not yet handled does not pull a Retry back to the failure. A pass
/// that then fails again is told again.
#[test]
fn a_refresh_waits_at_once_and_a_pass_that_fails_again_is_told_again() {
    let (tailnet, _tick) = Tailnet::with(status(&[]));
    let around = Arc::new(Around::new(Ok(tailnet)));
    around.is_failing.store(true, Ordering::SeqCst);
    let (directory, told) = started(shell("").0, &around);
    wait_for("the failure to be told", || {
        told.rows.load(Ordering::Acquire) > 0
    });
    assert_eq!(directory.list_read(), ListRead::Failed);

    let told_before = told.rows.load(Ordering::Acquire);
    directory.refresh();
    assert_eq!(directory.list_read(), ListRead::Waiting, "at once");
    wait_for("the second failure to be told", || {
        told.rows.load(Ordering::Acquire) > told_before
    });
    assert_eq!(directory.list_read(), ListRead::Failed);
    directory.close();
}

/// A directory that starts with a group saved hidden tells the shell before any pass has
/// read the list, so a window's filter marks follow the saved groups while it waits.
#[test]
fn groups_saved_hidden_are_told_before_a_pass_reads_the_list() {
    let (tailnet, _tick) = Tailnet::with(status(&[]));
    let around = Arc::new(Around::new(Ok(tailnet)));
    // The first pass waits for the search, so none reads the list.
    let searching = around.searching.lock().unwrap();
    let settings = Root::new("settings");
    rdx_devices::device_groups::set(&settings.0, rdx_devices::rows::Group::Tailscale, true)
        .unwrap();
    let mut shell = Arc::into_inner(shell("").0).unwrap();
    shell.settings = Some(settings.0.to_str().unwrap().to_owned());
    let (directory, told) = started(Arc::new(shell), &around);
    wait_for("the shell to be told", || {
        told.rows.load(Ordering::Acquire) > 0
    });
    assert_eq!(directory.list_read(), ListRead::Waiting);
    let hidden: Vec<DeviceGroup> = directory
        .hidden_groups()
        .into_iter()
        .map(|hidden| hidden.group)
        .collect();
    assert_eq!(hidden, [DeviceGroup::Tailscale]);
    drop(searching);
    directory.close();
}

/// A pass that fails once a pass has read the list leaves the list read, with its rows, and
/// tells the shell nothing: only the pass that reads after it does.
#[test]
fn a_pass_that_fails_after_the_list_was_read_leaves_it_read_and_tells_nothing() {
    let studio = machine("n-studio", "studio-mac", 1, true);
    let (tailnet, _tick) = Tailnet::with(status(std::slice::from_ref(&studio)));
    let around = Arc::new(Around::new(Ok(tailnet.clone())));
    *around.says.lock().unwrap() = BTreeMap::from([("n-studio", Says::Available)]);
    let (directory, told) = started(shell("").0, &around);
    wait_for("the first pass to be told", || {
        told.rows.load(Ordering::Acquire) > 0
    });
    // Its lookup is not one the test fails.
    wait_for("the changes to be followed", || tailnet.is_followed());
    let told_before = told.rows.load(Ordering::Acquire);

    *tailnet.status.lock().unwrap() =
        status(&[studio, machine("n-garage", "garage-mini", 3, false)]);
    around.is_failing.store(true, Ordering::SeqCst);
    directory.refresh();
    wait_for("the pass to fail", || {
        around.failed.load(Ordering::SeqCst) > 0
    });
    around.is_failing.store(false, Ordering::SeqCst);
    // One read runs at a time: this pass runs once the failed one has ended.
    directory.refresh();
    wait_for("the pass after it", || {
        directory.rows("garage".to_owned()).len() == 1
    });
    closed(&directory, &told);
    assert_eq!(directory.list_read(), ListRead::Read);
    assert_eq!(told.rows.load(Ordering::Acquire), told_before + 1);
}

/// A status read is not a pass: after a first pass that failed, a change of the local
/// Tailscale that is read leaves the list failed.
#[test]
fn a_status_read_after_a_failed_first_pass_leaves_the_list_failed() {
    let (tailnet, tick) = Tailnet::with(status(&[machine("n-studio", "studio-mac", 1, true)]));
    let around = Arc::new(Around::new(Ok(tailnet.clone())));
    let (shell, lines) = shell("");
    let searching = around.searching.lock().unwrap();
    let (directory, told) = started(shell, &around);
    // Its lookup is not one the test fails.
    wait_for("the changes to be followed", || tailnet.is_followed());
    around.is_failing.store(true, Ordering::SeqCst);
    drop(searching);
    wait_for("the failure to be told", || {
        told.rows.load(Ordering::Acquire) > 0
    });
    around.is_failing.store(false, Ordering::SeqCst);

    tick.try_send(()).unwrap();
    let is_read = || {
        let written = lines.written.lock().unwrap();
        written.iter().any(|line| line.contains("directory rows"))
    };
    wait_for("the status read to give its rows", is_read);
    closed(&directory, &told);
    assert_eq!(directory.list_read(), ListRead::Failed);
}

/// A pass reads the local Tailscale's status once, for itself and for every check it makes.
#[test]
fn a_pass_reads_the_local_tailscales_status_once_for_itself_and_every_check() {
    let machines: Vec<_> = (1..=4)
        .map(|last| machine(&format!("n-{last}"), &format!("host-{last}"), last, true))
        .collect();
    let (tailnet, _tick) = Tailnet::with(status(&machines));
    let around = Arc::new(Around::new(Ok(tailnet.clone())));
    let (_turn, root) = (turn(), Root::new("viewer"));
    let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &around);
    wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);
    assert_eq!(around.asked.lock().unwrap().len(), 4);
    assert_eq!(tailnet.reads.load(Ordering::SeqCst), 1);
    directory.close();
}

/// Where RDX asks no Tailscale, the Tailscale group says why in the sentence every surface
/// says it in, and this network still lists: a host this computer has no pairing with has
/// a Pair button, nothing to join, the library's word for what joining takes, and its
/// address only for the row's detail. Where macOS denies looking at this network, the
/// Local group says how to allow it.
#[test]
fn without_a_tailscale_program_the_group_says_so_and_this_network_still_lists() {
    let route: SocketAddr = "192.0.2.7:47890".parse().unwrap();
    let mut around = Around::new(Err(NoProgram::NotFound));
    around.hosts = vec![announced("walnut-desk", route)];
    let (_turn, root) = (turn(), Root::new("viewer"));
    let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &Arc::new(around));
    wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);
    let rows = directory.rows(String::new());
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.name.as_str(), row.group),
        ("walnut-desk", DeviceGroup::Local)
    );
    assert!(row.can_pair);
    assert_eq!(row.target, None);
    assert_eq!(row.status_label, "needs code");
    assert_eq!(row.addresses, ["192.0.2.7"]);
    let no_program = GroupNotice {
        group: DeviceGroup::Tailscale,
        sentence: rdx_words::NO_PROGRAM.to_owned(),
    };
    assert_eq!(directory.notices(), std::slice::from_ref(&no_program));
    directory.close();

    let mut around = Around::new(Err(NoProgram::NotFound));
    around.search = Search::Denied;
    let (directory, told) = started(shell("").0, &Arc::new(around));
    wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);
    let denied = GroupNotice {
        group: DeviceGroup::Local,
        sentence: rdx_words::LOCAL_NETWORK_DENIED.to_owned(),
    };
    assert_eq!(directory.notices(), [denied, no_program]);
    directory.close();
}

/// Where macOS denies looking at this network or has not been answered, the Local group
/// says which, and the shell is given the alert for it with the one action that opens the
/// Local Network settings. A search that ran, or one that has not come to an end, has none.
#[test]
fn a_search_macos_does_not_let_through_says_why_and_comes_with_its_alert() {
    let alert = |access, message: &str| LocalNetworkAlert {
        access,
        title: rdx_words::LOCAL_NETWORK_ALERT_TITLE.to_owned(),
        message: message.to_owned(),
        action_title: rdx_words::OPEN_LOCAL_NETWORK_SETTINGS.to_owned(),
        settings_url: rdx_words::LOCAL_NETWORK_SETTINGS_URL.to_owned(),
    };
    let denied = rdx_words::LOCAL_NETWORK_DENIED;
    let unanswered = rdx_words::LOCAL_NETWORK_UNANSWERED;
    for (search, sentence, expected) in [
        (
            Search::Denied,
            Some(denied),
            Some(alert(LocalNetworkAccess::Denied, denied)),
        ),
        (
            Search::Unanswered,
            Some(unanswered),
            Some(alert(LocalNetworkAccess::Unanswered, unanswered)),
        ),
        (Search::Whole, Some(rdx_words::NONE_ON_THIS_NETWORK), None),
        (Search::Incomplete, None, None),
    ] {
        let mut around = Around::new(Err(NoProgram::NotFound));
        around.search = search;
        let (_turn, root) = (turn(), Root::new("viewer"));
        let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &Arc::new(around));
        wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);
        let notices = directory.notices();
        let local = notices
            .iter()
            .find(|notice| notice.group == DeviceGroup::Local);
        let said = local.map(|notice| notice.sentence.as_str());
        assert_eq!(said, sentence, "{search:?}");
        assert_eq!(directory.local_network_alert(), expected, "{search:?}");
        directory.close();
    }
}

/// A change of the local Tailscale is read at once, and that read asks only the machine
/// that came online: the machine that was online all along is not asked a second time,
/// which a pass would do. So the row turns from offline to what its host answers without
/// waiting for the timed pass.
#[test]
fn a_change_of_the_local_tailscale_is_read_at_once_and_asks_only_who_came_online() {
    let before = [
        machine("n-studio", "studio-mac", 1, true),
        machine("n-garage", "garage-mini", 3, false),
    ];
    let (tailnet, tick) = Tailnet::with(status(&before));
    let around = Arc::new(Around::new(Ok(tailnet.clone())));
    *around.says.lock().unwrap() =
        BTreeMap::from([("n-studio", Says::Available), ("n-garage", Says::Available)]);
    let (directory, _told) = started(shell("").0, &around);
    let status_of = |name: &str| {
        let rows = directory.rows(name.to_owned());
        rows.first().map(|row| (row.group, row.status))
    };
    let offline = Some((DeviceGroup::Offline, DeviceStatus::Offline));
    wait_for("the first pass", || status_of("garage") == offline);
    assert_eq!(*around.asked.lock().unwrap(), ["n-studio"]);

    let after = [
        machine("n-studio", "studio-mac", 1, true),
        machine("n-garage", "garage-mini", 3, true),
    ];
    *tailnet.status.lock().unwrap() = status(&after);
    tick.try_send(()).unwrap();
    let available = Some((DeviceGroup::Tailscale, DeviceStatus::Available));
    wait_for("the machine that came online", || {
        status_of("garage") == available
    });
    assert_eq!(*around.asked.lock().unwrap(), ["n-studio", "n-garage"]);
    directory.close();
}

/// The order of the store's rule, on a real store that holds a pairing: the role is held
/// through a use and for five seconds after the last use ended, a use that begins within
/// those seconds keeps it for five more after its own end, and only then is it let go of.
/// While it is held no other holder opens the store; once it is let go of, another holder
/// opens it and forgets the pairing, as `rdx tui` does beside an open home window. The
/// rule's time is an argument: nothing here waits for five seconds.
#[test]
fn the_store_is_let_go_five_seconds_after_its_last_use_and_another_holder_can_then_forget() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let at = |millis: u64| Duration::from_secs(1000) + Duration::from_millis(millis);
        let is_held_from_others = || async {
            let channel = ExperimentalStoreChannel::Development;
            let until = tokio::time::Instant::now() + Duration::from_millis(300);
            let other = ExperimentalLanHelper::open(root.0.clone(), channel, until).await;
            matches!(other, Err(StoreError::Timeout | StoreError::Busy))
        };
        let mut role = StoreRole::default();
        assert!(
            role.begin().is_none(),
            "a role that is not held gives no use"
        );
        let within = Duration::from_secs(20);
        let opened = pairing::open(root.0.clone(), within, pairing::Opening::Waits).await;
        role.opened(opened.expect("the viewer's store"), at(0));
        drop(role.begin().expect("a use of a role that is held"));
        assert!(role.settle(at(600_000)).is_none(), "let go under a use");
        role.end(at(1_000));

        assert_eq!(role.lets_go_at(), Some(at(6_000)));
        assert!(
            role.settle(at(5_999)).is_none(),
            "let go before five seconds"
        );
        assert!(is_held_from_others().await);

        // A use within the five seconds, which ends two seconds later.
        drop(role.begin().expect("the role is still held"));
        assert_eq!(role.lets_go_at(), None);
        role.end(at(7_000));
        assert!(
            role.settle(at(11_999)).is_none(),
            "five seconds from the first use only"
        );
        assert!(is_held_from_others().await);

        assert!(role.settle(at(12_000)).is_some());
        assert!(role.begin().is_none());
        let other = other_holder(&root.0).await;
        let until = || tokio::time::Instant::now() + Duration::from_secs(10);
        let saved = other.saved_pairings(until()).await.unwrap();
        assert_eq!(saved.len(), 1);
        let host_key: [u8; 44] = saved[0].peer_key().try_into().unwrap();
        let forgotten = other
            .revoke(&host_key, saved[0].generation(), until())
            .await;
        assert!(
            forgotten.is_ok(),
            "another holder could not forget the pairing"
        );
    });
}

/// A directory over a store of its own at `root` that sees `host` announce itself, and
/// asks no Tailscale.
fn beside(host: &Host, root: &Root) -> (Arc<DeviceDirectory>, Arc<Told>, Arc<Lines>) {
    let mut around = Around::new(Err(NoProgram::NotFound));
    around.hosts = vec![announced("walnut-desk", host.route)];
    let (shell, lines) = shell(root.0.to_str().unwrap());
    let (directory, told) = started(shell, &Arc::new(around));
    (directory, told, lines)
}

/// Pairing from the list with the code the host shows: the field shows the code in the
/// host's form whatever case it was pasted in, the code is sent, and the host's approval is
/// told. Afterwards the host has no Pair button any more, and the store holds one approved
/// pairing with that host, which another holder reads once the directory closed: closing
/// lets go of the store.
#[test]
fn the_hosts_code_pairs_and_leaves_one_approved_pairing_and_no_pair_button() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let (directory, told, _lines) = beside(&host, &root);
    let row = pairable(&directory);
    let entry = PairingEntry::begin(directory.clone(), row.id).unwrap();
    told.wait_for_pairing(&entering("", false));
    entry.paste(code().to_lowercase());
    told.wait_for_pairing(&entering("ABCD-2345", true));
    entry.submit();
    told.wait_for_pairing(&PairingState::Paired);
    assert_eq!(
        told.pairing(),
        [
            entering("", false),
            entering("ABCD-2345", true),
            PairingState::Pairing,
            PairingState::Paired,
        ]
    );
    wait_for("the Pair button to go", || {
        directory
            .rows(String::new())
            .iter()
            .all(|row| !row.can_pair)
    });
    directory.close();
    let saved = saved_in(&root.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].state(), SavedPairingState::Approved);
    assert_eq!(saved[0].route_hint(), host.route);
}

/// A code the host does not take fails in `rdx join`'s words. The field is empty again and
/// takes another code, the host keeps its Pair button, and the store holds no pairing.
#[test]
fn a_wrong_code_fails_in_the_joins_words_and_leaves_no_pairing() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let (directory, told, _lines) = beside(&host, &root);
    let row = pairable(&directory);
    let entry = PairingEntry::begin(directory.clone(), row.id).unwrap();
    told.wait_for_pairing(&entering("", false));
    entry.key("zzzz9999".to_owned());
    told.wait_for_pairing(&entering("ZZZZ-9999", true));
    entry.submit();
    let failed = PairingState::Failed {
        sentence: PAIRING_FAILED.to_owned(),
    };
    told.wait_for_pairing(&failed);
    entry.key("a".to_owned());
    told.wait_for_pairing(&entering("A", false));
    assert_eq!(
        told.pairing(),
        [
            entering("", false),
            entering("ZZZZ-9999", true),
            PairingState::Pairing,
            failed,
            entering("A", false),
        ]
    );
    assert!(directory.rows(String::new()).iter().any(|row| row.can_pair));
    directory.close();
    assert!(saved_in(&root.0).is_empty());
}

/// A sheet that is cancelled sends nothing: the host sees no connection, the store holds
/// no pairing, what is typed afterwards is not taken, and an incomplete code is not sent
/// by submitting it. The next sheet starts empty.
#[test]
fn a_cancelled_sheet_sends_nothing_and_takes_no_more_keys() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let (directory, told, _lines) = beside(&host, &root);
    let row = pairable(&directory);
    let entry = PairingEntry::begin(directory.clone(), row.id.clone()).unwrap();
    told.wait_for_pairing(&entering("", false));
    entry.key("abcd2".to_owned());
    told.wait_for_pairing(&entering("ABCD-2", false));
    entry.backspace();
    told.wait_for_pairing(&entering("ABCD-", false));
    entry.submit();
    entry.cancel();
    told.wait_for_pairing(&PairingState::Cancelled);
    entry.key("2345".to_owned());
    entry.submit();
    let next = PairingEntry::begin(directory.clone(), row.id).unwrap();
    told.wait_for_pairing(&entering("", false));
    next.key("b".to_owned());
    told.wait_for_pairing(&entering("B", false));
    assert_eq!(
        told.pairing(),
        [
            entering("", false),
            entering("ABCD-2", false),
            entering("ABCD-", false),
            PairingState::Cancelled,
            entering("", false),
            entering("B", false),
        ]
    );
    assert!(host.seen.connections().is_empty(), "something was sent");
    directory.close();
    assert!(saved_in(&root.0).is_empty());
    assert_eq!(
        PairingEntry::begin(directory, "nearby:none".to_owned()).err(),
        Some(DirectoryError::UnknownRow)
    );
}

/// Nothing of a row, of the filter or of a code reaches the log, and nothing of them is in
/// what the facade's types print: the lines name counts and kinds. The list here holds a
/// Tailscale machine and a host on this network, the name is searched for, and a pairing
/// fails on a wrong code, so every line the directory writes is written.
#[test]
fn nothing_of_a_row_the_filter_or_a_code_reaches_the_log() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let (tailnet, _tick) = Tailnet::with(status(&[machine("n-studio", "studio-mac", 1, true)]));
    let mut around = Around::new(Ok(tailnet));
    around.hosts = vec![announced("walnut-desk", host.route)];
    *around.says.lock().unwrap() = BTreeMap::from([("n-studio", Says::Available)]);
    let (shell, lines) = shell(root.0.to_str().unwrap());
    let (directory, told) = started(shell, &Arc::new(around));
    let row = pairable(&directory);
    wait_for("the machine's row", || {
        directory.rows("STUDIO-MAC".to_owned()).len() == 1
    });
    let entry = PairingEntry::begin(directory.clone(), row.id).unwrap();
    entry.key("zzzz9999".to_owned());
    told.wait_for_pairing(&entering("ZZZZ-9999", true));
    entry.submit();
    let failed = PairingState::Failed {
        sentence: PAIRING_FAILED.to_owned(),
    };
    told.wait_for_pairing(&failed);
    let rows = directory.rows(String::new());
    directory.close();

    let written = lines.written.lock().unwrap().clone();
    let printed = format!("{rows:?} {:?} {:?}", told.pairing(), directory.notices());
    let (machine_address, host_address) = (tailnet_address(1), host.route.ip().to_string());
    let secrets = [
        "studio",
        "walnut",
        "STUDIO",
        machine_address.as_str(),
        host_address.as_str(),
        "zzzz",
        "ZZZZ",
        "9999",
    ];
    for secret in secrets {
        let logged = written.iter().find(|line| line.contains(secret));
        assert_eq!(logged, None, "a line holds {secret:?}");
        assert!(!printed.contains(secret), "{printed} holds {secret:?}");
    }
    // The lines were written: a log that says nothing would pass the above.
    let has = |line: &str| written.iter().any(|written| written == line);
    let rows_line = "session: directory rows local=1 tailscale=1 not_responding=0 offline=0";
    let pairing_line = "session: directory pairing failed kind=authentication";
    assert!(has(rows_line) && has(pairing_line), "{written:?}");
}

/// While the pairings cannot be read, here because another holder has the store, nothing
/// says which of the hosts on this network is a paired one. So no host gets a row with a
/// Pair button from such a pass, and the list does not say that this network has none.
/// Once the store can be read again, the host that has no pairing is offered one.
#[test]
fn a_pass_that_could_not_read_the_pairings_offers_no_host_a_pairing() {
    let (_turn, root) = (turn(), Root::new("viewer"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let holder = runtime.block_on(other_holder(&root.0));
    let mut around = Around::new(Err(NoProgram::NotFound));
    around.hosts = vec![announced("walnut-desk", "192.0.2.7:47890".parse().unwrap())];
    let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &Arc::new(around));
    wait_for("the list", || told.rows.load(Ordering::Acquire) > 0);
    let rows = directory.rows(String::new());
    assert!(rows.is_empty(), "a host that may be a paired one got a row");
    let no_program = GroupNotice {
        group: DeviceGroup::Tailscale,
        sentence: rdx_words::NO_PROGRAM.to_owned(),
    };
    assert_eq!(directory.notices(), [no_program]);

    runtime.block_on(async move { drop(holder) });
    // The holder lets go on a thread of its own, a moment after it said so.
    wait_for("the host to be offered a pairing", || {
        directory.refresh();
        std::thread::sleep(Duration::from_millis(200));
        directory.rows(String::new()).iter().any(|row| row.can_pair)
    });
    directory.close();
}

/// A directory that closed begins no pairing, and says so: the call answers that there is
/// no list, or, where the directory is closing just then, the sheet is told as cancelled.
/// Either way a sheet that was begun is never left without a word.
#[test]
fn a_directory_that_closed_begins_no_pairing_and_says_so() {
    let (_turn, root) = (turn(), Root::new("viewer"));
    let mut around = Around::new(Err(NoProgram::NotFound));
    around.hosts = vec![announced("walnut-desk", "192.0.2.7:47890".parse().unwrap())];
    let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &Arc::new(around));
    let row = pairable(&directory);
    directory.close();
    match PairingEntry::begin(directory.clone(), row.id.clone()) {
        Err(error) => assert_eq!(error, DirectoryError::Unavailable),
        Ok(_sheet) => told.wait_for_pairing(&PairingState::Cancelled),
    }
    wait_for(
        "the closed directory to answer that there is no list",
        || {
            let begun = PairingEntry::begin(directory.clone(), row.id.clone());
            begun.err() == Some(DirectoryError::Unavailable)
        },
    );
}

/// An address on this computer that nothing listens at: a connection to it is refused.
fn refusing_address() -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.local_addr().unwrap()
}

/// A code is sent to the host once. A host that announces two addresses, the first of
/// which cannot be connected to, is not sent the same code at its second: the exchange
/// fails as a connection, in `rdx join`'s words, and the host has seen nothing. The next
/// code a person sends goes to the host's next address, and pairs.
#[test]
fn a_code_is_sent_once_and_the_next_code_goes_to_the_next_address_of_the_host() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let mut around = Around::new(Err(NoProgram::NotFound));
    let mut announcement = announced("walnut-desk", refusing_address());
    announcement.routes.push(host.route);
    around.hosts = vec![announcement];
    let (directory, told) = started(shell(root.0.to_str().unwrap()).0, &Arc::new(around));
    let row = pairable(&directory);
    let entry = PairingEntry::begin(directory.clone(), row.id).unwrap();
    told.wait_for_pairing(&entering("", false));
    entry.paste(code());
    told.wait_for_pairing(&entering("ABCD-2345", true));
    entry.submit();
    let failed = PairingState::Failed {
        sentence: CONNECTION_FAILED.to_owned(),
    };
    assert_eq!(told.answer(), failed);
    assert!(
        host.seen.connections().is_empty(),
        "the code went on to another address"
    );

    entry.paste(code());
    told.wait_for_pairing(&entering("ABCD-2345", true));
    entry.submit();
    assert_eq!(told.answer(), PairingState::Paired);
    directory.close();
    let saved = saved_in(&root.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].route_hint(), host.route);
}

/// A sheet that is cancelled while its code is with a host that does not answer ends at
/// once: it is told as cancelled and as nothing after that, the exchange is given up, so
/// that the store is let go of as the directory closes, and no pairing is saved.
#[test]
fn a_sheet_cancelled_while_its_code_is_with_the_host_ends_at_once_and_saves_nothing() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let (directory, told, _lines) = beside(&host, &root);
    let row = pairable(&directory);
    host.hold_every_connection();
    let entry = PairingEntry::begin(directory.clone(), row.id).unwrap();
    told.wait_for_pairing(&entering("", false));
    entry.paste(code());
    told.wait_for_pairing(&entering("ABCD-2345", true));
    entry.submit();
    wait_for("the code exchange to reach the host", || {
        !host.seen.connections().is_empty()
    });
    entry.cancel();
    told.wait_for_pairing(&PairingState::Cancelled);
    directory.close();
    assert!(saved_in(&root.0).is_empty());
    assert_eq!(
        told.pairing(),
        [
            entering("", false),
            entering("ABCD-2345", true),
            PairingState::Pairing,
            PairingState::Cancelled,
        ]
    );
}

/// A host that refused this device is asked again when a person refreshes. While that
/// check is under way, a join the host lets in is reported: the refusal the check then
/// brings is older than that join, so it is not held against the host. Its row says that
/// nothing is known, and can be joined, where it would otherwise say "not allowed" and
/// leave the host unasked for five more minutes.
#[test]
fn a_refusal_older_than_a_join_the_host_let_in_is_not_held_against_the_host() {
    let (tailnet, _tick) = Tailnet::with(status(&[machine("n-attic", "attic-pc", 2, true)]));
    let around = Arc::new(Around::new(Ok(tailnet)));
    *around.says.lock().unwrap() = BTreeMap::from([("n-attic", Says::Refuses)]);
    let (directory, _told) = started(shell("").0, &around);
    let row = || directory.rows(String::new()).into_iter().next();
    let status = || row().map(|row| row.status);
    wait_for("the refusal", || {
        status() == Some(DeviceStatus::NotAuthorized)
    });

    around.answering.send_replace(false);
    directory.refresh();
    wait_for("the host to be asked again", || {
        around.asked("n-attic") == 2
    });
    directory.let_in(row().unwrap().id);
    around.answering.send_replace(true);
    wait_for("the row to say that nothing is known", || {
        status() == Some(DeviceStatus::Unknown)
    });
    let row = row().unwrap();
    assert_eq!(row.refusal, None);
    let joins = Target::Tailscale {
        device: tailnet_address(2),
    };
    assert_eq!(row.target, Some(joins));
    directory.close();
}

/// Connections to its address reach another address, until it is dropped: a host as it is
/// reached at an address it later leaves.
struct Relay {
    at: SocketAddr,
    is_over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Relay {
    fn to(host: SocketAddr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let at = listener.local_addr().unwrap();
        let is_over = Arc::new(AtomicBool::new(false));
        let over = is_over.clone();
        let thread = std::thread::spawn(move || {
            while !over.load(Ordering::Acquire) {
                let Ok((near, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                near.set_nonblocking(false).unwrap();
                let far = TcpStream::connect(host).unwrap();
                carry(near.try_clone().unwrap(), far.try_clone().unwrap());
                carry(far, near);
            }
        });
        Self {
            at,
            is_over,
            thread: Some(thread),
        }
    }
}

/// Carries what `from` sends to `to`, and its end.
fn carry(mut from: TcpStream, mut to: TcpStream) {
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One check of the pairings saved under `root`, by a holder of the store that lets go
/// again: `own` are this computer's addresses, `announced` what is announced by key digest.
fn check(root: &Root, own: &[IpAddr], announced: &[(String, Vec<SocketAddr>)]) -> pairing::Checked {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let helper = Arc::new(other_holder(&root.0).await);
        let before = pairing::Remembered::new();
        let checked = pairing::check(&helper, own, announced, &before).await;
        checked.unwrap()
    })
}

/// A check whose question the store on this computer refuses, here because sixteen other
/// questions hold every lease the store grants, says nothing of the host. The pairing is
/// counted as not asked and its row is what the last check that asked found: a host that
/// answered then is still listed where it answered, and one that no check has asked yet
/// is listed as not checked, never as unreachable.
#[test]
fn a_check_the_store_refused_leaves_the_pairing_as_it_was_last_known() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let connected = host.seen.connections().len();
    host.hold_every_connection();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let state_of = |device: &SavedLanDevice| match device.state {
        SavedDeviceState::Authenticated { .. } => "answered",
        SavedDeviceState::Unreachable {} => "unreachable",
        SavedDeviceState::Pending {} => "pending",
        SavedDeviceState::Unavailable {} => "not checked",
    };
    runtime.block_on(async {
        let helper = Arc::new(other_holder(&root.0).await);
        let until = tokio::time::Instant::now() + Duration::from_secs(60);
        let saved = helper.saved_pairings(until).await.unwrap();
        let handle = saved[0].handle();
        // Sixteen questions that the host takes and never answers: each holds a lease.
        let (mut holding, route) = (tokio::task::JoinSet::new(), host.route);
        for _ in 0..16 {
            let helper = helper.clone();
            holding.spawn(async move { helper.query_status(handle, route, until).await });
        }
        while host.seen.connections().len() < connected + 16 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let never = pairing::Remembered::new();
        let checked = pairing::check(&helper, &[], &[], &never).await.unwrap();
        assert_eq!(checked.unasked, 1);
        assert_eq!(state_of(&checked.saved.devices[0]), "not checked");

        let was_at: SocketAddr = "192.0.2.9:47890".parse().unwrap();
        let observed = pairing::Observed {
            instance: "a".repeat(64).parse().unwrap(),
            snapshot: HostStatus {
                availability: Default::default(),
                listener: "listening".into(),
                screen_capture: "verified".into(),
                accessibility: "verified".into(),
                desktop: "preflight_verified".into(),
                occupancy: "vacant".into(),
            },
        };
        let answered = pairing::Found::Answered(was_at, Box::new(observed));
        let before = pairing::Remembered::from([(*handle.bytes(), answered)]);
        let checked = pairing::check(&helper, &[], &[], &before).await.unwrap();
        let device = &checked.saved.devices[0];
        assert_eq!((state_of(device), device.route), ("answered", Ok(was_at)));
        assert_eq!((checked.unasked, checked.found.len()), (1, 1));
        holding.shutdown().await;
    });
}

/// A saved pairing whose host left the address it was joined at is found where a host
/// announces the pairing's key: the host there answers as the pairing, its check says so
/// with that address, and the store keeps the address, so the next join goes there.
#[test]
fn a_saved_pairing_is_found_where_its_host_announces_its_key_and_is_joined_there_after() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let was_at = {
        let relay = Relay::to(host.route);
        pair(&root, relay.at);
        relay.at
    };
    let saved = saved_in(&root.0);
    assert_eq!(saved[0].route_hint(), was_at);
    let digest = key_digest(saved[0].peer_key());

    let checked = check(&root, &[], &[(digest, vec![host.route])]);
    let device = &checked.saved.devices[0];
    let has_answered = matches!(device.state, SavedDeviceState::Authenticated { .. });
    assert!(has_answered, "the host was not found where it is announced");
    assert_eq!(device.route, Ok(host.route));
    assert_eq!(saved_in(&root.0)[0].route_hint(), host.route);
}

/// Anybody can announce the digest of a pairing's key. A host with another key that
/// stands where the pairing is announced is asked as the pairing and does not answer as
/// it: the pairing is unreachable, it keeps the address it was joined at, in the check and
/// in the store, and nothing of that host is taken.
#[test]
fn a_host_with_another_key_where_a_pairing_is_announced_is_not_taken_for_its_host() {
    let root = Root::new("viewer");
    let (was_at, digest) = {
        let host = Host::start(HostOptions::default());
        pair(&root, host.route);
        let saved = saved_in(&root.0);
        (host.route, key_digest(saved[0].peer_key()))
    };
    let other = Host::start(HostOptions::default());
    let checked = check(&root, &[], &[(digest, vec![other.route])]);
    assert!(
        !other.seen.connections().is_empty(),
        "the announced address was not asked"
    );
    let device = &checked.saved.devices[0];
    let is_unreachable = matches!(device.state, SavedDeviceState::Unreachable {});
    assert!(is_unreachable, "another host answered as the pairing");
    assert_eq!(device.route, Ok(was_at));
    assert_eq!(saved_in(&root.0)[0].route_hint(), was_at);
}

/// A saved pairing whose host answers at one of this computer's own addresses is this
/// computer's own host, and is not listed as another computer, though its announcement
/// still counts as a paired host's. The same host is listed where this computer's
/// addresses are others.
#[test]
fn a_pairing_whose_host_answers_at_this_computers_own_address_is_not_listed() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let here = check(&root, &[host.route.ip()], &[]);
    assert!(here.saved.devices.is_empty());
    assert!(here.known[0].is_host_at(&[host.route], None));
    let elsewhere = IpAddr::from(Ipv4Addr::new(192, 0, 2, 1));
    assert_eq!(check(&root, &[elsewhere], &[]).saved.devices.len(), 1);
}

/// A session joined by a pairing rests on the store's outbound role for as long as it is
/// open, and the home window reads the pairings through that same role. So a list read
/// beside an open LAN session can tell a paired host from an unpaired one: the host this
/// network announces that matches no pairing is offered a pairing, and the session's own
/// host is not. A directory that opened the store by itself would wait for the session's
/// hold, read no pairing and list no host of this network at all.
#[test]
fn the_list_reads_the_pairings_beside_an_open_session_joined_by_one() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut around = Around::new(Err(NoProgram::NotFound));
    let unpaired = NearbyHost {
        id: 8,
        ..announced("cedar-desk", "192.0.2.7:47890".parse().unwrap())
    };
    around.hosts = vec![announced("walnut-desk", host.route), unpaired];
    let (shell, _lines) = shell(viewer._root.0.to_str().unwrap());
    let (directory, _told) = started(shell, &Arc::new(around));
    let row = pairable(&directory);
    assert_eq!(row.name, "cedar-desk");
    let pairable_rows = directory.rows(String::new());
    let pairable_rows = pairable_rows.iter().filter(|row| row.can_pair).count();
    assert_eq!(pairable_rows, 1, "the session's host was offered a pairing");
    assert_eq!(viewer.seen.states().last(), Some(&SessionState::Presenting));
    directory.close();
}

/// The surroundings of a borrowing directory's tests: no Tailscale, and `host` announcing
/// itself on this network beside a stranger this computer has no pairing with.
fn around_paired(host: &Host) -> Arc<Around> {
    let mut around = Around::new(Err(NoProgram::NotFound));
    let stranger = NearbyHost {
        id: 8,
        ..announced("cedar-desk", "192.0.2.7:47890".parse().unwrap())
    };
    around.hosts = vec![announced("walnut-desk", host.route), stranger];
    Arc::new(around)
}

/// The one row with a Pair button, once the list was read: the stranger's, and not the
/// paired host's. So the pass read the pairings. (A pairing made over loopback gets no row of
/// its own: the library lists a saved computer only at a private address.)
fn only_the_stranger_is_pairable(directory: &DeviceDirectory) {
    wait_for("the list", || directory.list_read() == ListRead::Read);
    let rows = directory.rows(String::new());
    let pairable: Vec<&str> = rows
        .iter()
        .filter(|row| row.can_pair)
        .map(|row| row.name.as_str())
        .collect();
    assert_eq!(pairable, ["cedar-desk"]);
}

/// A directory that borrows the store takes the outbound role for its pass's check of the
/// saved pairings, as any directory does, and gives it back as that check ends: the role is
/// not held once the list is read, where a directory that shares it holds it five seconds
/// more. Another holder then opens the store.
#[test]
fn a_borrowing_pass_checks_the_pairings_and_gives_the_role_back_as_it_ends() {
    let host = Host::start(HostOptions::default());
    let (root, connected) = paired(&host);
    let (shell, _lines) = shell(root.0.to_str().unwrap());
    let (directory, told) = borrowing(shell, &around_paired(&host));
    only_the_stranger_is_pairable(&directory);
    let asked = host.seen.connections().len();
    assert!(asked > connected, "the pairing's host was not asked");
    assert!(
        !pairing_store(root.0.clone()).is_held(),
        "the role was kept"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    drop(runtime.block_on(other_holder(&root.0)));
    closed(&directory, &told);
}

/// Beside a viewer of another process that holds the outbound role, a borrowing directory
/// neither waits for the role nor takes it: its pass asks no saved pairing's host and reads
/// the pairings without the role, so it still tells the paired host from a stranger. A
/// directory that shares the role reads no pairing then and lists neither host
/// (`a_pass_that_could_not_read_the_pairings_offers_no_host_a_pairing`).
#[test]
fn beside_another_holder_a_borrowing_pass_reads_the_pairings_without_the_role_and_asks_no_host() {
    let host = Host::start(HostOptions::default());
    let (root, connected) = paired(&host);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let viewer = runtime.block_on(other_holder(&root.0));
    let (shell, _lines) = shell(root.0.to_str().unwrap());
    let (directory, told) = borrowing(shell, &around_paired(&host));
    only_the_stranger_is_pairable(&directory);
    assert_eq!(host.seen.connections().len(), connected, "a host was asked");
    assert!(
        !pairing_store(root.0.clone()).is_held(),
        "the role was taken"
    );
    closed(&directory, &told);
    runtime.block_on(async move { drop(viewer) });
}

/// A join the shell started holds a borrowing directory off the store until it ends. A pass
/// that has the role gives it back before it asks any host, here while it still searches
/// this network; no pass takes the role while the join is pending, also one a person asked
/// for, so the viewer the join started opens the store; and a pass held off is no failure:
/// the list still waits. Once the join ended the pass is read, beside that viewer's hold,
/// without asking any host.
#[test]
fn a_join_holds_a_borrowing_directory_off_the_store_until_it_ends() {
    let host = Host::start(HostOptions::default());
    let (root, connected) = paired(&host);
    let around = around_paired(&host);
    let store = pairing_store(root.0.clone());
    let searching = around.searching.lock().unwrap();
    let (shell, _lines) = shell(root.0.to_str().unwrap());
    let (directory, told) = borrowing(shell, &around);
    // The pass took the role before it began to search.
    wait_for("the pass's search", || {
        around.searches.load(Ordering::SeqCst) == 1
    });
    assert!(store.is_held(), "the pass searches without the role");
    let join = directory.hold_for_join();
    wait_for("the role to be given back", || !store.is_held());
    drop(searching);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let viewer = runtime.block_on(other_holder(&root.0));
    directory.refresh();
    // A shell's asks are handled in order: once the group is hidden, the refresh was too.
    let rows_told = told.rows.load(Ordering::Acquire);
    directory.set_group_hidden(DeviceGroup::Offline, true);
    wait_for("the hidden group", || {
        told.rows.load(Ordering::Acquire) > rows_told
    });
    assert_eq!(around.searches.load(Ordering::SeqCst), 1, "a pass began");
    assert_eq!(directory.list_read(), ListRead::Waiting);

    drop(join);
    only_the_stranger_is_pairable(&directory);
    assert_eq!(host.seen.connections().len(), connected, "a host was asked");
    assert!(!store.is_held(), "the role was taken");
    closed(&directory, &told);
    runtime.block_on(async move { drop(viewer) });
}

/// A join the shell started takes the role back from a pass that already has its questions
/// out. The paired host takes the pass's question and says nothing, which would keep the role
/// for the question's whole time ([`CHECK_WITHIN`]); the pass gives it back without waiting
/// for that answer, so another process (the viewer the join started) opens the store well
/// within that time.
#[test]
fn a_join_takes_the_role_back_from_a_pass_whose_questions_are_out() {
    let host = Host::start(HostOptions::default());
    let (root, connected) = paired(&host);
    host.hold_every_connection();
    // Nothing is announced: the pairing is asked only where it was saved, for the whole time.
    let around = Arc::new(Around::new(Err(NoProgram::NotFound)));
    let (shell, _lines) = shell(root.0.to_str().unwrap());
    let (directory, told) = borrowing(shell, &around);
    wait_for("the pass's question at the host", || {
        host.seen.connections().len() > connected
    });
    let join = directory.hold_for_join();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut viewer = None;
    wait_for_within(CHECK_WITHIN / 2, "the store, given back", || {
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        let channel = ExperimentalStoreChannel::Development;
        let opening = ExperimentalLanHelper::open_unless_held(root.0.clone(), channel, until);
        match runtime.block_on(opening) {
            Err(StoreError::Busy) => false,
            opened => {
                viewer = Some(opened.expect("the store"));
                true
            }
        }
    });
    drop(join);
    closed(&directory, &told);
    runtime.block_on(async move { drop(viewer) });
}

#[test]
fn tracked_devices_filtering_and_toggle_limits_probes_and_updates_rows() {
    let (_turn, root) = (turn(), Root::new("viewer-tracked"));
    let settings = Root::new("settings-tracked");
    rdx_devices::tracked_devices::add(&settings.0, "node-a", "Studio").unwrap();
    let machines = [
        machine("node-a", "Studio", 10, true),
        machine("node-b", "Printer", 11, true),
    ];
    let (tailnet, _tick) = Tailnet::with(status(&machines));
    let around = Arc::new(Around::new(Ok(tailnet)));
    around
        .says
        .lock()
        .unwrap()
        .insert("node-a", Says::Available);
    let (shell_arc, _lines) = shell(root.0.to_str().unwrap());
    let mut shell_inner = Arc::into_inner(shell_arc).unwrap();
    shell_inner.settings = Some(settings.0.to_str().unwrap().to_owned());
    let (directory, told) = started(Arc::new(shell_inner), &around);
    wait_for("initial tracked pass", || {
        directory.list_read() == ListRead::Read
    });
    assert_eq!(directory.filter_mode(), TailscaleFilterMode::Tracked);
    assert_eq!(directory.tracked_count(), 1);
    assert!(directory.is_tracked("tailscale:node-a".to_owned()));
    assert!(!directory.is_tracked("tailscale:node-b".to_owned()));
    let rows = directory.rows(String::new());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "tailscale:node-a");
    assert_eq!(around.asked("node-a"), 1);
    assert_eq!(around.asked("node-b"), 0);

    directory.set_filter_mode(TailscaleFilterMode::All);
    wait_for("all peers loaded", || {
        directory.rows(String::new()).len() == 2
    });
    assert_eq!(directory.filter_mode(), TailscaleFilterMode::All);

    directory.set_filter_mode(TailscaleFilterMode::RdxHosts);
    wait_for("rdx hosts filter applied", || {
        let rows = directory.rows(String::new());
        rows.len() == 1 && rows[0].id == "tailscale:node-a"
    });

    directory.set_filter_mode(TailscaleFilterMode::All);
    wait_for("all peers again", || {
        directory.rows(String::new()).len() == 2
    });
    directory.toggle_tracked("tailscale:node-b".to_owned(), "Printer".to_owned());
    wait_for("node-b tracked", || {
        directory.is_tracked("tailscale:node-b".to_owned()) && directory.tracked_count() == 2
    });
    assert!(rdx_devices::tracked_devices::read(&settings.0)
        .unwrap()
        .contains("node-b"));

    directory.toggle_tracked("tailscale:node-b".to_owned(), "Printer".to_owned());
    wait_for("node-b untracked", || {
        !directory.is_tracked("tailscale:node-b".to_owned()) && directory.tracked_count() == 1
    });
    closed(&directory, &told);
}
