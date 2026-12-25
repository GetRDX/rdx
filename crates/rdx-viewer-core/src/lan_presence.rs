//! Whether each host with an approved LAN pairing answers now (`facade::saved_lan_presence`),
//! for a viewer that lists its pairings without the home window's directory, such as the
//! phone's.
//!
//! Each host is asked the status question of the directory's checks (`pairing::ask_all`), as
//! its pairing, at the address the pairing was last joined at and nowhere else: the
//! connection pins the host's key and proves the pairing's receipt, so an answer is the paired
//! host's own and nothing on the network makes one. An answer at that address saves the
//! address it already has, which writes nothing; no announced address is asked, so none is
//! saved. Nobody is let in anywhere from here, and nothing is paired, saved or forgotten.
//!
//! A pass asks the same hosts the same way for a small picture of each one's main display
//! (`facade::saved_lan_thumbnails`), as a pass of its own: it takes the same turn and the
//! same use of the store, and asks each host for 4 s at most, since a picture is larger than
//! a status. Unlike a status answer, a picture saves nothing at all.
//!
//! The same question names the grants one host says it lacks (`facade::saved_lan_ungranted`),
//! for a viewer whose join by its pairing nobody answered: a macOS host without Screen
//! Recording or Accessibility drops a session's request with nothing said.
//!
//! One pass runs at a time for a store (`PairingStore::presence_turn`): a call beside a
//! running one is busy at once. A pass is not begun beside a session joined by a pairing in
//! this process: its use of the store is refused where a session's is counted
//! (`PairingStore::take_unless_session`), under the lock that counts it, and the call is
//! busy. Where the session's join is still opening the store, the pass waits for that
//! opening, 1.5 s at most, and is then busy; where the pass is opening it, the session's join
//! waits for the pass's opening. A session that begins once a pass has its use is not held
//! up by it: the pass asks no further host from then on (those read as not checked), and the
//! questions it already has out, eight at most, run to their end, 2 s each at most, beside
//! the session.

use crate::facade::{
    LanPresence, LanPresenceError, LanUngranted, PlatformServices, SavedLanPresence,
    SavedLanThumbnail,
};
use crate::lan_pairing::host_id;
use crate::pairing::{
    self, Answer, Asking, Found, Outcome, CHECK_OPENS_WITHIN, CHECK_WITHIN, MAX_HOSTS,
    STORE_ANSWERS_WITHIN,
};
use crate::store::pairing_store;
use rdx_session::lan::{
    ExperimentalLanHelper, PendingHandle, SavedPairing, SavedPairingState, StoreError,
};
use rdx_session::{HostStatus, ThumbnailAnswer};
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// A host's word in its status answer for a grant it lacks.
const NOT_GRANTED: &str = "not_granted";
/// How long a pass of pictures asks each host: twice a status check, since the answer is up to
/// 96 KiB where a status is a few hundred bytes.
const THUMBNAIL_WITHIN: Duration = Duration::from_secs(4);

/// The hosts at the shell's store, each with what its check found, on a runtime of this
/// call's own.
pub(crate) fn asked(
    services: &dyn PlatformServices,
) -> Result<Vec<SavedLanPresence>, LanPresenceError> {
    on_a_runtime(services, ask)
}

/// The pictures of the hosts at the shell's store that sent one, on a runtime of this call's
/// own.
pub(crate) fn thumbnails(
    services: &dyn PlatformServices,
) -> Result<Vec<SavedLanThumbnail>, LanPresenceError> {
    on_a_runtime(services, ask_thumbnails)
}

/// What `pass` gives of the store at the shell's root, on a runtime of this call's own.
fn on_a_runtime<T, P, F>(services: &dyn PlatformServices, pass: P) -> Result<T, LanPresenceError>
where
    P: FnOnce(PathBuf) -> F,
    F: Future<Output = Result<T, LanPresenceError>>,
{
    let root = PathBuf::from(services.pairing_store_root());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| LanPresenceError::Internal)?;
    runtime.block_on(pass(root))
}

async fn ask(root: PathBuf) -> Result<Vec<SavedLanPresence>, LanPresenceError> {
    let question = |helper: Arc<ExperimentalLanHelper>, handle, route, until| async move {
        pairing::answer(helper.query_status(handle, route, until).await)
    };
    let asked = each_approved(root, CHECK_WITHIN, question).await?;
    let mut hosts: Vec<SavedLanPresence> = asked
        .iter()
        .map(|(pairing, outcome)| SavedLanPresence {
            id: host_id(pairing.peer_key()),
            presence: presence(outcome),
        })
        .collect();
    hosts.sort_by(|one, other| one.id.cmp(&other.id));
    Ok(hosts)
}

/// The pictures of the hosts a pass asks, under each host's id, of those that sent one.
async fn ask_thumbnails(root: PathBuf) -> Result<Vec<SavedLanThumbnail>, LanPresenceError> {
    let question = |helper: Arc<ExperimentalLanHelper>, handle, route, until| async move {
        picture(helper.query_thumbnail(handle, route, until).await)
    };
    let asked = each_approved(root, THUMBNAIL_WITHIN, question).await?;
    let mut pictures: Vec<SavedLanThumbnail> = asked
        .into_iter()
        .filter_map(|(pairing, outcome)| match outcome {
            Some(Found::Answered(_, jpeg)) => Some(SavedLanThumbnail {
                id: host_id(pairing.peer_key()),
                jpeg,
            }),
            _ => None,
        })
        .collect();
    pictures.sort_by(|one, other| one.id.cmp(&other.id));
    Ok(pictures)
}

/// What a host's answer to a pairing's thumbnail request is to a pass: a host that sends no
/// picture is as silent as one that does not answer.
fn picture(asked: Result<ThumbnailAnswer, rdx_session::Error>) -> Answer<Vec<u8>> {
    match asked {
        Ok(ThumbnailAnswer::Picture(jpeg)) => Answer::Answered(jpeg),
        Ok(ThumbnailAnswer::Unsupported) => Answer::Silent,
        // The store's word for no lease (`lan/session.rs`, `store`): the host was not asked.
        Err(rdx_session::Error::Busy) => Answer::Refused,
        Err(_) => Answer::Silent,
    }
}

/// Every approved pairing at the store at `root`, each with what `question` came to of its
/// host, asked as a pass asks ([`pairing::ask_all_within`], `within` each), in one pass's turn
/// and only where no session joined by a pairing holds the store.
async fn each_approved<T, Q, A>(
    root: PathBuf,
    within: Duration,
    question: Q,
) -> Result<Vec<(SavedPairing, Outcome<T>)>, LanPresenceError>
where
    T: Send + 'static,
    Q: Fn(Arc<ExperimentalLanHelper>, PendingHandle, SocketAddr, Instant) -> A
        + Send
        + Sync
        + 'static,
    A: Future<Output = Answer<T>> + Send + 'static,
{
    let store = pairing_store(root);
    let Some(turn) = store.presence_turn() else {
        return Err(LanPresenceError::Busy);
    };
    // The use is held until every question is over, so the role is not let go of under them.
    let held = store
        .take_unless_session(CHECK_OPENS_WITHIN)
        .await
        .map_err(unopened)?;
    let helper = held.helper().clone();
    let saved = helper
        .saved_pairings(Instant::now() + STORE_ANSWERS_WITHIN)
        .await
        .map_err(|_| LanPresenceError::PairingStore)?;
    let mut approved: Vec<SavedPairing> = saved
        .into_iter()
        .filter(|pairing| pairing.state() == SavedPairingState::Approved)
        .collect();
    // Which pairings are asked, where more are saved than a pass asks, does not depend on
    // the store's order.
    approved.sort_by_key(|pairing| *pairing.handle().bytes());
    let count = approved.len().min(MAX_HOSTS);
    let asking = approved[..count].iter().map(|pairing| Asking {
        saved: pairing.route_hint(),
        announced: Vec::new(),
    });
    let handles: Vec<_> = approved[..count].iter().map(SavedPairing::handle).collect();
    let question = Arc::new(question);
    let asked = move |index: usize, route: SocketAddr, until: Instant| {
        let (store, helper, handle) = (store.clone(), helper.clone(), handles[index]);
        let question = question.clone();
        async move {
            // A session that began under this pass has its host to itself from here on.
            if store.has_session() {
                return Answer::Refused;
            }
            question(helper, handle, route, until).await
        }
    };
    let mut outcomes = pairing::ask_all_within(asking.collect(), within, asked).await;
    outcomes.resize_with(approved.len(), || None);
    drop((held, turn));
    Ok(approved.into_iter().zip(outcomes).collect())
}

/// The grants the host at `route` says it lacks, on a runtime of this call's own
/// ([`crate::facade::saved_lan_ungranted`]).
pub(crate) fn ungranted(
    services: &dyn PlatformServices,
    route: SocketAddr,
) -> Option<LanUngranted> {
    let root = PathBuf::from(services.pairing_store_root());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(ask_grants(root, route))
}

/// Asks the host at `route` as each approved pairing last joined there in turn, until one is
/// the host's: a pairing of another host is told apart at once, and any other end is no
/// answer. Only those pairings are asked, so an answer saves the address a pairing already
/// has, which writes nothing. The use is a check's, not a presence pass's: it is taken beside
/// a session too, whose host the question is asked of.
async fn ask_grants(root: PathBuf, route: SocketAddr) -> Option<LanUngranted> {
    let held = pairing_store(root).take(CHECK_OPENS_WITHIN).await.ok()?;
    let helper = held.helper();
    let saved = helper
        .saved_pairings(Instant::now() + STORE_ANSWERS_WITHIN)
        .await
        .ok()?;
    let at_route = saved.into_iter().filter(|pairing| {
        pairing.state() == SavedPairingState::Approved && pairing.route_hint() == route
    });
    for pairing in at_route {
        let until = Instant::now() + CHECK_WITHIN;
        match helper.query_status(pairing.handle(), route, until).await {
            Ok(observed) => return ungranted_of(observed.status()),
            Err(rdx_session::Error::TargetMismatch) => {}
            Err(_) => return None,
        }
    }
    None
}

/// The grants `status` says the host lacks; None where it lacks neither.
fn ungranted_of(status: &HostStatus) -> Option<LanUngranted> {
    let ungranted = LanUngranted {
        screen_recording: status.screen_capture == NOT_GRANTED,
        accessibility: status.accessibility == NOT_GRANTED,
    };
    (ungranted.screen_recording || ungranted.accessibility).then_some(ungranted)
}

/// Why the store gave no use: one that a session in this process holds, that somebody else
/// holds, or that this process holds as many of as it may, is busy; any other failure is
/// the store's.
fn unopened(error: StoreError) -> LanPresenceError {
    match error {
        StoreError::Timeout | StoreError::Busy => LanPresenceError::Busy,
        _ => LanPresenceError::PairingStore,
    }
}

/// What one host's check came to, for the list.
fn presence(outcome: &Outcome) -> LanPresence {
    match outcome {
        Some(Found::Answered(_, observed)) => of_status(&observed.snapshot),
        Some(Found::Silent) => LanPresence::Unreachable,
        None => LanPresence::NotChecked,
    }
}

/// What a host's answer says of it, in the order the desktop's list reads one
/// (`rdx_devices::discovery`, `classify`): a listener that is not listening, a failed desktop
/// or a session that is still being cleaned up is not ready whatever else it says; then
/// another viewer that has the desktop is in use; then a host that lacks a permission is not
/// ready, even while a viewer is being let in; then one that is letting a viewer in is in
/// use; then a host is available only as admission counts one (`HostStatus::available`).
fn of_status(status: &HostStatus) -> LanPresence {
    let is_settled = status.listener == "listening"
        && status.desktop != "operation_failed"
        && !matches!(status.occupancy.as_str(), "draining" | "cleanup_uncertain");
    let lacks_permission =
        status.screen_capture == NOT_GRANTED || status.accessibility == NOT_GRANTED;
    if !is_settled {
        LanPresence::NotReady
    } else if status.occupancy == "in_use" {
        LanPresence::InUse
    } else if lacks_permission {
        LanPresence::NotReady
    } else if status.occupancy == "admitting" {
        LanPresence::InUse
    } else if status.available() {
        LanPresence::Available
    } else {
        LanPresence::NotReady
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> HostStatus {
        HostStatus {
            availability: Default::default(),
            listener: "listening".into(),
            screen_capture: "verified".into(),
            accessibility: "verified".into(),
            desktop: "preflight_verified".into(),
            occupancy: "vacant".into(),
        }
    }

    /// A host reads as available only where admission would count it so, and as in use only
    /// while it is otherwise settled: a host whose listener stops, whose desktop failed or
    /// whose session is still being cleaned up is not ready, whatever its occupancy says, as
    /// is one that lacks a permission or answers with a word this viewer does not know. A
    /// missing permission outranks a viewer being let in, and another viewer's desktop
    /// outranks a missing permission, as on the desktop's list.
    #[test]
    fn a_host_reads_as_available_only_where_it_can_take_a_session() {
        let with = |fields: &[(&str, &str)]| {
            let mut status = ready();
            for (field, value) in fields {
                let slot = match *field {
                    "listener" => &mut status.listener,
                    "screen_capture" => &mut status.screen_capture,
                    "accessibility" => &mut status.accessibility,
                    "desktop" => &mut status.desktop,
                    _ => &mut status.occupancy,
                };
                *slot = (*value).into();
            }
            status
        };
        let in_use = ("occupancy", "in_use");
        let admitting = ("occupancy", "admitting");
        let no_capture = ("screen_capture", "not_granted");
        let no_access = ("accessibility", "not_granted");
        let stopping = ("listener", "stopping");
        let failed = ("desktop", "operation_failed");
        let cases = [
            (ready(), LanPresence::Available),
            (with(&[in_use]), LanPresence::InUse),
            (with(&[admitting]), LanPresence::InUse),
            (with(&[("occupancy", "draining")]), LanPresence::NotReady),
            (with(&[("occupancy", "invented")]), LanPresence::NotReady),
            (with(&[no_capture]), LanPresence::NotReady),
            (with(&[no_access]), LanPresence::NotReady),
            (with(&[admitting, no_capture]), LanPresence::NotReady),
            (with(&[admitting, no_access]), LanPresence::NotReady),
            (with(&[in_use, no_capture]), LanPresence::InUse),
            (with(&[failed]), LanPresence::NotReady),
            // What a host that serves no `direct` session says.
            (with(&[("desktop", "not_served")]), LanPresence::NotReady),
            (with(&[in_use, stopping]), LanPresence::NotReady),
        ];
        for (status, expected) in cases {
            assert_eq!(of_status(&status), expected, "{status:?}");
        }
    }

    /// Only the host's word `not_granted` names a grant as lacking, each on its own: a host
    /// that lacks neither, or answers `unknown`, names none, so a viewer keeps its own words
    /// for a join nobody answered.
    #[test]
    fn only_not_granted_names_a_grant_as_lacking() {
        let with = |screen: &str, access: &str| HostStatus {
            screen_capture: screen.into(),
            accessibility: access.into(),
            ..ready()
        };
        let lacking = |screen_recording, accessibility| {
            Some(LanUngranted {
                screen_recording,
                accessibility,
            })
        };
        let cases = [
            (ready(), None),
            (with("unknown", "unknown"), None),
            (with(NOT_GRANTED, "verified"), lacking(true, false)),
            (with("verified", NOT_GRANTED), lacking(false, true)),
            (with(NOT_GRANTED, NOT_GRANTED), lacking(true, true)),
        ];
        for (status, expected) in cases {
            assert_eq!(ungranted_of(&status), expected, "{status:?}");
        }
    }
}
