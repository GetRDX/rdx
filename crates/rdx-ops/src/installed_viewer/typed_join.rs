//! The app bridge's join (`app_bridge::join`): `rdx join`'s own path, in its order (the app is
//! possible, the target is found, the app is looked up, installed as needed, launched and
//! handed the session), for a target the app typed rather than text a person did. A join of
//! one application first asks what `rdx stream` asks first (the platform and the plan), then
//! goes the same way with an open that names it; the application admits nobody. A pairing's
//! id is that pairing and nothing else, and a tailnet device is never routed on the LAN, so
//! no step reads a target any other way than its kind says.

use super::{
    app_found, app_possible, failure_detail, join_once, joined_for, lan_address, on_tailscale,
    resolve, this_computer, JoinFailureDetail, JoinFront, Joined, SavedHost, Showing,
    TailscaleFailureKind, Typed,
};
use crate::discovery::NoProgram;
use crate::local_facts::Cause;
use rdx_control::app_bridge::{AppId, JoinFailure, JoinTarget};
use rdx_control::client_owner::wire;
use rdx_session::ResolveError;

pub fn join_typed<F: JoinFront>(
    target: &JoinTarget,
    display: Option<u8>,
    app: Option<&AppId>,
    front: &mut F,
) -> Result<(), JoinFailure> {
    join_typed_detailed(target, display, app, front).map_err(|detail| detail.kind)
}

pub fn join_typed_detailed<F: JoinFront>(
    target: &JoinTarget,
    display: Option<u8>,
    app: Option<&AppId>,
    front: &mut F,
) -> Result<(), JoinFailureDetail> {
    let ended = join_steps(target, display, app, front);
    settled_detail(ended, front)
}

#[cfg(test)]
fn settled<F: JoinFront>(ended: Result<(), JoinFailure>, front: &mut F) -> Result<(), JoinFailure> {
    settled_detail(ended.map_err(JoinFailureDetail::plain), front).map_err(|detail| detail.kind)
}

fn settled_detail<F: JoinFront>(
    ended: Result<(), JoinFailureDetail>,
    front: &mut F,
) -> Result<(), JoinFailureDetail> {
    match ended {
        Err(detail) if detail.kind != JoinFailure::Unconfirmed && front.check().is_err() => {
            Err(JoinFailureDetail::plain(JoinFailure::Canceled))
        }
        ended => ended,
    }
}

fn join_steps<F: JoinFront>(
    target: &JoinTarget,
    display: Option<u8>,
    app: Option<&AppId>,
    front: &mut F,
) -> Result<(), JoinFailureDetail> {
    if app.is_some() {
        app_stream_allowed().map_err(JoinFailureDetail::plain)?;
    }
    app_possible(crate::component::has_app())
        .map_err(|refused| JoinFailureDetail::plain(refused.kind()))?;
    let joined = joined_as(target)?;
    front.check().map_err(|error| failure_detail(&error))?;
    let has_app = crate::component::has_app();
    app_found(has_app, crate::component::app_available)
        .map_err(|refused| JoinFailureDetail::plain(refused.kind()))?;
    let showing = Showing {
        display,
        app: app.map(AppId::as_str),
    };
    join_once(joined, showing, front, &mut std::io::sink()).map_err(|error| failure_detail(&error))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn app_stream_allowed() -> Result<(), JoinFailure> {
    crate::auth_cmd::plan_tier()
        .map(drop)
        .map_err(app_stream_refusal)
}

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

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn app_stream_allowed() -> Result<(), JoinFailure> {
    Err(JoinFailure::AppStreamUnavailable)
}

fn joined_as(target: &JoinTarget) -> Result<Joined, JoinFailureDetail> {
    match target {
        JoinTarget::Pairing { id } => pairing(id.as_str()).map_err(JoinFailureDetail::plain),
        JoinTarget::Tailscale { device } => tailscale(device.as_str()),
    }
}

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
    match joined.target {
        wire::Target::Lan { saved: Some(_), .. } => Ok(joined),
        _ => Err(JoinFailure::Other),
    }
}

fn tailscale(device: &str) -> Result<Joined, JoinFailureDetail> {
    if lan_address(device).is_some() {
        return Err(JoinFailureDetail::plain(JoinFailure::Other));
    }
    let resolved = resolve(device, this_computer::tailscale())
        .map_err(|_| JoinFailureDetail::plain(JoinFailure::Other))?
        .map_err(|error| {
            let no_program = crate::discovery::tailscale().err();
            let causes = if no_program.is_none() {
                crate::local_facts::read_causes()
            } else {
                Vec::new()
            };
            resolve_detail(&error, &causes, no_program.as_ref())
        })?;
    Ok(on_tailscale(device, resolved))
}

fn resolve_detail(
    error: &ResolveError,
    causes: &[Cause],
    no_program: Option<&NoProgram>,
) -> JoinFailureDetail {
    let first_cause = causes
        .first()
        .copied()
        .map(TailscaleFailureKind::from_cause);
    match error {
        ResolveError::NotRunning => JoinFailureDetail::tailscale(
            JoinFailure::Unreachable,
            first_cause.unwrap_or(TailscaleFailureKind::NotRunning),
        ),
        ResolveError::Authority(_) => {
            let ts = match no_program {
                Some(NoProgram::NotFound) => TailscaleFailureKind::NotInstalled,
                Some(NoProgram::Refused(_) | NoProgram::Endpoint(_)) => {
                    TailscaleFailureKind::Refused
                }
                None => first_cause.unwrap_or(TailscaleFailureKind::Unavailable),
            };
            JoinFailureDetail::tailscale(JoinFailure::Unreachable, ts)
        }
        ResolveError::NotFound => {
            JoinFailureDetail::tailscale(JoinFailure::Unreachable, TailscaleFailureKind::NotFound)
        }
        ResolveError::WrongTailnet => JoinFailureDetail::tailscale(
            JoinFailure::Unreachable,
            TailscaleFailureKind::WrongTailnet,
        ),
        ResolveError::Unauthorized => JoinFailureDetail::tailscale(
            JoinFailure::NotAllowed,
            first_cause.unwrap_or(TailscaleFailureKind::Unauthorized),
        ),
        ResolveError::ThisComputer => {
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::ThisComputer)
        }
        ResolveError::Ambiguous => {
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::Ambiguous)
        }
        ResolveError::InvalidAddress
        | ResolveError::InvalidName
        | ResolveError::InvalidIdentity
        | ResolveError::InvalidEndpoints
        | ResolveError::InvalidStatus => {
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::Unavailable)
        }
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

    #[test]
    fn resolve_detail_preserves_tailscale_failure_causes() {
        assert_eq!(
            resolve_detail(
                &ResolveError::Authority(rdx_session::Error::DaemonUnavailable),
                &[],
                Some(&NoProgram::NotFound)
            ),
            JoinFailureDetail::tailscale(
                JoinFailure::Unreachable,
                TailscaleFailureKind::NotInstalled
            )
        );
        assert_eq!(
            resolve_detail(
                &ResolveError::Authority(rdx_session::Error::DaemonUnavailable),
                &[],
                Some(&NoProgram::Refused("refused".to_owned()))
            ),
            JoinFailureDetail::tailscale(JoinFailure::Unreachable, TailscaleFailureKind::Refused)
        );
        assert_eq!(
            resolve_detail(&ResolveError::NotRunning, &[Cause::SignedOut], None),
            JoinFailureDetail::tailscale(JoinFailure::Unreachable, TailscaleFailureKind::SignedOut)
        );
        assert_eq!(
            resolve_detail(&ResolveError::Unauthorized, &[Cause::Shared], None),
            JoinFailureDetail::tailscale(JoinFailure::NotAllowed, TailscaleFailureKind::Shared)
        );
        assert_eq!(
            resolve_detail(&ResolveError::WrongTailnet, &[], None),
            JoinFailureDetail::tailscale(
                JoinFailure::Unreachable,
                TailscaleFailureKind::WrongTailnet
            )
        );
        assert_eq!(
            resolve_detail(&ResolveError::ThisComputer, &[], None),
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::ThisComputer)
        );
        assert_eq!(
            resolve_detail(&ResolveError::Ambiguous, &[], None),
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::Ambiguous)
        );
    }
}
