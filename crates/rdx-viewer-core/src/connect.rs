//! Joining a host: over Tailscale, or by a LAN pairing this computer already saved.
//!
//! The core asks for a `direct` session with the features it would use, and judges nobody:
//! a host decides who it lets in, and what a viewer's own Tailscale says of the viewer tells
//! nothing of what it holds toward the host. It pairs with nobody either.
//!
//! What it asks for is not what it has. A host answers with the names it honours, and the
//! session carries a feature's messages only where both ends settled the name: the core
//! reads the settled list before it uses any of them.

use crate::facade::{FailReason, PinnedJoinEvents, PlatformServices, Unanswered};
use crate::retry::{JoinRetry, Rejoin};
use crate::store::{pairing_store, StoreUse};
use rdx_session::lan::SavedPairingState;
use rdx_session::peer_name::Sharing;
use rdx_session::pins::{self, Kept};
use rdx_session::{
    DesktopRequest, DesktopTarget, Error, Features, HostKey, LocalTailscale, NoAnswer,
    NoLocalTailscale, Peers, PublicTarget, ResolveError, Session, Transport, FEATURE_APP_WINDOW,
    FEATURE_AUDIO, FEATURE_CLIPBOARD, FEATURE_CLIPBOARD_IMAGES, FEATURE_CLIPBOARD_KEYS,
    FEATURE_CURSOR, FEATURE_DISPLAYS, FEATURE_ECN, FEATURE_HEVC_444, FEATURE_INPUT,
    FEATURE_MICROPHONE, FEATURE_QUALITY, FEATURE_STILLS, FEATURE_V2_LOW_LATENCY, FEATURE_VIEWPORT,
};
use std::net::{IpAddr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The host to join, as [`crate::facade::Target`] or [`crate::facade::TailscalePinned`] names
/// it once it was read.
pub(crate) enum Joining {
    Tailscale {
        device: String,
    },
    Lan {
        route: SocketAddr,
        /// The one saved pairing that joins it, by its handle. None tries each saved pairing
        /// at the route.
        pairing: Option<[u8; 16]>,
    },
    /// A host over Tailscale known by its key, and the Rust that started the session, which
    /// is told how each join ended.
    Pinned {
        route: SocketAddr,
        key: HostKey,
        joins: Arc<dyn PinnedJoinEvents>,
    },
}

impl Joining {
    /// None for a target that names nothing: an empty device, or a LAN address that is no
    /// address, with or without a port.
    pub(crate) fn of(target: crate::facade::Target) -> Option<Self> {
        match target {
            crate::facade::Target::Tailscale { device } => {
                let device = device.trim().to_owned();
                (!device.is_empty()).then_some(Self::Tailscale { device })
            }
            crate::facade::Target::Lan { address, pairing } => {
                let pairing = match pairing {
                    Some(text) => Some(handle_of(&text)?),
                    None => None,
                };
                let address = address.trim();
                let with_port = address.parse::<SocketAddr>().ok();
                let on_the_public_port = || {
                    let ip = address.parse::<IpAddr>().ok()?;
                    Some(SocketAddr::new(ip, rdx_protocol::PUBLIC_PORT))
                };
                Some(Self::Lan {
                    route: with_port.or_else(on_the_public_port)?,
                    pairing,
                })
            }
        }
    }

    /// Holds a LAN join that named no pairing to the one `joined` was admitted by, so that
    /// a join made again reaches only the host this one proved, and never another that
    /// answers at the address since.
    pub(crate) fn hold_to(&mut self, joined: &Joined) {
        if let Self::Lan {
            pairing: pairing @ None,
            ..
        } = self
        {
            *pairing = joined.pairing;
        }
    }

    /// None for a key that is no Ed25519 key. The route is the session crate's to judge,
    /// before it dials anything.
    pub(crate) fn pinned(
        target: crate::facade::TailscalePinned,
        joins: Arc<dyn PinnedJoinEvents>,
    ) -> Option<Self> {
        rdx_protocol::qr_invitation::validate_host_key(&target.host_key).then_some(Self::Pinned {
            route: target.route,
            key: target.host_key,
            joins,
        })
    }
}

/// A saved pairing's handle as a target names it: 32 lowercase hexadecimal digits, as `rdx`
/// lists the pairing's row (`lan:<handle>`).
pub(crate) fn pairing_text(handle: &[u8; 16]) -> String {
    handle.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The handle a target's text names, where it names one: 32 hexadecimal digits, of either
/// case, with nothing around them.
fn handle_of(text: &str) -> Option<[u8; 16]> {
    let digits = text.as_bytes();
    // `from_str_radix` alone would also take a sign.
    if digits.len() != 32 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut handle = [0; 16];
    for (index, byte) in handle.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * index..2 * index + 2)?, 16).ok()?;
    }
    Some(handle)
}

/// The local Tailscale a Tailscale join asks. Each join asks anew: a join that is tried
/// again looks the Tailscale up again, and keeps nothing a failed one was told.
#[derive(Clone)]
pub(crate) enum Asking {
    /// What the one lookup finds (`rdx_session::find_local_tailscale`).
    Found,
    /// The one the shell handed in.
    Given(Arc<dyn LocalTailscale>),
}

/// An admitted session, and what must live as long as it does.
pub(crate) struct Joined {
    pub session: Session,
    /// A use of the LAN store's outbound role, which a session joined by a pairing rests
    /// on. It is the process's one holder's, shared with the home window's checks, and
    /// counted as a session's (`PairingStore::take_for_session`).
    pub _store: Option<StoreUse>,
    /// The saved pairing a join by a pairing was admitted by, by its handle.
    pub pairing: Option<[u8; 16]>,
}

const STORE_OPENS_WITHIN: Duration = Duration::from_secs(5);
const STORE_ANSWERS_WITHIN: Duration = Duration::from_secs(3);
const HOST_ADMITS_WITHIN: Duration = Duration::from_secs(15);

/// What a join asks of the host beyond a session.
#[derive(Clone, Copy)]
pub(crate) struct Wants {
    /// The shell has a clipboard to offer: without one the session has no use for the
    /// `clipboard` feature, and does not ask for it.
    pub clipboard: bool,
    /// The shell's clipboard moves pictures (`PlatformClipboard::pictures`): without that
    /// the session does not ask for `clipboard-images`.
    pub clipboard_images: bool,
    /// The shell plays the session's sound (`StartOptions::audio`).
    pub audio: bool,
    /// The session shows one application's window (`StartOptions::app`).
    pub app_window: bool,
    /// The caller takes stills (`StartExtras::stills`).
    pub stills: bool,
    /// The viewer explicitly asked for HEVC 4:4:4 (`StartOptions::codec == Some(Hevc444)`).
    pub hevc_444: bool,
}

/// What the core asks of a session: no WebRTC peer, input and the view's size, the host's
/// cursor, the quality controls, the host's displays, RFC 9331 ECN/L4S feedback, clipboard text
/// where the shell has a clipboard, sound where the shell plays it, one application's window
/// where the session was started for one, stills where its Rust caller asked for them, and
/// HEVC 4:4:4 when explicitly chosen.
/// Whether the session is to be one without input is the host's answer and not known here,
/// so the cursor and the clipboard are asked for with input, and a session the host answers
/// without `input` uses neither (`run`). A host that does not answer with `quality` is sent
/// no quality request, and one that does not answer with `displays` no choice of display.
pub(crate) fn request(wants: Wants) -> DesktopRequest {
    let always = [
        FEATURE_INPUT,
        FEATURE_VIEWPORT,
        FEATURE_CURSOR,
        FEATURE_QUALITY,
        FEATURE_DISPLAYS,
        FEATURE_ECN,
        FEATURE_V2_LOW_LATENCY,
        FEATURE_MICROPHONE,
    ];
    let clipboard = wants.clipboard.then_some(FEATURE_CLIPBOARD);
    let clipboard_keys = wants.clipboard.then_some(FEATURE_CLIPBOARD_KEYS);
    let clipboard_images =
        (wants.clipboard && wants.clipboard_images).then_some(FEATURE_CLIPBOARD_IMAGES);
    let audio = wants.audio.then_some(FEATURE_AUDIO);
    let app_window = wants.app_window.then_some(FEATURE_APP_WINDOW);
    let stills = wants.stills.then_some(FEATURE_STILLS);
    let hevc_444 = wants.hevc_444.then_some(FEATURE_HEVC_444);
    let names = always
        .into_iter()
        .chain(clipboard)
        .chain(clipboard_keys)
        .chain(clipboard_images)
        .chain(audio)
        .chain(app_window)
        .chain(stills)
        .chain(hevc_444)
        .map(str::to_owned);
    DesktopRequest {
        transport: Transport::Direct,
        // Every name is within the wire's rules, and none is there twice.
        features: Features::new(names.collect()).unwrap_or_default(),
    }
}

pub(crate) async fn join(
    joining: &Joining,
    asking: Asking,
    wants: Wants,
    services: &Arc<dyn PlatformServices>,
) -> Result<Joined, Refusal> {
    match joining {
        Joining::Tailscale { device } => {
            let session = over_tailscale(device, asking, wants).await?;
            Ok(Joined {
                session,
                _store: None,
                pairing: None,
            })
        }
        Joining::Lan { route, pairing } => {
            Ok(by_pairing(*route, *pairing, wants, services.as_ref()).await?)
        }
        // From this device's addresses on its up tunnels: the connection must leave from one
        // of them, since the host signs the address it saw.
        Joining::Pinned { route, key, joins } => {
            let tunnel_addresses = tunnel_addresses(services.clone()).await?;
            let features = request(wants).features;
            let joined =
                Session::connect_desktop_pinned(*route, *key, &tunnel_addresses, features).await;
            match joined {
                Ok(session) => {
                    joins.admitted();
                    Ok(Joined {
                        session,
                        _store: None,
                        pairing: None,
                    })
                }
                Err(error) => {
                    joins.refused(error);
                    Err(pinned_refusal(error))
                }
            }
        }
    }
}

/// Why a pinned join made no session. A host that closed the connection before its hello
/// answered, however the reason reads: that is how a host turns away a device that is not
/// its owner's.
fn pinned_refusal(error: Error) -> Refusal {
    Refusal {
        is_answer: error == Error::Closed,
        ..Refusal::of(error)
    }
}

/// The addresses of this device's up tunnel interfaces, read away from this thread, which
/// is the session's only one: the shell's reading may block, and a session closed meanwhile
/// ends without waiting for it. The shell's code runs there, and its panic is the session's
/// failure, as on any of the core's threads.
pub(crate) async fn tunnel_addresses(
    services: Arc<dyn PlatformServices>,
) -> Result<Vec<IpAddr>, FailReason> {
    let read = move || catch_unwind(AssertUnwindSafe(|| services.local_interfaces()));
    let Ok(Ok(interfaces)) = tokio::task::spawn_blocking(read).await else {
        return Err(FailReason::Internal);
    };
    Ok(interfaces
        .into_iter()
        .filter(|interface| interface.is_up && interface.is_tunnel)
        .flat_map(|interface| interface.addresses)
        .map(|address| address.address)
        .collect())
}

async fn over_tailscale(device: &str, asking: Asking, wants: Wants) -> Result<Session, Refusal> {
    let tailscale = match asking {
        Asking::Given(tailscale) => tailscale,
        // The lookup reads folders and may wait for a daemon's answer: away from this
        // thread, which is the session's only one.
        Asking::Found => match tokio::task::spawn_blocking(rdx_session::find_local_tailscale).await
        {
            Ok(Ok(found)) => found.into_local(),
            Ok(Err(none)) => return Err(not_asked(&none)),
            Err(_) => return Err(FailReason::Internal.into()),
        },
    };
    // An address needs no question, and is read from no status at all. A name is looked up
    // in this computer's own status, which is what no status fails for.
    let target = match PublicTarget::from_status(&[], device) {
        Ok(literal) => literal,
        Err(ResolveError::InvalidStatus) => {
            let status = tailscale.status(Peers::Included).await.map_err(no_status)?;
            PublicTarget::from_status(status.as_bytes(), device).map_err(unresolved)?
        }
        Err(error) => return Err(unresolved(error).into()),
    };
    let desktop = DesktopTarget::Direct(target.clone());
    let joined = Session::connect_desktop_asking(desktop, request(wants), tailscale.clone()).await;
    match joined {
        Ok(session) => Ok(session),
        // Over Tailscale only a key this computer saved, or saved keys it cannot read, end a
        // join so.
        Err(Error::TargetMismatch) => Err(not_the_saved_host(device, &target, &*tailscale).await),
        Err(error) => Err(Refusal::of(error)),
    }
}

/// What the Tailscale host `device` can open for an `app-window` session, asked as its status
/// is, with this computer's own Tailscale found as a join finds it. A refusal is a join's.
pub(crate) async fn apps_over_tailscale(device: &str) -> Result<rdx_session::AppsAnswer, Refusal> {
    let tailscale = match tokio::task::spawn_blocking(rdx_session::find_local_tailscale).await {
        Ok(Ok(found)) => found.into_local(),
        Ok(Err(none)) => return Err(not_asked(&none)),
        Err(_) => return Err(FailReason::Internal.into()),
    };
    let target = match PublicTarget::from_status(&[], device) {
        Ok(literal) => literal,
        Err(ResolveError::InvalidStatus) => {
            let status = tailscale.status(Peers::Included).await.map_err(no_status)?;
            PublicTarget::from_status(status.as_bytes(), device).map_err(unresolved)?
        }
        Err(error) => return Err(unresolved(error).into()),
    };
    match Session::query_apps(&target).await {
        Ok(answer) => Ok(answer),
        Err(Error::TargetMismatch) => Err(not_the_saved_host(device, &target, &*tailscale).await),
        Err(error) => Err(refused(error).into()),
    }
}

/// Why a join over Tailscale to `target`, which `typed` named, ended as not the host this
/// computer saved a key for: what keeps the saved keys decides the reason, read away from
/// this thread, which is the session's only one. A host named by its address is known by
/// its node in the local Tailscale's status, which `tailscale` is asked for.
async fn not_the_saved_host(
    typed: &str,
    target: &PublicTarget,
    tailscale: &dyn LocalTailscale,
) -> Refusal {
    let Ok(kept) = tokio::task::spawn_blocking(rdx_session::pins::kept).await else {
        return FailReason::Internal.into();
    };
    let node = match target.expected_node() {
        Some(node) => Some(node.to_owned()),
        // Nothing can be cleared where the keys are not read.
        None if kept == Kept::Unprotected => None,
        None => node_at_address(target, tailscale).await,
    };
    let is_pinned = match (&node, kept) {
        (Some(node), Kept::Readable) => {
            let node = node.clone();
            let asked = tokio::task::spawn_blocking(move || pins::holds_kept(&node)).await;
            asked.ok().and_then(Result::ok)
        }
        _ => None,
    };
    saved_key_refusal(kept, is_pinned, typed, target, node)
}

/// The node of the device that holds the address `target` names, as the local Tailscale's
/// status has it, as `rdx devices forget-key` finds it. None where the status gives none.
async fn node_at_address(target: &PublicTarget, tailscale: &dyn LocalTailscale) -> Option<String> {
    let address = target.endpoints().first()?.socket_addr().ip();
    let status = tailscale.status(Peers::Included).await.ok()?;
    rdx_session::node_holding(status.as_bytes(), address)
}

/// What a join over Tailscale to `target`, which `typed` named, says of a host that did not
/// prove the key this computer saved for it, by what `kept` says of the saved keys: the
/// reason and the sentence the apps' card says beside its Clear Saved Key, with the device
/// named as `rdx devices forget-key` takes it for that button. `node` is the node of the host the join reached, whose key the card
/// clears, and `is_pinned` whether a key is saved for it, where that was told. Saved keys
/// that can be read and hold none for that node refused nothing: the join ended so because
/// the computer it reached is not the device it was told to join, which is said as the
/// generic refusal, with nothing to clear.
fn saved_key_refusal(
    kept: Kept,
    is_pinned: Option<bool>,
    typed: &str,
    target: &PublicTarget,
    node: Option<String>,
) -> Refusal {
    use rdx_words::join;
    if kept == Kept::Readable && is_pinned == Some(false) {
        return FailReason::Unauthorized.into();
    }
    let addresses: Vec<SocketAddr> = target
        .endpoints()
        .iter()
        .map(|address| address.socket_addr())
        .collect();
    // A target selected from the status was typed as a name; a literal one names its address.
    let name = target.expected_node().map(|_| typed);
    let host = join::host(name, &addresses);
    let device = name.map_or_else(
        || addresses.first().map(|address| address.ip().to_string()),
        |name| Some(name.to_owned()),
    );
    let device = device.unwrap_or_default();
    let (reason, told) = match kept {
        Kept::Readable => (
            FailReason::HostKeyMismatch,
            join::not_the_saved_key_in_app(&host),
        ),
        Kept::Unreadable => (
            FailReason::HostKeysUnreadable,
            join::saved_keys_unreadable_in_app(&host),
        ),
        Kept::Unprotected => (
            FailReason::HostKeysUnprotected,
            join::saved_keys_unprotected(&host),
        ),
    };
    Refusal {
        told: Some(told),
        refused_key: Some(RefusedKey { node, device }),
        ..reason.into()
    }
}

/// What clearing the saved key of the host a session failed at comes to, for a session in
/// `state` whose join was refused as `refused` names it. Only a refusal by a key that
/// clearing mends clears anything: a key that the host did not prove, or keys that cannot be
/// read, all of which clearing any one replaces, so that needs no node. It says what came of
/// it as `rdx devices forget-key` does.
pub(crate) fn forget_refused_key(
    state: crate::facade::SessionState,
    refused: Option<&RefusedKey>,
) -> crate::facade::HostKeyForgetting {
    use crate::facade::HostKeyForgetting;
    match key_to_clear(state, refused) {
        Ok((node, device)) => cleared(pins::forget_kept(node), device),
        Err(told) => HostKeyForgetting::NotCleared { told },
    }
}

/// The node whose saved key clearing clears, and the device it names, for a session in
/// `state` whose join was refused as `refused` names it; else what is said in place of
/// clearing.
fn key_to_clear(
    state: crate::facade::SessionState,
    refused: Option<&RefusedKey>,
) -> Result<(&str, &str), String> {
    use crate::facade::SessionState;
    let no_key = || crate::told::NO_KEY_REFUSED.to_owned();
    let (Some(refused), SessionState::Failed { reason }) = (refused, state) else {
        return Err(no_key());
    };
    let node = match (reason, refused.node.as_deref()) {
        (FailReason::HostKeyMismatch, Some(node)) => node,
        // The node is known from the status the join read; without it there is no key to name.
        (FailReason::HostKeyMismatch, None) => {
            let told = crate::told::failed(FailReason::TailscaleUnavailable, false);
            return Err(told.unwrap_or_default());
        }
        // Keys that cannot be read are replaced whichever node is named; one that can be read
        // by now holds no key for a node that names no host, and is left as it is.
        (FailReason::HostKeysUnreadable, node) => node.unwrap_or_default(),
        _ => return Err(no_key()),
    };
    Ok((node, refused.device.as_str()))
}

/// What clearing the saved key of `device` says once `forgot` is what came of it, as
/// `rdx devices forget-key` says it.
fn cleared(
    forgot: Result<pins::Forgot, pins::NotForgotten>,
    device: &str,
) -> crate::facade::HostKeyForgetting {
    use crate::facade::HostKeyForgetting;
    use pins::{Forgot, NotForgotten};
    use rdx_words::join;
    let is_cleared = forgot.is_ok();
    let told = match forgot {
        Ok(Forgot::Forgotten) => join::key_forgotten(device),
        Ok(Forgot::NotSaved) => join::no_key_saved(device),
        Ok(Forgot::AllForgotten) => join::KEYS_ALL_FORGOTTEN.to_owned(),
        Err(NotForgotten::Isolated) => join::KEYS_ISOLATED.to_owned(),
        Err(NotForgotten::Failed(error)) => join::keys_not_changed(&error.to_string()),
    };
    if is_cleared {
        HostKeyForgetting::Cleared { told }
    } else {
        HostKeyForgetting::NotCleared { told }
    }
}

/// Joins the host at `route` by a saved pairing: by `pinned` alone where the target named
/// one, else by each approved pairing in turn, the one that last reached its host at this
/// address first. Only an address a person typed goes on past a host that is not a
/// pairing's: a pinned join refuses it, since it is not the host the target was given for.
async fn by_pairing(
    route: SocketAddr,
    pinned: Option<[u8; 16]>,
    wants: Wants,
    services: &dyn PlatformServices,
) -> Result<Joined, Refusal> {
    let root = PathBuf::from(services.pairing_store_root());
    // The process's one holder: a home window that is checking its pairings has the store
    // open, and a second opening would wait for it and fail.
    let held = pairing_store(root.clone())
        .take_for_session(STORE_OPENS_WITHIN)
        .await
        .map_err(|_| FailReason::PairingStore)?;
    let helper = held.helper();
    let saved = helper
        .saved_pairings(Instant::now() + STORE_ANSWERS_WITHIN)
        .await
        .map_err(|_| FailReason::PairingStore)?;
    let mut approved: Vec<_> = saved
        .into_iter()
        .filter(|pairing| pairing.state() == SavedPairingState::Approved)
        .filter(|pairing| pinned.is_none_or(|handle| *pairing.handle().bytes() == handle))
        .collect();
    // The pairing that last reached its host at this address first.
    approved.sort_by_key(|pairing| pairing.route_hint() != route);
    // The choice kept beside this very store decides whether the host is told this
    // computer's name, and the shell says what that name is.
    let sharing = name_sharing(&root, services);
    for pairing in approved {
        let until = Instant::now() + HOST_ADMITS_WITHIN;
        let request = request(wants);
        let connected = helper
            .connect_desktop_with(pairing.handle(), route, None, &sharing, request, until)
            .await;
        match connected {
            Ok(session) => {
                return Ok(Joined {
                    session,
                    _store: Some(held),
                    pairing: Some(*pairing.handle().bytes()),
                })
            }
            // The host at that address is not this pairing's. A typed address may be the
            // next one's; a pinned join has no next.
            Err(Error::TargetMismatch) if pinned.is_none() => {}
            Err(error) => return Err(Refusal::of(error)),
        }
    }
    Err(FailReason::NotPaired.into())
}

/// What this join does about this computer's name: by the choice saved beside the store at
/// `root`, with the name the shell gives.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn name_sharing(root: &std::path::Path, services: &dyn PlatformServices) -> Sharing {
    use rdx_session::lan::name_sharing::{setting_beside, sharing};
    sharing(setting_beside(root), || Some(services.device_name()))
}

/// The session crate keeps that choice on desktops only. Elsewhere nobody chose either way,
/// so the join says nothing of a name: none is sent, and a host keeps the one it has for
/// this pairing. Withholding would be a person's choice, and has a host drop the name.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn name_sharing(_root: &std::path::Path, _services: &dyn PlatformServices) -> Sharing {
    Sharing::Unavailable
}

/// Why this computer's Tailscale gave no status. Only no answer at all is the network's kind
/// of failure, which a join is made again for: a reply that is too large to be an answer is
/// a reply, and the next would be as large.
fn no_status(none: NoAnswer) -> FailReason {
    match none {
        NoAnswer::DaemonUnavailable | NoAnswer::IdentityTimeout => FailReason::TailscaleUnavailable,
        NoAnswer::LimitExceeded => FailReason::TailscaleNotRunning,
    }
}

/// Why a status named no device to join. A status that says the Tailscale is not running,
/// and one that cannot be read, are answers: asking again would hear them again, and the
/// person can act on them at once. A Tailscale that is signed out gives a status without the
/// tailnet and the device's own entry, which reads as one that cannot be read, so the two
/// share a reason and a sentence that is true of both.
fn unresolved(error: ResolveError) -> FailReason {
    match error {
        ResolveError::ThisComputer => FailReason::ThisComputer,
        ResolveError::NotRunning | ResolveError::InvalidStatus => FailReason::TailscaleNotRunning,
        // The lookup's own error of asking, which `from_status` never gives.
        ResolveError::Authority(error) => refused(error),
        ResolveError::Unauthorized => FailReason::DeviceNotOwned,
        ResolveError::Ambiguous
        | ResolveError::InvalidIdentity
        | ResolveError::InvalidEndpoints => FailReason::DeviceUnclear,
        _ => FailReason::UnknownDevice,
    }
}

/// Why no session was made: the reason, and its sentence where the reason alone does not
/// give all of it.
pub(crate) struct Refusal {
    pub reason: FailReason,
    pub told: Option<String>,
    /// The host's own answer, though its reason is the network's: the join is not made again.
    pub is_answer: bool,
    /// What a join refused by a saved host key names, where it was refused so.
    pub refused_key: Option<RefusedKey>,
    /// What a join the network failed found at the host's end.
    pub unanswered: Option<Unanswered>,
}

/// The host a saved key refused, as clearing that key names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefusedKey {
    /// The Tailscale node of the host the join reached, whose key the card clears. None where
    /// the local Tailscale's status gave none for a host typed by its address.
    pub node: Option<String>,
    /// The device as `rdx devices forget-key` takes it: the name the join was typed with,
    /// else its address.
    pub device: String,
}

impl Refusal {
    /// Why a join that the session crate failed with `error` made no session.
    pub(crate) fn of(error: Error) -> Self {
        Self {
            unanswered: unanswered(error),
            ..refused(error).into()
        }
    }

    /// What follows this refusal of a join at `now`.
    pub(crate) fn next(&self, policy: &mut JoinRetry, now: Duration) -> Rejoin {
        if self.is_answer {
            return Rejoin::Fail;
        }
        policy.failed(now, self.reason)
    }
}

impl From<FailReason> for Refusal {
    fn from(reason: FailReason) -> Self {
        let told = None;
        Self {
            reason,
            told,
            is_answer: false,
            refused_key: None,
            unanswered: None,
        }
    }
}

/// What is said where the lookup gives no Tailscale to ask: that none was found, or that
/// one is refused. The lookup's own refusal line names a local filesystem path (which can
/// include an OS username), so it is never surfaced in the user-facing sentence.
fn not_asked(none: &NoLocalTailscale) -> Refusal {
    if none.refusal().is_some() {
        FailReason::TailscaleRefused.into()
    } else {
        FailReason::TailscaleNotFound.into()
    }
}

/// Why no session was made, as the facade says it.
fn refused(error: Error) -> FailReason {
    match error {
        Error::DaemonUnavailable | Error::IdentityTimeout => FailReason::TailscaleUnavailable,
        Error::Unauthorized | Error::TargetMismatch => FailReason::Unauthorized,
        Error::NotPermitted => FailReason::NotPermitted,
        Error::DirectUnavailable => FailReason::DirectUnavailable,
        Error::Busy => FailReason::Busy,
        Error::Io | Error::ConnectionTimeout | Error::HandshakeTimeout | Error::Closed => {
            FailReason::Unreachable
        }
        // On the way to a session only this computer's own pairing store answers so: it did
        // not answer in time. No network is in it, and no join is made again for it.
        Error::Timeout => FailReason::PairingStore,
        Error::InvalidProtocol | Error::LimitExceeded => FailReason::Protocol,
        Error::PairingNotAccepted => FailReason::PairingNotAccepted,
    }
}

/// What a join that failed with `error` found at the host's end, where the network failed
/// it: the connection taken and no answer within the join's deadline, or nothing at all.
/// Every error is named, so a new one does not build until it is placed.
fn unanswered(error: Error) -> Option<Unanswered> {
    match error {
        Error::HandshakeTimeout => Some(Unanswered::Slow),
        Error::Io | Error::ConnectionTimeout | Error::Closed => Some(Unanswered::Nothing),
        Error::DaemonUnavailable
        | Error::IdentityTimeout
        | Error::Unauthorized
        | Error::TargetMismatch
        | Error::InvalidProtocol
        | Error::Timeout
        | Error::LimitExceeded
        | Error::Busy
        | Error::NotPermitted
        | Error::DirectUnavailable
        | Error::PairingNotAccepted => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::{is_network, Reconnect};

    /// The whole of what makes a join be made again, from the session crate's error to the
    /// decision: a connection or a local Tailscale that gave no answer, and nothing that is
    /// an answer. Moving a refusal into the arm of a failed connection would have a viewer
    /// ask a host that said no eleven more times. Every error is named, so a new one does
    /// not build until it is put on a side.
    #[test]
    fn only_an_error_that_is_no_answer_makes_a_join_be_made_again() {
        let all = [
            Error::DaemonUnavailable,
            Error::Unauthorized,
            Error::TargetMismatch,
            Error::InvalidProtocol,
            Error::Io,
            Error::ConnectionTimeout,
            Error::IdentityTimeout,
            Error::HandshakeTimeout,
            Error::Timeout,
            Error::Closed,
            Error::LimitExceeded,
            Error::Busy,
            Error::NotPermitted,
            Error::DirectUnavailable,
            Error::PairingNotAccepted,
        ];
        for error in all {
            let is_no_answer = match error {
                Error::DaemonUnavailable
                | Error::IdentityTimeout
                | Error::Io
                | Error::ConnectionTimeout
                | Error::HandshakeTimeout
                | Error::Closed => true,
                Error::Unauthorized
                | Error::TargetMismatch
                | Error::InvalidProtocol
                | Error::Timeout
                | Error::LimitExceeded
                | Error::Busy
                | Error::NotPermitted
                | Error::DirectUnavailable
                | Error::PairingNotAccepted => false,
            };
            assert_eq!(is_network(refused(error)), is_no_answer, "{error:?}");
            // A pinned host that closed the connection before its hello answered: that is
            // how a host turns away a device that is not its owner's.
            let policy = &mut JoinRetry::new(Duration::ZERO, Reconnect::from_secs(30));
            let pinned = pinned_refusal(error).next(policy, Duration::ZERO);
            let is_made_again = matches!(pinned, Rejoin::Again { .. });
            assert_eq!(
                is_made_again,
                is_no_answer && error != Error::Closed,
                "pinned {error:?}"
            );
        }
        // What the status of this computer's Tailscale failed a name's lookup with.
        let lookups = [
            (no_status(NoAnswer::DaemonUnavailable), true),
            (no_status(NoAnswer::IdentityTimeout), true),
            (no_status(NoAnswer::LimitExceeded), false),
            (unresolved(ResolveError::NotRunning), false),
            (unresolved(ResolveError::InvalidStatus), false),
            (unresolved(ResolveError::NotFound), false),
            (unresolved(ResolveError::Unauthorized), false),
        ];
        for (reason, is_no_answer) in lookups {
            assert_eq!(is_network(reason), is_no_answer, "{reason:?}");
        }
    }

    /// A join the network failed says whether the host took the connection and did not answer
    /// in time, which is how a host whose admission is all taken looks, or nothing answered:
    /// only the deadline passing on a connection that was made is the slow host. A join that
    /// any other error failed found nothing of the kind, and a pinned join keeps what its
    /// error found though a closed connection is final for it. Every error is named, so a new
    /// one does not build until it is placed.
    #[test]
    fn a_join_the_network_failed_says_whether_the_host_took_the_connection() {
        let all = [
            Error::DaemonUnavailable,
            Error::Unauthorized,
            Error::TargetMismatch,
            Error::InvalidProtocol,
            Error::Io,
            Error::ConnectionTimeout,
            Error::IdentityTimeout,
            Error::HandshakeTimeout,
            Error::Timeout,
            Error::Closed,
            Error::LimitExceeded,
            Error::Busy,
            Error::NotPermitted,
            Error::DirectUnavailable,
            Error::PairingNotAccepted,
        ];
        for error in all {
            let expected = match error {
                Error::HandshakeTimeout => Some(Unanswered::Slow),
                Error::Io | Error::ConnectionTimeout | Error::Closed => Some(Unanswered::Nothing),
                Error::DaemonUnavailable
                | Error::IdentityTimeout
                | Error::Unauthorized
                | Error::TargetMismatch
                | Error::InvalidProtocol
                | Error::Timeout
                | Error::LimitExceeded
                | Error::Busy
                | Error::NotPermitted
                | Error::DirectUnavailable
                | Error::PairingNotAccepted => None,
            };
            let refusal = Refusal::of(error);
            assert_eq!(refusal.unanswered, expected, "{error:?}");
            // Only a reason the network gave says anything of the host's end.
            if expected.is_some() {
                assert_eq!(refusal.reason, FailReason::Unreachable, "{error:?}");
            }
            assert_eq!(
                pinned_refusal(error).unanswered,
                expected,
                "pinned {error:?}"
            );
        }
    }

    /// A Tailscale host that did not prove the key this computer saved for it is said in the
    /// apps' words, by what keeps the saved keys, and is never a mere `Unauthorized`: the
    /// card offers to clear the key of the node the join reached where clearing mends
    /// anything. The device is named as `rdx devices forget-key` takes it: by the name the
    /// join was typed with, else by its address.
    #[test]
    fn a_host_that_is_not_the_saved_key_is_said_in_the_apps_words() {
        use rdx_session::PublicAddress;
        use rdx_words::join;
        let address = SocketAddr::new(std::net::Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        let public = PublicAddress::try_from(address).unwrap();
        let named = PublicTarget::selected(vec![public], "node-fixture".into()).unwrap();
        let node = || Some("node-fixture".to_owned());
        let at = format!("studio at {address}");
        for (kept, reason, told) in [
            (
                Kept::Readable,
                FailReason::HostKeyMismatch,
                join::not_the_saved_key_in_app(&at),
            ),
            (
                Kept::Unreadable,
                FailReason::HostKeysUnreadable,
                join::saved_keys_unreadable_in_app(&at),
            ),
            (
                Kept::Unprotected,
                FailReason::HostKeysUnprotected,
                join::saved_keys_unprotected(&at),
            ),
        ] {
            let is_pinned = (kept == Kept::Readable).then_some(true);
            let refusal = saved_key_refusal(kept, is_pinned, "studio", &named, node());
            assert_eq!(refusal.reason, reason, "{kept:?}");
            assert_eq!(refusal.told, Some(told), "{kept:?}");
            // The apps show this sentence on their card: no command of the CLI or the TUI.
            let said = refusal.told.unwrap_or_default();
            assert!(
                !said.contains("rdx ") && !said.contains("/forget-key"),
                "{said}"
            );
            let refused = RefusedKey {
                node: node(),
                device: "studio".to_owned(),
            };
            assert_eq!(refusal.refused_key, Some(refused), "{kept:?}");
            assert!(!is_network(refusal.reason), "{kept:?}");
        }
        let typed = address.ip().to_string();
        let literal = PublicTarget::Literal(public);
        let refusal = saved_key_refusal(Kept::Readable, Some(true), &typed, &literal, node());
        let told = join::not_the_saved_key_in_app(&address.to_string());
        assert_eq!(refusal.told, Some(told.clone()));
        assert_eq!(
            refusal.refused_key.map(|refused| refused.device),
            Some(typed.clone())
        );
        // Where it cannot be told whether a key is saved for the host, the key may be what
        // refused it.
        let refusal = saved_key_refusal(Kept::Readable, None, &typed, &literal, None);
        assert_eq!(refusal.reason, FailReason::HostKeyMismatch);
        assert_eq!(refusal.told, Some(told));
        // Saved keys that hold none for the host refused nothing: the computer the join
        // reached is not the device it named, and there is no key to clear.
        let refusal = saved_key_refusal(Kept::Readable, Some(false), "studio", &named, node());
        assert_eq!(refusal.reason, FailReason::Unauthorized);
        assert_eq!(refusal.told, None);
        assert_eq!(refusal.refused_key, None);
    }

    /// Clearing a refused key clears the key of the node the join reached and no other, as
    /// `rdx devices forget-key` clears the device it is given, and only where clearing mends
    /// the refusal: keys that cannot be read are replaced whichever node is named, and keys
    /// in a folder others could write to, or a refusal by no key, clear nothing. What came of
    /// it is said in the command's words, and only a key no longer in the way offers a join.
    #[test]
    fn clearing_a_refused_key_clears_that_hosts_key_where_clearing_mends_the_refusal() {
        use crate::facade::{HostKeyForgetting, SessionState};
        use rdx_session::pins::{Forgot, NotForgotten};
        use rdx_words::join;
        let failed = |reason| SessionState::Failed { reason };
        let refused = |node: Option<&str>| RefusedKey {
            node: node.map(str::to_owned),
            device: "studio".to_owned(),
        };
        let at = refused(Some("node-fixture"));
        let unnamed = refused(None);
        let no_key = Err(crate::told::NO_KEY_REFUSED.to_owned());
        let no_tailscale = crate::told::failed(FailReason::TailscaleUnavailable, false);
        let cases = [
            (
                failed(FailReason::HostKeyMismatch),
                Some(&at),
                Ok(("node-fixture", "studio")),
            ),
            (
                failed(FailReason::HostKeyMismatch),
                Some(&unnamed),
                Err(no_tailscale.unwrap()),
            ),
            (
                failed(FailReason::HostKeysUnreadable),
                Some(&at),
                Ok(("node-fixture", "studio")),
            ),
            (
                failed(FailReason::HostKeysUnreadable),
                Some(&unnamed),
                Ok(("", "studio")),
            ),
            (
                failed(FailReason::HostKeysUnprotected),
                Some(&at),
                no_key.clone(),
            ),
            (failed(FailReason::Unauthorized), None, no_key.clone()),
            (SessionState::Connecting, Some(&at), no_key),
        ];
        for (state, refused, expected) in cases {
            assert_eq!(
                key_to_clear(state, refused),
                expected,
                "{state:?} {refused:?}"
            );
        }
        let cleared_as = |told: String| HostKeyForgetting::Cleared { told };
        let not_cleared = |told: String| HostKeyForgetting::NotCleared { told };
        let failed_save = std::io::Error::other("refused");
        let said = failed_save.to_string();
        let outcomes = [
            (
                Ok(Forgot::Forgotten),
                cleared_as(join::key_forgotten("studio")),
            ),
            (
                Ok(Forgot::NotSaved),
                cleared_as(join::no_key_saved("studio")),
            ),
            (
                Ok(Forgot::AllForgotten),
                cleared_as(join::KEYS_ALL_FORGOTTEN.to_owned()),
            ),
            (
                Err(NotForgotten::Isolated),
                not_cleared(join::KEYS_ISOLATED.to_owned()),
            ),
            (
                Err(NotForgotten::Failed(failed_save)),
                not_cleared(join::keys_not_changed(&said)),
            ),
        ];
        for (forgot, expected) in outcomes {
            let what = format!("{forgot:?}");
            assert_eq!(cleared(forgot, "studio"), expected, "{what}");
        }
    }

    /// A refused Tailscale lookup must return the fixed refusal reason without appending raw
    /// lookup lines (which can contain local filesystem paths or OS usernames).
    #[test]
    fn a_refused_tailscale_lookup_omits_local_paths_from_the_sentence() {
        let refused = NoLocalTailscale::Endpoint(rdx_session::EndpointRefusal::Writable);
        assert!(refused.refusal().is_some());
        let outcome = not_asked(&refused);
        assert_eq!(outcome.reason, FailReason::TailscaleRefused);
        assert_eq!(outcome.told, None);

        let missing = NoLocalTailscale::Program(rdx_session::NoTailscale::NotFound);
        let outcome = not_asked(&missing);
        assert_eq!(outcome.reason, FailReason::TailscaleNotFound);
        assert_eq!(outcome.told, None);
    }
}
