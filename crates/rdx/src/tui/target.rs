//! Typed `/join` targets. A managed session must name the hosting instance it expects. For a
//! Tailscale name or address an authenticated status check tells which one is running. A private
//! LAN address that is not a saved pairing listed under Devices has no identity to check yet, so
//! the instance comes from the host's unauthenticated status answer: the viewer owner then pairs
//! with the host's code, or uses a saved pairing that answers there, and refuses the session if
//! the authenticated host is another instance. A forged answer can therefore only make the join
//! fail. A target that is this computer itself is refused before anything is asked of it
//! (`this_computer`).
use crate::installed_viewer::{join_error, without_default_port};
use crate::{refusal, this_computer};
use rdx_control::HostInstance;
use rdx_session::{HostIdentity, PublicTarget, SelfDevice, Session};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The same words the viewer's own cancelled step reports, so a cancelled lookup and a
/// cancelled start look alike to the reducer.
pub const CANCELLED: &str = "Connection cancelled.";
pub const LAN_SILENT: &str = "No RDX host answered at that address. Check that `rdx host` is running on that computer and that it is on this network.";
pub const LAN_NOT_READY: &str =
    "The RDX host at that address cannot be joined right now: it is not ready to share its screen.";
/// Longest wait for a host to answer a status check. The owner's discovery lease is five seconds
/// and is renewed while this waits, so the wait may last that long.
pub const STATUS_WAIT: Duration = Duration::from_secs(5);
/// Longest wait for the computer at a LAN address to say which host runs there. That question
/// ends itself after this long, before the status check's wait would end it.
pub const ADDRESS_WAIT: Duration = rdx_session::lan::timing::QUERY_LIMIT;
const TIMED_OUT: &str = "That computer did not answer an RDX status check in time.";
/// How often a waiting lookup looks at the cancel flag and renews discovery.
const CANCEL_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// A private IPv4 address, which `rdx join` treats as a LAN computer, on RDX's port.
    LanAddress(SocketAddr),
    /// Anything else is looked up as a Tailscale name or address.
    Lookup,
}

/// Decides by the rule `rdx join` uses, including its handling of RDX's own port.
pub fn route(value: &str) -> Route {
    match without_default_port(value).parse::<Ipv4Addr>() {
        Ok(address) if address.is_private() => {
            Route::LanAddress(SocketAddr::new(address.into(), rdx_control::PUBLIC_PORT))
        }
        _ => Route::Lookup,
    }
}

const CHECK_NOT_STARTED: &str = "The status check could not be started.";
const LOOKUP_NOT_STARTED: &str = "The Tailscale lookup could not be started.";

/// The runtime a lookup waits on. `not_started` is what the caller was about to do, so a
/// failure never blames a status check that was not going to be made.
fn runtime(not_started: &str) -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| not_started.to_owned())
}

/// Refuses a typed LAN address that is among `own`, this computer's addresses on its
/// networks, before it is asked or joined: the interface joins other computers.
pub fn refuse_this_computer(route: SocketAddr, own: &[IpAddr]) -> Result<(), String> {
    this_computer::refuse_lan(route.ip(), own).map_err(str::to_owned)
}

/// Asks the computer at a LAN address which hosting instance runs there, without authenticating
/// it. Blocks for at most `ADDRESS_WAIT`: the question then ends itself and the address counts
/// as silent, and `STATUS_WAIT` only stands behind that. Ends early when `cancel` is set, and
/// runs `keep_alive` every `CANCEL_POLL` while it waits. A host that is not available is
/// refused here, before the person is asked for a code it could not use. An address among
/// `own`, this computer's own, is refused before anything is asked of it.
pub fn lan_instance(
    route: SocketAddr,
    own: &[IpAddr],
    cancel: &AtomicBool,
    keep_alive: &mut dyn FnMut(),
) -> Result<HostInstance, String> {
    refuse_this_computer(route, own)?;
    let deadline = Instant::now() + STATUS_WAIT;
    let work = async {
        let until = tokio::time::Instant::now() + STATUS_WAIT;
        rdx_session::lan::timing::query(route, until)
            .await
            .map_err(|_| LAN_SILENT.to_owned())
    };
    let runtime = runtime(CHECK_NOT_STARTED)?;
    let answer = runtime.block_on(wait_for(work, cancel, Some(deadline), keep_alive))?;
    if answer.available {
        Ok(answer.instance)
    } else {
        Err(LAN_NOT_READY.into())
    }
}

/// Looks the target up in Tailscale and asks it for its hosting instance. Blocks for at most
/// `STATUS_WAIT`, and ends early when `cancel` is set. `keep_alive` runs every `CANCEL_POLL`
/// while it waits. `this` is the read of this computer's own Tailscale node
/// (`this_computer`), made inside that wait and only for a typed address: a target that is
/// this computer is refused before anything is asked of it.
pub fn lookup(
    value: &str,
    this: impl Future<Output = Option<SelfDevice>>,
    cancel: &AtomicBool,
    keep_alive: &mut dyn FnMut(),
) -> Result<(SocketAddr, HostIdentity), String> {
    let runtime = runtime(CHECK_NOT_STARTED)?;
    let value = without_default_port(value);
    let work = async {
        let target = this_computer::resolve_other(value, this)
            .await
            .map_err(|error| join_error(value, &error))?;
        status_of(&target).await
    };
    let deadline = Instant::now() + STATUS_WAIT;
    runtime.block_on(wait_for(work, cancel, Some(deadline), keep_alive))
}

/// Asks a listed Tailscale device for its hosting instance, with the check made before a join,
/// which waits for every address. Waits as `lookup` does.
pub fn check(
    target: &PublicTarget,
    cancel: &AtomicBool,
    keep_alive: &mut dyn FnMut(),
) -> Result<(SocketAddr, HostIdentity), String> {
    let runtime = runtime(CHECK_NOT_STARTED)?;
    let deadline = Instant::now() + STATUS_WAIT;
    runtime.block_on(wait_for(
        status_of(target),
        cancel,
        Some(deadline),
        keep_alive,
    ))
}

/// The hosting instance at `target` and the address it answered at, from the check made before
/// a join, or the words for why there is none.
async fn status_of(target: &PublicTarget) -> Result<(SocketAddr, HostIdentity), String> {
    let answer = Session::query_status(target).await;
    let seen = answer.map_err(|error| match refusal::words(error) {
        Some(words) => words.to_owned(),
        None => format!("That computer did not answer an RDX status check ({error})."),
    })?;
    Ok((seen.address, seen.host))
}

/// Finds a typed Tailscale name or address the way `rdx join` does, without asking the computer
/// anything: a join in a window of its own expects no hosting instance, so none is looked up.
/// No limit is added here, because `rdx join` adds none: the Tailscale query ends itself after
/// its own few seconds and reports that in the CLI's words, where the status check's limit and
/// its text would blame a computer that was never asked. Ends early when `cancel` is set, and
/// runs `keep_alive` every `CANCEL_POLL` while it waits. `this` is the read of this
/// computer's own Tailscale node, as for `lookup`: a target that is this computer is none.
pub fn resolve(
    value: &str,
    this: impl Future<Output = Option<SelfDevice>>,
    cancel: &AtomicBool,
    keep_alive: &mut dyn FnMut(),
) -> Result<PublicTarget, String> {
    let value = without_default_port(value);
    let work = async {
        this_computer::resolve_other(value, this)
            .await
            .map_err(|error| join_error(value, &error))
    };
    runtime(LOOKUP_NOT_STARTED)?.block_on(wait_for(work, cancel, None, keep_alive))
}

/// Waits for `work`, running `keep_alive` every `CANCEL_POLL`, until it finishes, `cancel` is
/// set or the status check's `deadline`, when there is one, passes.
async fn wait_for<T>(
    work: impl Future<Output = Result<T, String>>,
    cancel: &AtomicBool,
    deadline: Option<Instant>,
    keep_alive: &mut dyn FnMut(),
) -> Result<T, String> {
    let mut work = Box::pin(work);
    loop {
        match tokio::time::timeout(CANCEL_POLL, &mut work).await {
            Ok(result) => return result,
            Err(_) if cancel.load(Ordering::SeqCst) => return Err(CANCELLED.into()),
            Err(_) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                return Err(TIMED_OUT.into())
            }
            Err(_) => keep_alive(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_ipv4_address_is_a_lan_computer_with_or_without_the_rdx_port() {
        let private = Ipv4Addr::new(10, 1, 2, 3);
        let with_port = format!("{private}:{}", rdx_control::PUBLIC_PORT);
        let expected = Route::LanAddress(with_port.parse().unwrap());
        assert_eq!(route(&private.to_string()), expected);
        assert_eq!(route(&with_port), expected);
    }

    #[test]
    fn names_and_other_addresses_are_looked_up() {
        let private_with_other_port = format!("{}:5900", Ipv4Addr::new(10, 0, 0, 5));
        for value in [
            "synthetic-host",
            "synthetic-host.example.ts.net",
            "192.0.2.1",
            "198.51.100.7:49379",
            &private_with_other_port,
        ] {
            assert_eq!(route(value), Route::Lookup, "{value}");
        }
    }

    /// One host answering the unauthenticated status question the way a real one does.
    fn answering_host(is_available: bool) -> SocketAddr {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut question = [0; 24];
            socket.read_exact(&mut question).unwrap();
            let answer = serde_json::json!({
                "nonce": question[8..],
                "instance": "b".repeat(64),
                "availability": {
                    "generation": 1,
                    "available_age_ms": is_available.then_some(1000),
                    "uncertainty_ms": 0,
                    "valid": true
                },
                "available": is_available,
            });
            let bytes = serde_json::to_vec(&answer).unwrap();
            socket
                .write_all(&(bytes.len() as u16).to_be_bytes())
                .unwrap();
            socket.write_all(&bytes).unwrap();
        });
        address
    }

    #[test]
    fn a_lan_address_names_its_hosting_instance_only_when_a_host_there_can_be_joined() {
        let cancel = AtomicBool::new(false);
        let ready = lan_instance(answering_host(true), &[], &cancel, &mut || {});
        assert_eq!(ready, Ok("b".repeat(64).parse().unwrap()));
        let not_ready = lan_instance(answering_host(false), &[], &cancel, &mut || {});
        assert_eq!(not_ready, Err(LAN_NOT_READY.to_owned()));
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent = closed.local_addr().unwrap();
        drop(closed);
        assert_eq!(
            lan_instance(silent, &[], &cancel, &mut || {}),
            Err(LAN_SILENT.to_owned())
        );
    }

    /// A host listens at one of this computer's own addresses. That address, typed, is
    /// refused, and nothing connects to the host for it.
    #[test]
    fn an_address_of_this_computers_own_is_refused_before_its_host_is_asked() {
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        host.set_nonblocking(true).unwrap();
        let route = host.local_addr().unwrap();
        let cancel = AtomicBool::new(false);
        let refused = lan_instance(route, &[route.ip()], &cancel, &mut || {});
        assert_eq!(refused, Err(this_computer::REFUSAL.to_owned()));
        let asked = host.accept().map(|_| ());
        assert_eq!(asked.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    fn block_on<T>(work: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    }

    #[test]
    fn a_slow_lookup_keeps_discovery_renewed_until_it_answers() {
        let cancel = AtomicBool::new(false);
        let mut renewals = 0;
        let work = async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok::<_, String>(7)
        };
        let answer = block_on(wait_for(work, &cancel, None, &mut || renewals += 1));
        assert_eq!(answer, Ok(7));
        assert!(renewals >= 4, "renewed {renewals} times in 400 ms");
    }

    #[test]
    fn a_status_check_that_never_answers_times_out_and_a_cancel_ends_it_at_once() {
        let cancel = AtomicBool::new(false);
        let mut renewals = 0;
        let deadline = Some(Instant::now() + Duration::from_millis(300));
        let pending = std::future::pending::<Result<(), String>>();
        let timed_out = block_on(wait_for(pending, &cancel, deadline, &mut || renewals += 1));
        assert_eq!(timed_out, Err(TIMED_OUT.to_owned()));
        assert!(renewals >= 1);

        cancel.store(true, Ordering::SeqCst);
        let pending = std::future::pending::<Result<(), String>>();
        let cancelled = block_on(wait_for(pending, &cancel, None, &mut || {}));
        assert_eq!(cancelled, Err(CANCELLED.to_owned()));
    }
}
