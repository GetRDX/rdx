//! The app bridge's join (`app_bridge::join`): `rdx join`'s own path, in its order (the app is
//! possible, the target is found, the app is looked up, installed as needed, launched and
//! handed the session), for a target the app typed rather than text a person did. A join of
//! one application first asks what `rdx stream` asks first (the platform and the plan), then
//! goes the same way with an open that names it; the application admits nobody. A pairing's
//! id is that pairing and nothing else, and a tailnet device is never routed on the LAN, so
//! no step reads a target any other way than its kind says.

use super::{
    app_found, app_possible, failure_kind, join_once, joined_for, lan_address, on_tailscale,
    resolve, this_computer, JoinFront, Joined, SavedHost, Showing, Typed,
};
use rdx_control::app_bridge::{AppId, JoinFailure, JoinTarget};
use rdx_control::client_owner::wire;
use rdx_session::ResolveError;

/// Joins `target` on `display`, or showing `app` alone, for `front` and hands the session to
/// the RDX app, or says why not. Nothing is written but what `front` writes.
pub fn join_typed<F: JoinFront>(
    target: &JoinTarget,
    display: Option<u8>,
    app: Option<&AppId>,
    front: &mut F,
) -> Result<(), JoinFailure> {
    let ended = join_steps(target, display, app, front);
    settled(ended, front)
}

/// What a join that ended as `ended` is said to have ended as. A join whose front ended it
/// was cancelled, whatever its last step then failed with: asking the host why a join failed
/// stops when the front ends it, and the owner's reason is left standing. Where the app may
/// own the session (`Unconfirmed`), that is said instead, and a session handed over stays so.
fn settled<F: JoinFront>(ended: Result<(), JoinFailure>, front: &mut F) -> Result<(), JoinFailure> {
    match ended {
        Err(kind) if kind != JoinFailure::Unconfirmed && front.check().is_err() => {
            Err(JoinFailure::Canceled)
        }
        ended => ended,
    }
}

fn join_steps<F: JoinFront>(
    target: &JoinTarget,
    display: Option<u8>,
    app: Option<&AppId>,
    front: &mut F,
) -> Result<(), JoinFailure> {
    if app.is_some() {
        app_stream_allowed()?;
    }
    app_possible(crate::component::has_app()).map_err(|refused| refused.kind())?;
    let joined = joined_as(target)?;
    front.check().map_err(|error| failure_kind(&error))?;
    let has_app = crate::component::has_app();
    app_found(has_app, crate::component::app_available).map_err(|refused| refused.kind())?;
    let showing = Showing {
        display,
        app: app.map(AppId::as_str),
    };
    join_once(joined, showing, front, &mut std::io::sink()).map_err(|error| failure_kind(&error))
}

/// What `rdx stream` asks before it looks anything up: this account's plan lets it stream one
/// app. May ask the account service, so it blocks.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn app_stream_allowed() -> Result<(), JoinFailure> {
    crate::auth_cmd::plan_tier()
        .map(drop)
        .map_err(app_stream_refusal)
}

/// The kind of a join of one application that `lock` refuses: locked where signing in or a
/// plan is what it lacks, and where this build checks no plan, which no connection or Retry
/// changes; unchecked where the plan could not be checked, which a working connection may fix.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn app_stream_refusal(lock: rdx_account::Lock) -> JoinFailure {
    use rdx_account::Lock;
    match lock {
        Lock::NoService | Lock::SignedOut | Lock::SignInEnded | Lock::NoPlan => {
            JoinFailure::AppStreamLocked
        }
        Lock::Unreachable | Lock::Unchecked => JoinFailure::AppStreamUnchecked,
    }
}

/// `rdx stream` runs on a Mac or a Windows PC only (`rdx_words::stream::MACOS_OR_WINDOWS_ONLY`).
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn app_stream_allowed() -> Result<(), JoinFailure> {
    Err(JoinFailure::AppStreamUnavailable)
}

fn joined_as(target: &JoinTarget) -> Result<Joined, JoinFailure> {
    match target {
        JoinTarget::Pairing { id } => pairing(id.as_str()),
        JoinTarget::Tailscale { device } => tailscale(device.as_str()),
    }
}

/// The saved host the pairing `id` names, at its saved address and pinned to that pairing, as
/// `rdx join <id>` joins it. An id that names no saved pairing is not looked up as a name.
fn pairing(id: &str) -> Result<Joined, JoinFailure> {
    use crate::devices::{host_by_id, needs_pairing_again, HostById};
    let typed = match host_by_id(id) {
        HostById::Address {
            address,
            id,
            handle,
        } => Typed {
            value: address,
            saved: Some(SavedHost { id, handle }),
        },
        HostById::NotSaved => return Err(JoinFailure::NeedsPairing),
        HostById::Refused(sentence) if needs_pairing_again(id, &sentence) => {
            return Err(JoinFailure::NeedsPairing)
        }
        HostById::Refused(_) => return Err(JoinFailure::Other),
    };
    let own = this_computer::lan_addresses();
    let joined =
        joined_for(typed, &own, this_computer::tailscale()).map_err(|_| JoinFailure::Other)?;
    // Only that pairing is joined: a join it is not pinned to is a fault, never made.
    match joined.target {
        wire::Target::Lan { saved: Some(_), .. } => Ok(joined),
        _ => Err(JoinFailure::Other),
    }
}

/// The tailnet device `device` names, as Tailscale resolves it for `rdx join`, this computer
/// refused. A device is never a LAN address (`TailscaleDevice`); were it one, it would not be
/// joined as one.
fn tailscale(device: &str) -> Result<Joined, JoinFailure> {
    if lan_address(device).is_some() {
        return Err(JoinFailure::Other);
    }
    let resolved = resolve(device, this_computer::tailscale())
        .map_err(|_| JoinFailure::Other)?
        .map_err(|error| resolve_failure(&error))?;
    Ok(on_tailscale(device, resolved))
}

/// Why a join fails where Tailscale did not resolve its device.
fn resolve_failure(error: &ResolveError) -> JoinFailure {
    match error {
        ResolveError::NotRunning
        | ResolveError::Authority(_)
        | ResolveError::NotFound
        | ResolveError::WrongTailnet => JoinFailure::Unreachable,
        // The device and this one must both be the owner's own, untagged and unexpired.
        ResolveError::Unauthorized => JoinFailure::NotAllowed,
        ResolveError::ThisComputer
        | ResolveError::InvalidAddress
        | ResolveError::InvalidName
        | ResolveError::InvalidIdentity
        | ResolveError::InvalidEndpoints
        | ResolveError::InvalidStatus
        | ResolveError::Ambiguous => JoinFailure::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    /// A front the app has let go of, or not.
    struct Front {
        is_ended: bool,
    }

    impl JoinFront for Front {
        fn check(&mut self) -> io::Result<()> {
            if self.is_ended {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "ended"));
            }
            Ok(())
        }

        fn begin_code(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::InvalidData.into())
        }

        fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>> {
            Err(io::ErrorKind::InvalidData.into())
        }

        fn end_code(&mut self) {}

        fn launching(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A join of one application that the plan gate refuses says whether the account must
    /// sign in or pick a plan, which a Retry alone does not change (this build checking no
    /// plan among them, since no connection fixes that), or whether the plan could not be
    /// checked at all, which a working connection may fix: an offline account that pays is
    /// never told to buy a plan.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn a_plan_that_could_not_be_checked_is_not_a_plan_that_locks_one_app() {
        use rdx_account::Lock;
        for (lock, kind) in [
            (Lock::NoService, JoinFailure::AppStreamLocked),
            (Lock::SignedOut, JoinFailure::AppStreamLocked),
            (Lock::SignInEnded, JoinFailure::AppStreamLocked),
            (Lock::NoPlan, JoinFailure::AppStreamLocked),
            (Lock::Unreachable, JoinFailure::AppStreamUnchecked),
            (Lock::Unchecked, JoinFailure::AppStreamUnchecked),
        ] {
            assert_eq!(app_stream_refusal(lock), kind, "{lock:?}");
        }
    }

    /// A join the app let go of while its failure was being looked into (asking the host, or
    /// which build it runs, stops then and leaves the owner's reason) was cancelled; one whose
    /// session the app may own says that instead, and a handed-over session stays handed over.
    #[test]
    fn a_join_the_app_let_go_of_was_cancelled_unless_the_app_may_own_it() {
        let cases = [
            (
                true,
                Err(JoinFailure::Unreachable),
                Err(JoinFailure::Canceled),
            ),
            (
                true,
                Err(JoinFailure::NeedsPairing),
                Err(JoinFailure::Canceled),
            ),
            (
                true,
                Err(JoinFailure::Unconfirmed),
                Err(JoinFailure::Unconfirmed),
            ),
            (true, Ok(()), Ok(())),
            (
                false,
                Err(JoinFailure::Unreachable),
                Err(JoinFailure::Unreachable),
            ),
            (
                false,
                Err(JoinFailure::Unconfirmed),
                Err(JoinFailure::Unconfirmed),
            ),
        ];
        for (is_ended, ended, said) in cases {
            let mut front = Front { is_ended };
            assert_eq!(settled(ended, &mut front), said, "{is_ended} {ended:?}");
        }
    }
}
