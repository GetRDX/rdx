//! A pairing by a host's LAN address and its code (`facade::LanPairing`): the reading of the
//! address, and the pairing's own thread.
//!
//! The exchange is the home window's (`crate::pairing::pair`), on the process's one holder
//! of the pairing store's outbound role (`crate::store`), so a pairing made here is the
//! store's like any other, and a join by a pairing finds it. Nobody is let in anywhere from
//! here: the host decides by the code. The code lives in its zeroized `PairingCode` until
//! it is sent, and in the one exchange after that; it is never logged.

use crate::facade::{
    KeyedLanHost, LanPairingError, LanPairingEvents, LanPairingState, LogCategory,
    PlatformServices, SavedLanHost, SavedLanHostsError, Target,
};
use crate::log::Log;
use crate::pairing::{self, PAIRING_OPENS_WITHIN, STORE_ANSWERS_WITHIN};
use crate::store::pairing_store;
use rdx_protocol::qr_invitation::QrInvitation;
use rdx_session::lan::discovery::key_digest;
use rdx_session::lan::{ExchangeError, PairingCode, SavedPairingState};
use std::net::{IpAddr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::oneshot;
use tokio::time::Instant;

/// How many hexadecimal digits of the key's digest a saved host's id has: as many as `rdx`
/// lists a pairing under.
const ID_DIGITS: usize = 12;

/// The route an address names, where it is one a host prints for a pairing: a private IPv4
/// address (RFC 1918) with RDX's port, written as the host writes it, `a.b.c.d:port`, with
/// nothing around it but spaces. These are `rdx join`'s rules for a LAN route.
pub(crate) fn address(text: &str) -> Option<SocketAddr> {
    let text = text.trim();
    let route: SocketAddr = text.parse().ok()?;
    let is_printed = route.to_string() == text;
    (is_printed && is_issued(route)).then_some(route)
}

/// The route a scanned invitation names, where it is one a host issues an invitation for: a
/// private IPv4 address (RFC 1918) with RDX's port. An IPv6 record parses, and is refused here.
pub(crate) fn invited(invitation: &QrInvitation) -> Option<SocketAddr> {
    let route = invitation.address();
    is_issued(route).then_some(route)
}

/// Whether a host gives `route` for a pairing.
fn is_issued(route: SocketAddr) -> bool {
    let IpAddr::V4(ip) = route.ip() else {
        return false;
    };
    ip.is_private() && route.port() == rdx_protocol::PUBLIC_PORT
}

/// The host a scanned invitation names: the key its pairing connection pins, and the run of the
/// host (its LAN instance) its hello must name before the code is sent. A superseded window of
/// the same run names it too, so it is still sent the code and that run's current window is
/// charged a start.
#[derive(Clone, Copy)]
pub(crate) struct Expected {
    pub host_key: [u8; 44],
    pub pairing_instance: [u8; 16],
}

/// A pairing on its thread, which ends it when asked to.
pub(crate) struct Running {
    cancel: Mutex<Option<oneshot::Sender<()>>>,
}

impl Running {
    /// Asks the pairing's thread to end it. Idempotent; a pairing that ended already is not
    /// told anything more.
    pub(crate) fn cancel(&self) {
        let cancel = self
            .cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(cancel) = cancel {
            // A thread that is gone told how the pairing ended already.
            let _ = cancel.send(());
        }
    }
}

/// Starts the pairing's thread. The runtime is made first, so that a pairing that cannot
/// run is none.
pub(crate) fn spawn(
    route: SocketAddr,
    code: PairingCode,
    expected: Option<Expected>,
    services: Arc<dyn PlatformServices>,
    events: Arc<dyn LanPairingEvents>,
) -> Result<Running, LanPairingError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| LanPairingError::Unavailable)?;
    let (cancel, cancelled) = oneshot::channel();
    let thread = move || {
        let mut log = None;
        let pairing = AssertUnwindSafe(|| {
            // The shell's services are asked here, where a panic of theirs is caught too.
            let log = log.insert(Log::new(services.log_sink()));
            let root = PathBuf::from(services.pairing_store_root());
            let ended = runtime.block_on(run(root, route, code, expected, cancelled));
            ended_as(log, route, ended)
        });
        // A panic of the core or of the shell's services ends the pairing, never the process.
        let state = catch_unwind(pairing).unwrap_or_else(|_| {
            say_failure(log.as_ref(), "lan pairing failed");
            let sentence = rdx_words::STORE_UNAVAILABLE.to_owned();
            LanPairingState::Failed { sentence }
        });
        let told = AssertUnwindSafe(|| events.on_lan_pairing(state));
        if catch_unwind(told).is_err() {
            say_failure(log.as_ref(), "lan pairing event panicked in the shell");
        }
        // An exchange that was cancelled ends by itself; nothing waits for it.
        runtime.shutdown_background();
    };
    std::thread::Builder::new()
        .name("rdx-viewer-lan-pairing".into())
        .spawn(thread)
        .map_err(|_| LanPairingError::Unavailable)?;
    let cancel = Mutex::new(Some(cancel));
    Ok(Running { cancel })
}

/// What is told of how the pairing ended, and logged: its kind, never the host or the code.
/// The state is decided first, and the line is logged apart from it: a sink that panics over
/// the line does not make a saved pairing into a failed one.
fn ended_as(
    log: &Log,
    route: SocketAddr,
    ended: Option<Result<[u8; 16], ExchangeError>>,
) -> LanPairingState {
    let (state, line) = match ended {
        Some(Ok(handle)) => {
            // By the pairing just made: another host at the address later is not joined.
            let target = Target::lan_by_pairing(route.to_string(), &handle);
            (
                LanPairingState::Paired { target },
                Some("lan pairing made".to_owned()),
            )
        }
        Some(Err(error)) => {
            let sentence = pairing::failed(error).to_owned();
            let line = format!("lan pairing failed kind={}", pairing::kind(error));
            (LanPairingState::Failed { sentence }, Some(line))
        }
        None => (LanPairingState::Cancelled, None),
    };
    if let Some(line) = line {
        say(|| log.notice(LogCategory::Session, line));
    }
    state
}

/// An error line, where there is a log.
fn say_failure(log: Option<&Log>, line: &'static str) {
    if let Some(log) = log {
        say(|| log.error(LogCategory::Session, line.to_owned()));
    }
}

/// Writes a line to the shell's log sink, which may panic over it: such a panic is caught
/// and changes nothing that is told.
fn say(line: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(line));
}

/// The pairing, until it ends or is cancelled: None where it was cancelled first. A
/// cancelled pairing waits for nothing, the store's opening included. With `expected`, it is
/// made only with the host a scanned invitation names.
async fn run(
    root: PathBuf,
    route: SocketAddr,
    code: PairingCode,
    expected: Option<Expected>,
    cancelled: oneshot::Receiver<()>,
) -> Option<Result<[u8; 16], ExchangeError>> {
    let pairing = async move {
        // A person asked for it, so it waits for the store as long as a join does.
        let held = pairing_store(root)
            .take(PAIRING_OPENS_WITHIN)
            .await
            .map_err(ExchangeError::Storage)?;
        let helper = held.helper().clone();
        match expected {
            None => pairing::pair(helper, Some(route), code).await,
            Some(host) => {
                let (key, window) = (host.host_key, host.pairing_instance);
                pairing::pair_expecting(helper, route, code, key, window).await
            }
        }
    };
    tokio::select! {
        biased;
        // A pairing whose `LanPairing` is gone without a cancel is ended too.
        _ = cancelled => None,
        ended = pairing => Some(ended),
    }
}

/// The hosts with an approved pairing in the store at the shell's root, read through the
/// process's one holder of its outbound role, on a runtime of this call's own.
pub(crate) fn saved(
    services: &dyn PlatformServices,
) -> Result<Vec<KeyedLanHost>, SavedLanHostsError> {
    let root = PathBuf::from(services.pairing_store_root());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| SavedLanHostsError::Internal)?;
    let saved = runtime.block_on(async {
        let held = pairing_store(root).take(PAIRING_OPENS_WITHIN).await?;
        held.helper()
            .saved_pairings(Instant::now() + STORE_ANSWERS_WITHIN)
            .await
    });
    let saved = saved.map_err(|_| SavedLanHostsError::PairingStore)?;
    let approved = saved
        .into_iter()
        .filter(|pairing| pairing.state() == SavedPairingState::Approved);
    let hosts = approved.map(|pairing| {
        let digest = key_digest(pairing.peer_key());
        keyed(pairing.route_hint(), pairing.handle().bytes(), digest)
    });
    Ok(by_id(hosts.collect()))
}

/// [`saved`], read without the store's outbound role (`pairing::read_unlocked`): it neither
/// waits for nor takes the role, so it answers while a viewer of another process holds it,
/// and it makes and writes nothing (a store that is not there has no hosts). It lists what
/// [`saved`] lists of the same store: the approved pairings, this computer's own host
/// included, each as [`saved`] gives it. It reads the disk, so it is called where blocking
/// is allowed.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn saved_unlocked(
    services: &dyn PlatformServices,
) -> Result<Vec<KeyedLanHost>, SavedLanHostsError> {
    let root = PathBuf::from(services.pairing_store_root());
    let saved = pairing::read_unlocked(&root).map_err(|_| SavedLanHostsError::PairingStore)?;
    Ok(approved_hosts(saved))
}

/// The hosts of the approved pairings among `saved`, as [`saved`] lists them.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn approved_hosts(saved: Vec<rdx_session::lan::SavedHostEntry>) -> Vec<KeyedLanHost> {
    let approved = saved.into_iter().filter(|host| host.is_approved);
    let hosts = approved.map(|host| keyed(host.route, &host.handle, host.key_digest));
    by_id(hosts.collect())
}

/// A saved host as a list of them gives it: under the id `rdx` lists its pairing by (the
/// first digits of `key_digest`), joined by its pairing `handle` at `route`, where it was last
/// reached.
fn keyed(route: SocketAddr, handle: &[u8; 16], key_digest: String) -> KeyedLanHost {
    let mut id = key_digest.clone();
    id.truncate(ID_DIGITS);
    let target = Target::lan_by_pairing(route.to_string(), handle);
    let host = SavedLanHost { id, target };
    KeyedLanHost { host, key_digest }
}

fn by_id(mut hosts: Vec<KeyedLanHost>) -> Vec<KeyedLanHost> {
    hosts.sort_by(|one, other| one.host.id.cmp(&other.host.id));
    hosts
}

/// Revokes this viewer's approved pairing with the host whose key has `key_digest` (the whole
/// digest, never the id alone), in the store at the shell's root, through the process's one
/// holder of its outbound role, on a runtime of this call's own. Returns whether there was
/// one: a pairing already gone is not an error. Only this viewer's record changes: the host
/// keeps its own until its owner forgets this viewer there, as `rdx devices forget` does.
pub(crate) fn forget(
    services: &dyn PlatformServices,
    key_digest_hex: &str,
) -> Result<bool, SavedLanHostsError> {
    let root = PathBuf::from(services.pairing_store_root());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| SavedLanHostsError::Internal)?;
    let forgotten = runtime.block_on(async {
        let held = pairing_store(root).take(PAIRING_OPENS_WITHIN).await?;
        let until = Instant::now() + STORE_ANSWERS_WITHIN;
        let saved = held.helper().saved_pairings(until).await?;
        let Some(pairing) = saved.into_iter().find(|pairing| {
            pairing.state() == SavedPairingState::Approved
                && key_digest(pairing.peer_key()) == key_digest_hex
        }) else {
            return Ok(false);
        };
        let key: [u8; 44] = pairing
            .peer_key()
            .try_into()
            .map_err(|_| rdx_session::lan::StoreError::Corrupt)?;
        held.helper()
            .revoke(&key, pairing.generation(), until)
            .await
            .map(|_| true)
    });
    forgotten.map_err(|_: rdx_session::lan::StoreError| SavedLanHostsError::PairingStore)
}

/// The id a saved host is listed under, from its key: the first digits of the key's digest.
pub(crate) fn host_id(peer_key: &[u8]) -> String {
    let mut id = key_digest(peer_key);
    id.truncate(ID_DIGITS);
    id
}
