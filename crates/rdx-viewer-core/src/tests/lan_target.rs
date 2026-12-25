//! Which saved pairing a LAN join goes by, against two of the session crate's own LAN hosts
//! in process that this viewer has both paired with.
//!
//! The address a host was paired at is a port in front of it, which can be handed to the
//! other host, as a network hands an address to whichever computer answers for it: after a
//! DHCP lease went to another computer, or under a spoofed ARP or DHCP answer.

use super::host::{Command, Host, HostOptions};
use super::{pair, shell, storeless_shell, wait_for, Root, Seen, Shell, Viewer};
use crate::facade::{
    saved_lan_hosts_keyed, FailReason, SessionState, StartError, StartOptions, Target,
    ViewerSession,
};
use rdx_session::lan::discovery::key_digest;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// A port that passes each connection on to the host it is turned to when the connection
/// arrives, and keeps passing it there.
struct Proxy {
    route: SocketAddr,
    to: Arc<Mutex<SocketAddr>>,
    is_quitting: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Proxy {
    fn to(host: SocketAddr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let route = listener.local_addr().unwrap();
        let to = Arc::new(Mutex::new(host));
        let is_quitting = Arc::new(AtomicBool::new(false));
        let thread = {
            let (to, is_quitting) = (to.clone(), is_quitting.clone());
            std::thread::spawn(move || {
                let mut open = Vec::new();
                while !is_quitting.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((viewer, _)) => {
                            let host = *to.lock().unwrap();
                            if let Some(ends) = joined(viewer, host) {
                                open.extend(ends);
                            }
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("the proxy's port failed: {error}"),
                    }
                }
                for end in open {
                    let _ = end.shutdown(Shutdown::Both);
                }
            })
        };
        Self {
            route,
            to,
            is_quitting,
            thread: Some(thread),
        }
    }

    /// Connections from here on go to `host`.
    fn turn_to(&self, host: SocketAddr) {
        *self.to.lock().unwrap() = host;
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.is_quitting.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Passes `viewer` on to `host` both ways, and gives back both ends to close. None where the
/// host's port does not take the connection: the viewer's is then closed.
fn joined(viewer: TcpStream, host: SocketAddr) -> Option<[TcpStream; 2]> {
    viewer.set_nonblocking(false).ok()?;
    let host = TcpStream::connect(host).ok()?;
    let ends = [viewer.try_clone().ok()?, host.try_clone().ok()?];
    let (back, out) = (viewer.try_clone().ok()?, host.try_clone().ok()?);
    std::thread::spawn(move || pass(viewer, host));
    std::thread::spawn(move || pass(out, back));
    Some(ends)
}

/// Copies `from` to `to` until either ends, and then ends the connection both ways.
fn pass(mut from: TcpStream, mut to: TcpStream) {
    let _ = std::io::copy(&mut from, &mut to);
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

/// A shell on the store at `root`, keeping its settings at `settings` where it is given.
fn a_shell(root: &Root, settings: Option<&Root>) -> Shell {
    let shell = Arc::into_inner(shell(root)).unwrap();
    Shell {
        settings: settings.map(|settings| settings.0.to_str().unwrap().to_owned()),
        is_metered: AtomicBool::new(false),
        ..shell
    }
}

/// Waits for the join to come to an end that shows which host it reached: a session that
/// presents (here, `presented` times since it started), or one that failed.
fn settled(seen: &Seen, presented: usize) -> SessionState {
    wait_for("the join's end", || {
        let states = seen.states();
        let presents = states
            .iter()
            .filter(|state| **state == SessionState::Presenting);
        presents.count() >= presented
            || states
                .iter()
                .any(|state| matches!(state, SessionState::Failed { .. }))
    });
    *seen.states().last().unwrap()
}

const REFUSED: SessionState = SessionState::Failed {
    reason: FailReason::Unauthorized,
};

/// A saved host is joined only by its own pairing. Where the address it was saved at now
/// answers as another host this viewer has paired with, the join is refused as not the
/// selected host, and nothing of a session reaches the other host: before, the join went on
/// to the other pairing and sent that host this one's keys and clipboard. An address a person
/// types names no pairing, and is still joined by whichever saved pairing proves itself there.
#[test]
fn a_saved_host_is_refused_where_another_paired_host_answers_at_its_address() {
    let first = Host::start(HostOptions::default());
    let second = Host::start_beside(&first, HostOptions::default());
    let proxy = Proxy::to(first.route);
    let root = Root::new("viewer");
    pair(&root, proxy.route);
    pair(&root, second.route);
    let saved = saved_lan_hosts_keyed(shell(&root)).unwrap();
    let first_digest = key_digest(&first.key);
    let first_saved = saved
        .into_iter()
        .find(|host| host.key_digest == first_digest);
    let target = first_saved.unwrap().host.target;
    assert!(
        matches!(&target, Target::Lan { address, pairing: Some(_) } if *address == proxy.route.to_string()),
        "the saved host is the first's pairing at the address it was paired at"
    );
    proxy.turn_to(second.route);

    // The store is the test's to hold: it outlives this session for the next.
    let options = StartOptions::default;
    let shell = a_shell(&root, None);
    let saved_join = Viewer::start_at(Root::new("unused"), target, shell, options(), |_| {});
    assert_eq!(settled(&saved_join.seen, 1), REFUSED);
    assert!(second.seen.offers().is_empty(), "the other host was joined");
    drop(saved_join);

    let typed = Target::lan(proxy.route.to_string());
    let shell = a_shell(&root, None);
    let typed_join = Viewer::start_at(root, typed, shell, options(), |_| {});
    assert_eq!(settled(&typed_join.seen, 1), SessionState::Presenting);
    assert!(!second.seen.offers().is_empty());
}

/// A session joins its host again only by the pairing its first join was admitted by. The
/// address here was typed, so the first join took whichever saved pairing proved itself
/// there; once that address answers as another host this viewer has paired with, the join
/// after the lost connection is refused, and the other host gets nothing of the session.
/// Before, the join went on to the other pairing and the session presented that host's
/// desktop in the same window, with nothing said.
#[test]
fn a_session_joins_again_only_the_host_its_first_join_proved() {
    let first = Host::start(HostOptions::default());
    let second = Host::start_beside(&first, HostOptions::default());
    let proxy = Proxy::to(first.route);
    let root = Root::new("viewer");
    pair(&root, proxy.route);
    pair(&root, second.route);
    let settings = Root::new("settings");
    let saved = rdx_devices::settings::ViewerSettings {
        reconnect_for_secs: 30,
        ..Default::default()
    };
    rdx_devices::settings::save(&settings.0, &saved).unwrap();
    let shell = a_shell(&root, Some(&settings));
    let target = Target::lan(proxy.route.to_string());
    let viewer = Viewer::start_at(root, target, shell, StartOptions::default(), |_| {});
    assert_eq!(settled(&viewer.seen, 1), SessionState::Presenting);
    assert!(!first.seen.offers().is_empty());

    proxy.turn_to(second.route);
    first.send(Command::LoseConnection);
    assert_eq!(settled(&viewer.seen, 2), REFUSED);
    assert!(second.seen.offers().is_empty(), "the other host was joined");
}

/// A target whose pairing is no handle starts no session: it is never taken for an address
/// a person typed, which any saved pairing may join. Only 32 hexadecimal digits are a handle.
#[test]
fn a_pairing_that_is_no_handle_starts_no_session() {
    let start = |pairing: &str| {
        let target = Target::Lan {
            address: "192.0.2.1".to_owned(),
            pairing: Some(pairing.to_owned()),
        };
        let seen = Arc::new(Seen::default());
        ViewerSession::start(target, StartOptions::default(), storeless_shell(), seen)
    };
    let digits = "0123456789abcdef".repeat(2);
    let not_handles = [
        String::new(),
        digits[..31].to_owned(),
        format!("{digits}0"),
        format!("+{}", &digits[1..]),
        format!("{}g", &digits[..31]),
        format!(" {}", &digits[1..]),
        format!("{}\u{e9}", &digits[..30]),
    ];
    for pairing in &not_handles {
        let started = start(pairing);
        assert_eq!(
            started.err(),
            Some(StartError::InvalidTarget),
            "{pairing:?}"
        );
    }
    for pairing in [digits.clone(), digits.to_uppercase()] {
        start(&pairing).unwrap().close();
    }
}
