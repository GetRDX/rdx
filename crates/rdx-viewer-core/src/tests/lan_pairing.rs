//! Pairing by a host's LAN address and its code ([`LanPairing`]), against the session
//! crate's own LAN host in process, and the join by what the pairing gives.
//!
//! The host listens on loopback, which is no address a host prints for a pairing: the
//! pairings here begin at the route the facade's own `begin` reads an address into, and the
//! reading is tested by itself, on addresses that reach nobody.

use super::host::{Host, HostOptions};
use super::{shell, wait_for, Root, Shell, Viewer, CODE, TURN};
use crate::facade::{
    forget_saved_lan_host, saved_lan_hosts, saved_lan_hosts_keyed, saved_lan_hosts_unlocked,
    FailReason, KeyedLanHost, LanPairing, LanPairingError, LanPairingEvents, LanPairingState,
    LocalInterface, LogCategory, LogLevel, LogSink, NetworkPath, PlatformClipboard,
    PlatformServices, SavedLanHost, SavedLanHostsError, SessionState, Target,
};
use crate::lan_pairing::{approved_hosts, Expected};
use rdx_protocol::qr_invitation::QrInvitation;
use rdx_session::lan::discovery::key_digest;
use rdx_session::lan::pairings::{pairings_under, PairingRole};
use rdx_session::lan::{
    ExperimentalLanHelper, ExperimentalStoreChannel, PairingCode, SavedHostEntry, StoreError,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a shell was told of its pairing, in order.
#[derive(Default)]
struct Told(Mutex<Vec<LanPairingState>>);

impl LanPairingEvents for Told {
    fn on_lan_pairing(&self, state: LanPairingState) {
        self.0.lock().unwrap().push(state);
    }
}

impl Told {
    fn states(&self) -> Vec<LanPairingState> {
        self.0.lock().unwrap().clone()
    }

    /// The one state the pairing ended with, once it was told.
    fn ended(&self) -> LanPairingState {
        wait_for("the pairing's end", || !self.states().is_empty());
        // Nothing is told after it.
        std::thread::sleep(Duration::from_millis(100));
        let states = self.states();
        assert_eq!(states.len(), 1, "{states:?}");
        states[0].clone()
    }
}

/// What joins `host` by the one pairing the store at `root` holds with it: the address it was
/// paired at, and that pairing's handle in hexadecimal, as `rdx` lists its row.
fn by_its_pairing(root: &Root, host: &Host) -> Target {
    let paired = pairings_under(&root.0).unwrap();
    let mut viewers = paired
        .iter()
        .filter(|pairing| pairing.role() == PairingRole::Viewer);
    let handle = viewers.next().unwrap().handle().unwrap();
    assert!(viewers.next().is_none(), "one pairing with the host");
    Target::Lan {
        address: host.route.to_string(),
        pairing: Some(handle.iter().map(|byte| format!("{byte:02x}")).collect()),
    }
}

fn code(text: &[u8]) -> PairingCode {
    PairingCode::parse(text).unwrap()
}

/// Where a shell's services panic when the pairing asks them.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Panic {
    /// Over the pairing store's root.
    Root,
    /// Over the log sink, when it is asked for.
    Sink,
    /// Over every line the log sink is given.
    Line,
}

/// A shell whose services panic where `at` says. The other calls are the shell's own.
struct Panicking {
    shell: Arc<Shell>,
    at: Panic,
}

/// A log sink that panics over every line.
struct PanickingSink;

impl LogSink for PanickingSink {
    fn log(&self, _level: LogLevel, _category: LogCategory, _message: String) {
        panic!("a shell that panics over a log line");
    }
}

impl PlatformServices for Panicking {
    fn pairing_store_root(&self) -> String {
        assert_ne!(
            self.at,
            Panic::Root,
            "a shell that panics over the store's root"
        );
        self.shell.pairing_store_root()
    }
    fn device_name(&self) -> String {
        self.shell.device_name()
    }
    fn network_path(&self) -> NetworkPath {
        self.shell.network_path()
    }
    fn local_interfaces(&self) -> Vec<LocalInterface> {
        self.shell.local_interfaces()
    }
    fn route_interface(&self, destination: IpAddr) -> Option<u32> {
        self.shell.route_interface(destination)
    }
    fn log_sink(&self) -> Arc<dyn LogSink> {
        match self.at {
            Panic::Sink => panic!("a shell that panics over its log sink"),
            Panic::Line => Arc::new(PanickingSink),
            Panic::Root => self.shell.log_sink(),
        }
    }
    fn observation_directory(&self) -> Option<String> {
        self.shell.observation_directory()
    }
    fn clipboard(&self) -> Option<Arc<dyn PlatformClipboard>> {
        self.shell.clipboard()
    }
    fn settings_root(&self) -> Option<String> {
        self.shell.settings_root()
    }
}

/// A host is paired by its address and the code it shows, and what the pairing gives joins
/// it: the pairing is the store's, as one `rdx join` made would be, and a session started
/// at the target presents. Before there was a call for it, a viewer with no list of nearby
/// hosts could pair with none.
#[test]
fn a_host_paired_by_its_address_and_code_is_joined_by_what_the_pairing_gives() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let told = Arc::new(Told::default());
    let pairing = LanPairing::at(host.route, code(CODE), shell(&root), told.clone()).unwrap();
    let LanPairingState::Paired { target } = told.ended() else {
        panic!("the pairing was not made");
    };
    assert_eq!(target, by_its_pairing(&root, &host));
    drop(pairing);

    let shell = Arc::into_inner(shell(&root)).unwrap();
    let viewer = Viewer::start_at(root, target, shell, Default::default(), |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
}

/// A code the host does not take fails as `rdx join` says it does, and leaves nothing to
/// join by: a join at the address afterwards fails as not paired.
#[test]
fn a_code_the_host_does_not_take_fails_and_a_join_after_it_is_not_paired() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let told = Arc::new(Told::default());
    let wrong = code(b"ABCD2346");
    let pairing = LanPairing::at(host.route, wrong, shell(&root), told.clone()).unwrap();
    let sentence = rdx_words::PAIRING_FAILED.to_owned();
    assert_eq!(told.ended(), LanPairingState::Failed { sentence });
    drop(pairing);

    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    let reason = FailReason::NotPaired;
    viewer.seen.wait_for_state(SessionState::Failed { reason });
}

/// A pairing that is cancelled while its connection waits for the host is told as
/// cancelled, once, and nothing after it: a second cancel tells nothing, and neither does
/// the pairing's end.
#[test]
fn a_pairing_cancelled_before_the_host_answers_is_told_as_cancelled_once() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // A port that takes connections and never answers one.
    let silent = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    silent.set_nonblocking(true).unwrap();
    let route = silent.local_addr().unwrap();
    let root = Root::new("viewer");
    let told = Arc::new(Told::default());
    let pairing = LanPairing::at(route, code(CODE), shell(&root), told.clone()).unwrap();
    let mut connection = None;
    wait_for("the pairing's connection", || {
        connection = silent.accept().ok();
        connection.is_some()
    });
    assert!(told.states().is_empty(), "told before the host answered");
    pairing.cancel();
    pairing.cancel();
    assert_eq!(told.ended(), LanPairingState::Cancelled);
    drop(pairing);
    assert_eq!(told.states().len(), 1);
}

/// A shell whose services panic when the pairing asks them ends the pairing, and not the
/// process: the pairing is told as failed, in the words for a viewer that is unavailable,
/// whether the log sink or the store's root panicked.
#[test]
fn a_pairing_whose_shell_panics_over_its_services_is_told_as_failed() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = Root::new("viewer");
    for at in [Panic::Sink, Panic::Root] {
        let shell = Arc::new(Panicking {
            shell: shell(&root),
            at,
        });
        let told = Arc::new(Told::default());
        // An address that nothing listens on: the pairing never gets as far as sending.
        let route = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        let _pairing = LanPairing::at(route, code(CODE), shell, told.clone()).unwrap();
        let sentence = rdx_words::STORE_UNAVAILABLE.to_owned();
        let failed = LanPairingState::Failed { sentence };
        assert_eq!(told.ended(), failed, "{at:?}");
    }
}

/// A pairing the host made is told as made even where the shell's log sink panics over the
/// line that says so, and the pairing is saved to join by: what is told is the pairing's
/// end, not the log's.
#[test]
fn a_pairing_made_is_told_as_paired_though_the_log_sink_panics_over_its_line() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let shell = Arc::new(Panicking {
        shell: shell(&root),
        at: Panic::Line,
    });
    let told = Arc::new(Told::default());
    let pairing = LanPairing::at(host.route, code(CODE), shell, told.clone()).unwrap();
    let ended = told.ended();
    let target = by_its_pairing(&root, &host);
    assert_eq!(ended, LanPairingState::Paired { target });
    drop(pairing);

    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
}

/// The hosts this viewer has an approved pairing with are listed, each under the id `rdx`
/// lists its pairing by and at the address it joins by, and a code the host did not take
/// lists nothing. Before there was a call for it, a viewer with no list of nearby hosts could
/// not show which hosts it had paired with.
#[test]
fn the_hosts_paired_with_are_listed_and_a_pairing_the_host_refused_is_not() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    assert_eq!(saved_lan_hosts(shell(&root)), Ok(Vec::new()));

    let refused = Arc::new(Told::default());
    let wrong = code(b"ABCD2346");
    let pairing = LanPairing::at(host.route, wrong, shell(&root), refused.clone()).unwrap();
    assert!(matches!(refused.ended(), LanPairingState::Failed { .. }));
    drop(pairing);
    assert_eq!(saved_lan_hosts(shell(&root)), Ok(Vec::new()));

    let told = Arc::new(Told::default());
    let pairing = LanPairing::at(host.route, code(CODE), shell(&root), told.clone()).unwrap();
    assert!(matches!(told.ended(), LanPairingState::Paired { .. }));
    drop(pairing);
    let paired = pairings_under(&root.0).unwrap();
    let paired: Vec<_> = paired
        .iter()
        .filter(|pairing| pairing.role() == PairingRole::Viewer)
        .collect();
    assert_eq!(paired.len(), 1);
    let target = by_its_pairing(&root, &host);
    let id = paired[0].id();
    assert_eq!(
        saved_lan_hosts(shell(&root)),
        Ok(vec![SavedLanHost { id, target }])
    );
    // The same host with the whole digest of its key, which tells it from a host whose key
    // was made to share its id.
    let keyed = saved_lan_hosts_keyed(shell(&root)).unwrap();
    let digests: Vec<_> = keyed
        .iter()
        .map(|keyed| keyed.key_digest.as_str())
        .collect();
    assert_eq!(digests, [key_digest(paired[0].peer_key())]);
    assert_eq!(keyed[0].host, saved_lan_hosts(shell(&root)).unwrap()[0]);
}

/// Read without the store's outbound role, the saved hosts are exactly those a read under
/// the role lists, each with the same id, target and digest. The read still answers while
/// another opener holds the role (a viewer of another process, for one), where a read under
/// the role would wait for it and fail: the RDX interface names a saved host to `rdx join`
/// by this read beside a viewer whose LAN session holds the role.
#[test]
fn the_hosts_read_without_the_role_are_those_read_under_it_and_answer_while_another_holds_it() {
    let first = Host::start(HostOptions::default());
    let second = Host::start_beside(&first, HostOptions::default());
    let root = Root::new("viewer");
    for host in [&first, &second] {
        let told = Arc::new(Told::default());
        let pairing = LanPairing::at(host.route, code(CODE), shell(&root), told.clone()).unwrap();
        assert!(matches!(told.ended(), LanPairingState::Paired { .. }));
        drop(pairing);
    }
    let channel = ExperimentalStoreChannel::Development;

    let under_the_role = saved_lan_hosts_keyed(shell(&root)).unwrap();
    assert_eq!(under_the_role.len(), 2);
    assert_eq!(
        saved_lan_hosts_unlocked(shell(&root)),
        Ok(under_the_role.clone())
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let holder = runtime.block_on(super::directory::other_holder(&root.0));
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    let opening = ExperimentalLanHelper::open_unless_held(root.0.clone(), channel, until);
    let held = runtime.block_on(opening).err();
    assert_eq!(held, Some(StoreError::Busy), "the role is held");
    assert_eq!(saved_lan_hosts_unlocked(shell(&root)), Ok(under_the_role));
    runtime.block_on(async move { drop(holder) });
}

/// Of the pairings a read without the role finds, only the approved are listed, and this
/// computer's own host among them, as a read under the role lists them: each under the first
/// twelve digits of its key's digest, joined by its handle where it was last reached, in the
/// order of their ids. The tests' hosts leave no pairing begun and not approved in a store,
/// so the entries are made here.
#[test]
fn a_read_without_the_role_lists_only_approved_pairings_by_their_ids() {
    let entry = |n: u8, digit: &str, is_approved, has_own_key| SavedHostEntry {
        handle: [n; 16],
        route: SocketAddr::from(([192, 0, 2, n], 47890)),
        is_approved,
        has_own_key,
        key_digest: digit.repeat(64),
    };
    let listed = approved_hosts(vec![
        entry(1, "b", true, false),
        entry(2, "a", false, false),
        entry(3, "0", true, true),
    ]);
    let host = |n: u8, digit: &str| KeyedLanHost {
        host: SavedLanHost {
            id: digit.repeat(12),
            target: Target::Lan {
                address: format!("192.0.2.{n}:47890"),
                pairing: Some(format!("{n:02x}").repeat(16)),
            },
        },
        key_digest: digit.repeat(64),
    };
    assert!(listed == [host(3, "0"), host(1, "b")]);
}

/// A pairing forgotten by the whole digest of its host's key is no longer listed, and a join
/// by it is no longer made; a digest no pairing has forgets nothing, and forgetting again
/// finds nothing. Before there was a call for it, the phone could not forget a computer.
#[test]
fn a_forgotten_pairing_is_no_longer_listed_and_another_digest_forgets_nothing() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let told = Arc::new(Told::default());
    let pairing = LanPairing::at(host.route, code(CODE), shell(&root), told.clone()).unwrap();
    assert!(matches!(told.ended(), LanPairingState::Paired { .. }));
    drop(pairing);
    let keyed = saved_lan_hosts_keyed(shell(&root)).unwrap();
    assert_eq!(keyed.len(), 1);
    let digest = keyed[0].key_digest.clone();

    // Same id, other digest: the pairing stays.
    let mut other = digest.clone();
    let last = if other.ends_with('0') { "1" } else { "0" };
    other.replace_range(other.len() - 1.., last);
    assert_eq!(forget_saved_lan_host(shell(&root), &other), Ok(false));
    assert_eq!(saved_lan_hosts(shell(&root)).unwrap().len(), 1);

    assert_eq!(forget_saved_lan_host(shell(&root), &digest), Ok(true));
    assert_eq!(saved_lan_hosts(shell(&root)), Ok(Vec::new()));
    assert_eq!(forget_saved_lan_host(shell(&root), &digest), Ok(false));
}

/// A store that cannot be opened is said to be so, and lists nothing: a root that is not
/// given whole is one no store opens.
#[test]
fn a_store_that_cannot_be_opened_lists_no_hosts() {
    let mut relative = shell(&Root::new("viewer"));
    Arc::get_mut(&mut relative).unwrap().root = "RDX/development/LAN".to_owned();
    assert_eq!(
        saved_lan_hosts(relative.clone()),
        Err(SavedLanHostsError::PairingStore)
    );
    assert_eq!(
        saved_lan_hosts_unlocked(relative),
        Err(SavedLanHostsError::PairingStore)
    );

    // A folder another account may write to, which no store opens either.
    let shared = Root::new("viewer");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o770);
    std::fs::set_permissions(&shared.0, mode).unwrap();
    assert_eq!(
        saved_lan_hosts(shell(&shared)),
        Err(SavedLanHostsError::PairingStore)
    );
    assert_eq!(
        saved_lan_hosts_unlocked(shell(&shared)),
        Err(SavedLanHostsError::PairingStore)
    );
}

/// Only an address as a host prints it for a pairing is taken: a private IPv4 address of
/// this network with RDX's port, written as the host writes it. Every other address, and a
/// code that is not a host's, is refused when the pairing is begun, and nothing is told.
#[test]
fn only_an_address_and_a_code_as_a_host_prints_them_begin_a_pairing() {
    let port = rdx_protocol::PUBLIC_PORT;
    let v4 = |octets: [u8; 4], port| SocketAddrV4::new(Ipv4Addr::from(octets), port).to_string();
    let root = Root::new("viewer");
    let told = Arc::new(Told::default());
    let begin = |address: String, code: &str| {
        LanPairing::begin(address, code.to_owned(), shell(&root), told.clone()).err()
    };
    let refused = [
        v4([127, 0, 0, 1], port),
        v4([169, 254, 1, 1], port),
        v4([100, 64, 0, 1], port),
        v4([192, 0, 2, 1], port),
        v4([8, 8, 8, 8], port),
        v4([192, 168, 1, 1], port + 1),
        v4([192, 168, 1, 1], 0),
        format!("{}.168.001.1:{port}", 192),
        Ipv4Addr::new(10, 1, 2, 3).to_string(),
        SocketAddrV6::new(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1), port, 0, 0).to_string(),
        SocketAddrV6::new(
            Ipv4Addr::from([192, 168, 1, 1]).to_ipv6_mapped(),
            port,
            0,
            0,
        )
        .to_string(),
        "host.local:49379".to_owned(),
        String::new(),
    ];
    for address in refused {
        let refusal = begin(address.clone(), "ABCD-2345");
        assert_eq!(refusal, Some(LanPairingError::InvalidAddress), "{address}");
    }
    let address = v4([10, 1, 2, 3], port);
    for code in [
        "",
        "ABCD-234",
        "ABCD-23456",
        "ABCD-2341",
        "ABCD_2345",
        "ABCD--2345",
    ] {
        let refusal = begin(address.clone(), code);
        assert_eq!(refusal, Some(LanPairingError::InvalidCode), "{code:?}");
    }
    assert!(told.states().is_empty());

    // What a host prints is read as the route it names. A pairing begun there would send a
    // code to this network, so the reading is asked by itself.
    for (octets, padding) in [
        ([10, 1, 2, 3], ""),
        ([172, 16, 0, 1], ""),
        ([192, 168, 1, 1], " "),
    ] {
        let route = SocketAddr::from(SocketAddrV4::new(Ipv4Addr::from(octets), port));
        let printed = format!("{padding}{route}{padding}");
        assert_eq!(
            crate::lan_pairing::address(&printed),
            Some(route),
            "{printed:?}"
        );
    }
}

/// A pairing by a scanned invitation is made only with the host it names. A host that proves
/// another key, or answers for another pairing window, fails as a connection that failed, as
/// `rdx join` says it; the host whose key and window the invitation carries is paired with by
/// its code. Before there was a call for it, a scanned code paired with whoever answered.
#[test]
fn a_pairing_by_a_scanned_invitation_is_made_only_with_the_host_it_names() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let mut other_key = host.key;
    other_key[20] ^= 1;
    let mut other_window = host.pairing_instance;
    other_window[0] ^= 1;
    // A key the host does not prove is a connection that failed; a window of another run is
    // a host that is not the one the code is for.
    let others = [
        (
            other_key,
            host.pairing_instance,
            rdx_words::CONNECTION_FAILED,
        ),
        (host.key, other_window, rdx_words::PAIRING_WRONG_HOST),
    ];
    for (host_key, pairing_instance, said) in others {
        let expected = Expected {
            host_key,
            pairing_instance,
        };
        let told = Arc::new(Told::default());
        let pairing =
            LanPairing::invited_at(host.route, code(CODE), expected, shell(&root), told.clone())
                .unwrap();
        let sentence = said.to_owned();
        assert_eq!(told.ended(), LanPairingState::Failed { sentence });
        drop(pairing);
    }

    let expected = Expected {
        host_key: host.key,
        pairing_instance: host.pairing_instance,
    };
    let told = Arc::new(Told::default());
    let pairing =
        LanPairing::invited_at(host.route, code(CODE), expected, shell(&root), told.clone())
            .unwrap();
    let ended = told.ended();
    let target = by_its_pairing(&root, &host);
    assert_eq!(ended, LanPairingState::Paired { target });
    drop(pairing);
}

/// A scanned invitation is dialed only where a host issues one: a private IPv4 address of this
/// network with RDX's port. One for any other address, an IPv6 one included, is refused when
/// the pairing is begun, and nothing is told. One a host issues begins a pairing, which here
/// meets a store that cannot be opened before it sends anything.
#[test]
fn a_scanned_invitation_begins_a_pairing_only_at_an_address_a_host_issues() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let port = rdx_protocol::PUBLIC_PORT;
    let mut host_key = [0x66; 44];
    host_key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
    let invitation =
        |address: SocketAddr| QrInvitation::new(address, host_key, [0x42; 16], *CODE).unwrap();
    let v4 = |octets: [u8; 4], port| SocketAddr::from(SocketAddrV4::new(octets.into(), port));
    let v6 = |ip: Ipv6Addr| SocketAddr::from(SocketAddrV6::new(ip, port, 0, 0));
    let root = Root::new("viewer");
    let told = Arc::new(Told::default());
    let refused = [
        v4([192, 0, 2, 10], port),
        v4([100, 64, 0, 1], port),
        v4([169, 254, 1, 1], port),
        v4([10, 1, 2, 3], port + 1),
        v6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x10)),
        v6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1)),
    ];
    for address in refused {
        let refusal = LanPairing::begin_invited(invitation(address), shell(&root), told.clone());
        assert_eq!(
            refusal.err(),
            Some(LanPairingError::InvalidAddress),
            "{address}"
        );
    }
    assert!(told.states().is_empty());

    let mut no_store = shell(&root);
    Arc::get_mut(&mut no_store).unwrap().root = "RDX/development/LAN".to_owned();
    let issued = invitation(v4([10, 1, 2, 3], port));
    let _pairing = LanPairing::begin_invited(issued, no_store, told.clone()).unwrap();
    let sentence = rdx_words::STORE_UNAVAILABLE.to_owned();
    assert_eq!(told.ended(), LanPairingState::Failed { sentence });
}
