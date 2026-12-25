//! Who may ask a Mac's host for a guest link (owner decision, 2026-10-21; extended for in-process
//! `RDX Interface` ops): only the `rdx` command-line tool or `RDX Interface` helper app of the
//! host's own channel, signed by a certificate Apple issued to this host's own team. The asker's
//! code is named by its control connection's audit token and checked against
//! `code_signing::guest_asker_requirement`, with the team read from the host's own signature each
//! time. A host that cannot read its own team (one signed ad hoc has none), and an asker whose
//! code cannot be checked, are refused: there is no exception for an unsigned host, CLI, or app,
//! so a build of the source (`cargo run`) asks for no guest link.
//!
//! The check runs before the request reaches the guest-link host, so a refused asker's plan
//! is never read and its connection gets nothing but the refusal. It runs on a thread of its
//! own for each request, never on the main thread or on the control connection's thread: the
//! host's stop joins its connection threads, and a Security framework call that never
//! returned would hold the stop with it. Nothing waits for a check thread; one still in a
//! check when the host exits ends with the process. At most [`MOST_CHECKS`] run at once, and an
//! asker past them is told the host could not take the request now.

use std::{
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
};

use rdx_control::{
    code_signing,
    guest::{GuestLinkRequest, GuestOpenRefusal},
};

use crate::lifecycle_log::log_lifecycle;

/// Checks of askers' code under way at once, as many as the control connections a host takes.
const MOST_CHECKS: usize = 4;

/// Why an asker was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// The host could not read a Team ID of its own.
    HostTeam,
    /// The asker's code is validly signed, and not as the requirement says.
    NotCli,
    /// The asker's code could not be checked: unsigned, invalid, gone, or not answered.
    Unchecked,
}

impl Refused {
    fn refusal(self) -> GuestOpenRefusal {
        match self {
            Self::HostTeam => GuestOpenRefusal::NoHostTeam,
            Self::NotCli => GuestOpenRefusal::NotRdxCli,
            Self::Unchecked => GuestOpenRefusal::AskerUnchecked,
        }
    }

    /// The host's one log line for it: fixed words, nothing of the asker's path or name.
    fn line(self) -> &'static str {
        match self {
            Self::HostTeam => "guest_link asker=refused host_team=unreadable",
            Self::NotCli => "guest_link asker=refused code=not_cli",
            Self::Unchecked => "guest_link asker=refused code=unchecked",
        }
    }
}

/// The requirement an asker's code must meet, from what reading the host's own team gave.
fn requirement(team: io::Result<Option<String>>) -> Result<String, Refused> {
    team.ok()
        .flatten()
        .and_then(|team| code_signing::guest_asker_requirement(rdx_control::CHANNEL, &team).ok())
        .ok_or(Refused::HostTeam)
}

/// What the check of the asker's code against that requirement says of it.
fn verdict(met: io::Result<bool>) -> Result<(), Refused> {
    match met {
        Ok(true) => Ok(()),
        Ok(false) => Err(Refused::NotCli),
        Err(_) => Err(Refused::Unchecked),
    }
}

fn judge(request: &GuestLinkRequest) -> Result<(), Refused> {
    let requirement = requirement(code_signing::own_team())?;
    verdict(
        request
            .asker_token()
            .and_then(|token| code_signing::peer_meets(&token, &requirement)),
    )
}

/// Hands `request` to `deliver` if its asker passed the check; a refused asker is answered
/// here, and the host says so in one line.
fn answer(request: GuestLinkRequest, deliver: &(impl Fn(GuestLinkRequest) + ?Sized)) {
    match judge(&request) {
        Ok(()) => deliver(request),
        Err(refused) => {
            log_lifecycle(refused.line());
            let _ = request.refuse(refused.refusal());
        }
    }
}

/// One of the [`MOST_CHECKS`] places for a check, given back when it drops.
struct Place(Arc<AtomicUsize>);

impl Place {
    fn take(running: &Arc<AtomicUsize>) -> Option<Self> {
        // Taken first and given back past the limit, so two askers never both take the last.
        let place = Self(Arc::clone(running));
        (running.fetch_add(1, Ordering::AcqRel) < MOST_CHECKS).then_some(place)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `deliver`, reached only by a request whose asker passed the check, made on a thread of
/// the request's own; this returns without waiting for it. A request past [`MOST_CHECKS`] is
/// refused as one the host could not take now, and one whose thread could not be started is
/// dropped, which closes its connection unanswered: neither reaches `deliver`.
pub(super) fn checked(
    deliver: impl Fn(GuestLinkRequest) + Send + Sync + 'static,
) -> impl Fn(GuestLinkRequest) + Send + Sync + 'static {
    let deliver = Arc::new(deliver);
    let running = Arc::new(AtomicUsize::new(0));
    move |request| {
        let Some(place) = Place::take(&running) else {
            log_lifecycle("guest_link asker=refused checks=busy");
            let _ = request.refuse(GuestOpenRefusal::Unavailable);
            return;
        };
        let deliver = Arc::clone(&deliver);
        let started = thread::Builder::new()
            .name("rdx-guest-asker".into())
            .spawn(move || {
                let _place = place;
                answer(request, &*deliver);
            });
        if started.is_err() {
            log_lifecycle("guest_link asker=refused thread=unavailable");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::guest::{GuestLine, GuestLinkClient, GuestOpen};
    use std::{
        os::unix::net::UnixStream,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::Duration,
    };

    /// No Team ID of the host's own, read or not, admits anybody; a Team ID gives a
    /// requirement for this channel's `rdx` CLI or `RDX Interface` helper app. Only code that
    /// meets it is let through: code that does not is refused as not an authorized RDX asker,
    /// code that could not be checked as unchecked, and a host with no team of its own says that
    /// instead.
    #[test]
    fn only_an_asker_that_meets_the_hosts_own_team_is_let_through() {
        for team in [
            Err(io::Error::other("unreadable")),
            Ok(None),
            Ok(Some("not a team".to_owned())),
        ] {
            assert_eq!(requirement(team), Err(Refused::HostTeam));
        }
        assert_eq!(
            requirement(Ok(Some("ABCDE12345".to_owned()))),
            Ok(
                code_signing::guest_asker_requirement(rdx_control::CHANNEL, "ABCDE12345")
                    .expect("guest asker requirement")
            )
        );
        assert_eq!(verdict(Ok(true)), Ok(()));
        assert_eq!(verdict(Ok(false)), Err(Refused::NotCli));
        assert_eq!(
            verdict(Err(io::Error::other("gone"))),
            Err(Refused::Unchecked)
        );
        assert_eq!(Refused::HostTeam.refusal(), GuestOpenRefusal::NoHostTeam);
        assert_eq!(Refused::NotCli.refusal(), GuestOpenRefusal::NotRdxCli);
        assert_eq!(
            Refused::Unchecked.refusal(),
            GuestOpenRefusal::AskerUnchecked
        );
    }

    /// A host signed ad hoc, as this test binary is, has no team of its own: a request is
    /// answered with that refusal and never reaches the guest-link host.
    #[test]
    fn a_host_without_a_team_refuses_before_the_request_reaches_its_guest_links() {
        let (asker, host) = UnixStream::pair().unwrap();
        for stream in [&asker, &host] {
            rdx_control::socket_timeout(stream, Duration::from_secs(5)).unwrap();
        }
        let plan = [0u8; 106];
        let open = GuestOpen {
            splice: "wss://splice.example.test",
            page: "https://guest.example.test",
            plan: &plan,
            seconds: 60,
            input: false,
            audio: false,
            mic: false,
            billing: None,
        };
        let mut client = GuestLinkClient::open(asker, &open).unwrap();
        let reached = Arc::new(AtomicBool::new(false));
        let delivered = Arc::clone(&reached);
        let deliver = checked(move |_| delivered.store(true, Ordering::SeqCst));
        deliver(GuestLinkRequest::read(host).unwrap());
        assert!(matches!(
            client.next(Duration::from_secs(5)).unwrap(),
            Some(GuestLine::Refused(GuestOpenRefusal::NoHostTeam))
        ));
        assert!(!reached.load(Ordering::SeqCst));
    }
}
