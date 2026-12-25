//! Pairing with a host by the LAN address it prints and the code it shows, for a viewer
//! that has no list of nearby hosts to pair from, such as the phone's.
//!
//! It is the one code exchange of `docs/lan-pairing.md` that `rdx join` and the home
//! window's list make, through the same pairing store, and the host decides by the code.
//! What is saved is a pairing this viewer joins by afterwards, as [`Target::Lan`] at the
//! address it was made at, by that pairing alone. Nothing ever asks for approval, and a code is never logged and
//! never told: the states below print no code and no address. The string the code comes in
//! is wiped as soon as it is read, and the core's own copy once it is sent; a copy the shell
//! kept is the shell's to wipe.

use super::services::PlatformServices;
use super::session::Target;
use crate::lan_pairing;
use rdx_protocol::qr_invitation::QrInvitation;
use rdx_session::lan::PairingCode;
use std::fmt;
use std::net::SocketAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use zeroize::Zeroize;

/// How a pairing by address ended. Exactly one is told, once.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanPairingState {
    /// The host took the code and the pairing is saved in the store at
    /// [`PlatformServices::pairing_store_root`]. `target` joins it
    /// ([`ViewerSession::start`](super::ViewerSession::start)), and stays what joins it for
    /// as long as the host keeps that address.
    Paired { target: Target },
    /// The sentence `rdx join` says of the same outcome. A code is never sent again by
    /// itself: another try is another [`LanPairing::begin`], with the code the host shows
    /// then.
    Failed { sentence: String },
    /// [`LanPairing::cancel`] was called before the host answered. What the host did with a
    /// code it had by then is not known: see [`LanPairing::cancel`].
    Cancelled,
}

/// Where a pairing by address reports. Called on the pairing's own thread, never on one the
/// shell may assume is its UI thread; an implementation hands off and returns.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait LanPairingEvents: Send + Sync {
    fn on_lan_pairing(&self, state: LanPairingState);
}

/// Why no pairing was begun. Nothing was sent anywhere, and no event follows.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LanPairingError {
    /// The address is not one a host prints for a pairing: a private IPv4 address of this
    /// network (RFC 1918) with RDX's port, written as `a.b.c.d:port`.
    InvalidAddress,
    /// The code is not one a host shows: eight characters of its alphabet, in either case,
    /// with or without the hyphen after the fourth.
    InvalidCode,
    /// The pairing's thread could not be made.
    Unavailable,
    /// An error of the core itself, a caught panic included.
    Internal,
}

impl fmt::Display for LanPairingError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidAddress => "not the address of a host on this network",
            Self::InvalidCode => "not a host's pairing code",
            Self::Unavailable => "the pairing could not be started",
            Self::Internal => "internal error",
        })
    }
}

impl std::error::Error for LanPairingError {}

/// One pairing with the host at a LAN address, by the code that host shows. It runs on a
/// thread of its own and tells how it ended through [`LanPairingEvents`].
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct LanPairing {
    pairing: lan_pairing::Running,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl LanPairing {
    /// Pairs with the host at `address`, as the host prints it, by `code`, as the host
    /// shows it, and saves the pairing in the store at
    /// [`PlatformServices::pairing_store_root`]. Returns at once: how it ended arrives as
    /// [`LanPairingEvents::on_lan_pairing`]. An address or a code that is not as a host
    /// prints it is refused here, before anything is sent.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn begin(
        address: String,
        mut code: String,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn LanPairingEvents>,
    ) -> Result<Arc<LanPairing>, LanPairingError> {
        let begun = AssertUnwindSafe(|| {
            let parsed = PairingCode::parse(code.as_bytes());
            // Wiped however it reads, and before anything else can fail.
            code.zeroize();
            let route = lan_pairing::address(&address).ok_or(LanPairingError::InvalidAddress)?;
            let code = parsed.map_err(|_| LanPairingError::InvalidCode)?;
            Self::at(route, code, services, events)
        });
        catch_unwind(begun).unwrap_or(Err(LanPairingError::Internal))
    }

    /// Ends the pairing, if the host has not answered yet, and tells it as `Cancelled`; it
    /// waits for nothing. Idempotent. A cancel undoes nothing the host did with a code that
    /// had reached it by then, and neither side learns what that was: the host may have spent
    /// one of the code's tries and kept no pairing, or taken the code, and then the pairing
    /// may be saved here although `Cancelled` was told (a join at the address finds it). An
    /// exchange cut short may leave a pending record in the store, which nothing here
    /// resumes or removes.
    pub fn cancel(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.pairing.cancel()));
    }
}

impl LanPairing {
    /// Pairs with the host a scanned invitation names (`RDX://PAIR/1/`), by the code it
    /// carries, and saves the pairing as [`Self::begin`] does. It is a call for Rust, not for
    /// the bindings: the invitation, which holds the code, never crosses to a shell as text.
    pub fn begin_invited(
        invitation: QrInvitation,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn LanPairingEvents>,
    ) -> Result<Arc<LanPairing>, LanPairingError> {
        let begun = AssertUnwindSafe(move || {
            let route = lan_pairing::invited(&invitation).ok_or(LanPairingError::InvalidAddress)?;
            let code = invitation
                .expose_code(|code| PairingCode::parse(code))
                .map_err(|_| LanPairingError::InvalidCode)?;
            let expected = lan_pairing::Expected {
                host_key: *invitation.host_key(),
                pairing_instance: *invitation.pairing_instance(),
            };
            // The code's text in the invitation is cleared here, before the pairing starts.
            drop(invitation);
            Self::invited_at(route, code, expected, services, events)
        });
        catch_unwind(begun).unwrap_or(Err(LanPairingError::Internal))
    }

    /// [`Self::begin`] with an address and a code that were read.
    pub(crate) fn at(
        route: SocketAddr,
        code: PairingCode,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn LanPairingEvents>,
    ) -> Result<Arc<LanPairing>, LanPairingError> {
        let pairing = lan_pairing::spawn(route, code, None, services, events)?;
        Ok(Arc::new(LanPairing { pairing }))
    }

    /// [`Self::begin_invited`] with a route and a code that were read, and the host the
    /// invitation names.
    pub(crate) fn invited_at(
        route: SocketAddr,
        code: PairingCode,
        expected: lan_pairing::Expected,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn LanPairingEvents>,
    ) -> Result<Arc<LanPairing>, LanPairingError> {
        let pairing = lan_pairing::spawn(route, code, Some(expected), services, events)?;
        Ok(Arc::new(LanPairing { pairing }))
    }
}

/// Whether a pairing ended as a failed connection, as `rdx join` words it: no host proving
/// the key it pinned and answering for the run it named took part, or the exchange was cut
/// off by the network or ran out of time. A phone that began it from a scanned invitation
/// then tries the invitation's Tailscale route, which sends no code. A host that turned the
/// code down and a store of this device's own that could not be used are not. For Rust,
/// beside [`LanPairing::begin_invited`]; not in the bindings.
pub fn is_connection_failure(state: &LanPairingState) -> bool {
    matches!(state, LanPairingState::Failed { sentence } if crate::pairing::is_connection_end(sentence))
}

/// A pairing that nothing holds any more is ended.
impl Drop for LanPairing {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// A host this viewer has an approved pairing with, for a viewer that lists its pairings
/// without asking the hosts, such as the phone's home.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct SavedLanHost {
    /// The id `rdx` lists the pairing under: the first 12 hexadecimal digits of the SHA-256
    /// of the host's key. It names the pairing and proves nothing.
    pub id: String,
    /// What joins it: [`Target::Lan`] at the address the host was last reached at, by this
    /// pairing alone, which stays what joins it for as long as the host keeps that address.
    /// Another computer answering there since is refused, never joined by another pairing.
    pub target: Target,
}

/// Neither the id nor the address.
impl fmt::Debug for SavedLanHost {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("SavedLanHost(..)")
    }
}

/// Why the saved pairings were not listed.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SavedLanHostsError {
    /// The pairing store at [`PlatformServices::pairing_store_root`] could not be opened or
    /// read.
    PairingStore,
    /// An error of the core itself, a caught panic included.
    Internal,
}

impl fmt::Display for SavedLanHostsError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::PairingStore => "the pairing store could not be read",
            Self::Internal => "internal error",
        })
    }
}

impl std::error::Error for SavedLanHostsError {}

/// The hosts this viewer has an approved pairing with in the store at
/// [`PlatformServices::pairing_store_root`], by their ids. It reads the store and asks no
/// host: a host listed here may since have forgotten this viewer, which a join then says. A
/// pairing that was begun and not approved is not listed.
///
/// It waits for the store, as a join does, for a few seconds at most: call it away from a
/// thread that must not wait.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn saved_lan_hosts(
    services: Arc<dyn PlatformServices>,
) -> Result<Vec<SavedLanHost>, SavedLanHostsError> {
    let keyed = saved_lan_hosts_keyed(services)?;
    Ok(keyed.into_iter().map(|keyed| keyed.host).collect())
}

/// A host [`saved_lan_hosts`] lists, with the whole digest of its key: what tells apart two
/// hosts whose ids are the same, which a key made for the purpose can be, since an id is 48
/// bits of the digest. For Rust that must match a host to something else saved of it by its
/// key; not in the bindings.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyedLanHost {
    pub host: SavedLanHost,
    /// The SHA-256 of the host's key, in lowercase hexadecimal, as
    /// `rdx_session::lan::discovery::key_digest` gives it; the id is its first 12 digits.
    pub key_digest: String,
}

/// Neither the host nor the digest.
impl fmt::Debug for KeyedLanHost {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("KeyedLanHost(..)")
    }
}

/// [`saved_lan_hosts`], each with the whole digest of its key ([`KeyedLanHost`]). For Rust,
/// beside it; not in the bindings. It waits for the store as that does.
pub fn saved_lan_hosts_keyed(
    services: Arc<dyn PlatformServices>,
) -> Result<Vec<KeyedLanHost>, SavedLanHostsError> {
    let listed = AssertUnwindSafe(|| lan_pairing::saved(services.as_ref()));
    catch_unwind(listed).unwrap_or(Err(SavedLanHostsError::Internal))
}

/// [`saved_lan_hosts_keyed`], read without the pairing store's outbound role: the same hosts
/// of the same store, each with the same id, target and digest, and the same errors for a
/// store that is refused or does not read. It takes no lock, waits for nobody, and makes and
/// writes nothing, so it answers at once while a viewer of another process holds the role
/// (a LAN session it has open, for one), where [`saved_lan_hosts_keyed`] would wait for it
/// and fail. A store that is not there has no hosts, and is not made. For Rust (the GPUI
/// interface names a saved host to the bridge's typed join by it); not in the bindings, and not
/// on iOS, whose store has no reader that takes no lock. It reads the disk: call it away
/// from a thread that must not block.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub fn saved_lan_hosts_unlocked(
    services: Arc<dyn PlatformServices>,
) -> Result<Vec<KeyedLanHost>, SavedLanHostsError> {
    let listed = AssertUnwindSafe(|| lan_pairing::saved_unlocked(services.as_ref()));
    catch_unwind(listed).unwrap_or(Err(SavedLanHostsError::Internal))
}

/// Forgets this viewer's approved pairing with the host whose key has `key_digest` (as
/// [`KeyedLanHost::key_digest`] gives it), as `rdx devices forget` does on a computer: the
/// pairing is revoked in this viewer's store, and a join by it is no longer made. The host is
/// not told. Returns whether there was such a pairing. For Rust; not in the bindings. It
/// waits for the store as [`saved_lan_hosts`] does.
pub fn forget_saved_lan_host(
    services: Arc<dyn PlatformServices>,
    key_digest: &str,
) -> Result<bool, SavedLanHostsError> {
    let forgotten = AssertUnwindSafe(|| lan_pairing::forget(services.as_ref(), key_digest));
    catch_unwind(forgotten).unwrap_or(Err(SavedLanHostsError::Internal))
}

/// Whether a host this viewer has an approved pairing with answers now, as coarse as a list
/// of the pairings shows it ([`saved_lan_presence`]). Every state but `NotChecked` is the
/// host's own answer to its pairing's authenticated status question, or the lack of one; an
/// announcement on the network decides none of them.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanPresence {
    /// The host answered as the pairing, and can take a session now.
    Available,
    /// The host answered as the pairing, and another viewer has its desktop or is being let
    /// in to it.
    InUse,
    /// The host answered as the pairing, and cannot take a session now: its listener, its
    /// permissions or its desktop are not ready, or its answer is one this viewer does not
    /// know.
    NotReady,
    /// Nothing answered as the pairing at the address it was last joined at, within the time
    /// a check takes: the host is stopped, asleep, on another network or at another address,
    /// or it no longer holds this pairing. Connect says which, where it can.
    Unreachable,
    /// The host was not asked: this viewer's store gave no lease for the question, or more
    /// hosts are saved than one pass asks. Nothing is said of it.
    NotChecked,
}

/// What [`saved_lan_presence`] found of one host, under the id [`saved_lan_hosts`] lists it by.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct SavedLanPresence {
    /// The id [`SavedLanHost::id`] gives the same pairing.
    pub id: String,
    pub presence: LanPresence,
}

/// Not the id.
impl fmt::Debug for SavedLanPresence {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "SavedLanPresence(.., {:?})", self.presence)
    }
}

/// Why no host was asked. Nothing was asked of any host, and nothing in the store changed.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LanPresenceError {
    /// A session joined by a pairing holds the store in this process, or another pass is
    /// running, or another process holds the store, or this process holds as many stores as
    /// it may: the hosts are not asked now. Ask again later; a session's host is the one it
    /// shows.
    Busy,
    /// The pairing store at [`PlatformServices::pairing_store_root`] could not be opened or
    /// read.
    PairingStore,
    /// An error of the core itself, a caught panic included.
    Internal,
}

impl fmt::Display for LanPresenceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Busy => "the pairing store is in use",
            Self::PairingStore => "the pairing store could not be read",
            Self::Internal => "internal error",
        })
    }
}

impl std::error::Error for LanPresenceError {}

/// Whether each host [`saved_lan_hosts`] lists answers now, one entry per host, under the
/// same ids. Each host is asked, as its pairing, the authenticated status question `rdx list`
/// asks of its Paired rows, only at the address it was last joined at: the connection pins
/// the host's key and proves the pairing, so an answer is that host's own. A Bonjour
/// announcement is not looked at, and a listed host that moved to another address reads as
/// not reachable until it is paired again: nothing here or in Connect saves a new address
/// for a pairing.
///
/// It is bounded: the store is waited for 1.5 s at most and its answer 3 s, eight hosts are
/// asked at a time, and each for 2 s at most, so a pass of the most hosts it asks, 32, all
/// silent, is over in about 12 s, and one of a few hosts in under 7 s. One pass runs at a
/// time for a store: a call while another runs answers [`LanPresenceError::Busy`] at once.
/// It asks nothing beside a session joined by a pairing in this process that holds the
/// store when the pass would take its use: it answers [`LanPresenceError::Busy`], after
/// waiting, 1.5 s at most, for a session's join that is still opening the store. A session
/// that begins once a pass has its use is not held up by it: from then on the pass asks no
/// further host (those read as [`LanPresence::NotChecked`]), and the questions it already
/// has out, eight at most, run to their end, 2 s each at most, beside the session. A join
/// that begins while a pass is opening the store waits for that opening, 1.5 s at most.
///
/// It saves nothing and changes no pairing: an answer at the address a pairing was last
/// joined at leaves that address as it is. Nobody is let in anywhere by it. Call it away
/// from a thread that must not wait.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn saved_lan_presence(
    services: Arc<dyn PlatformServices>,
) -> Result<Vec<SavedLanPresence>, LanPresenceError> {
    let asked = AssertUnwindSafe(|| crate::lan_presence::asked(services.as_ref()));
    catch_unwind(asked).unwrap_or(Err(LanPresenceError::Internal))
}

/// A small picture of the main display of a host [`saved_lan_hosts`] lists, as
/// [`saved_lan_thumbnails`] got it, under the id the list gives the host.
#[derive(Clone, PartialEq, Eq)]
pub struct SavedLanThumbnail {
    /// The id [`SavedLanHost::id`] gives the same pairing.
    pub id: String,
    /// The picture's JPEG bytes as the host sent them, at most
    /// [`rdx_session::MAX_THUMBNAIL_BYTES`] and beginning as a JPEG file does. Nothing else of
    /// them was checked: decode them with the platform's own decoder, which may refuse them.
    pub jpeg: Vec<u8>,
}

/// Neither the id nor the picture.
impl fmt::Debug for SavedLanThumbnail {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "SavedLanThumbnail(.., {} bytes)", self.jpeg.len())
    }
}

/// A picture of the main display of each host [`saved_lan_hosts`] lists that sends one, under
/// the same ids, asked as [`saved_lan_presence`] asks for each host's status: as its pairing,
/// only at the address it was last joined at, eight at a time, in a pass of the same store
/// that takes the same turn. So a call while a presence pass or another picture pass runs, or
/// beside a session joined by a pairing, answers [`LanPresenceError::Busy`] as that does, and
/// a viewer runs the two passes one after the other. Each host is asked for 4 s at most, so
/// a pass of a few hosts is over in under 9 s. A host that sends no picture, says nothing or
/// cannot be asked is left out.
///
/// It saves nothing and changes no pairing, not even the address a pairing is joined at.
/// Nobody is let in anywhere by it, and a host answers it with no session of its own. For
/// Rust; not in the bindings. Call it away from a thread that must not wait.
pub fn saved_lan_thumbnails(
    services: Arc<dyn PlatformServices>,
) -> Result<Vec<SavedLanThumbnail>, LanPresenceError> {
    let asked = AssertUnwindSafe(|| crate::lan_presence::thumbnails(services.as_ref()));
    catch_unwind(asked).unwrap_or(Err(LanPresenceError::Internal))
}

/// The grants a host that answered its pairing's status question said it lacks, as
/// [`saved_lan_ungranted`] found them. At least one is true: a host that lacks neither is
/// none. Only the host's word `not_granted` counts; `unknown` and any other is not guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanUngranted {
    pub screen_recording: bool,
    pub accessibility: bool,
}

/// What the host at `route`, which this viewer has an approved pairing with, says of the
/// grants it needs to take a session, asked as the pairing the authenticated status question
/// [`saved_lan_presence`] asks: for a viewer whose join by that pairing found nobody
/// answering, since a macOS host that lacks Screen Recording or Accessibility drops a
/// session's request with nothing said, which reads as no answer. For Rust; not in the
/// bindings.
///
/// Only the pairings last joined at `route` are asked, so an answer saves nothing new. None
/// where the host answered that it lacks neither grant, and wherever no answer
/// came: no store, no pairing there, a host that says nothing within a check's 2 s, or one
/// that is not this viewer's. It may be asked beside a session joined by a pairing, of that
/// session's host, and asks nothing else. It saves nothing and lets nobody in anywhere. It
/// waits for the store as a check does: call it away from a thread that must not wait.
pub fn saved_lan_ungranted(
    services: Arc<dyn PlatformServices>,
    route: SocketAddr,
) -> Option<LanUngranted> {
    let asked = AssertUnwindSafe(|| crate::lan_presence::ungranted(services.as_ref(), route));
    catch_unwind(asked).unwrap_or(None)
}
