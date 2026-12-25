//! A host that does not allow this device, as the joining side learns of it and says it.
//!
//! A host over Tailscale lets in only the devices its owner allowed (`rdx_session::access`),
//! and tells a device it refuses that it did. A status check or a connection of this process's
//! own then ends as `rdx_session::Error::NotPermitted`. A join goes through the installed
//! viewer, whose owner reports only a code and has none for a refusal: a viewer from before
//! the access rule reports a failed connection, and this build's a failed authentication.
//! So when a join to a Tailscale host ends with one of the two, the host is asked for its
//! status once from here, and its answer decides the words. Nothing here asks a host on this
//! network: a pairing admits there, and no host refuses that way.
use rdx_control::client_owner::wire::ErrorCode;
use rdx_control::ViewerOutcome;
use rdx_session::{Error as SessionError, HostStatus, PublicAddress, PublicTarget, Session};
use std::net::SocketAddr;
use std::time::Duration;

/// What a person is told wherever a refusal is reported.
pub use rdx_words::NOT_ALLOWED;

/// Longest wait for the host's answer, as for every status check of one host.
pub const WAIT: Duration = Duration::from_secs(5);
/// The word a host's status gives for a grant it was refused.
const NOT_GRANTED: &str = "not_granted";
/// How often a blocking wait looks whether it should go on.
const POLL: Duration = Duration::from_millis(50);

/// Whether `code` is one the viewer owner gives when a host refuses this device. It gives
/// both for much else, so the code alone says nothing.
pub fn may_be_refusal(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::ConnectionFailed | ErrorCode::AuthenticationFailed
    )
}

/// Whether an attempt that the viewer owner ended as `outcome` may have ended by a refusal.
/// A refused attempt ends as fatal, or from a viewer from before the access rule as a lost
/// connection. Much else ends as either, so the outcome alone says nothing.
pub fn may_end_as(outcome: ViewerOutcome) -> bool {
    matches!(
        outcome,
        ViewerOutcome::Fatal | ViewerOutcome::ConnectionLost
    )
}

/// The words for a status check of this process's own that ended in `error`, when the host
/// refused this device. None for every other error, which keeps the words it had. The
/// commands that make such a check are `rdx host status <target>` and the terminal interface.
pub fn words(error: SessionError) -> Option<&'static str> {
    (error == SessionError::NotPermitted).then_some(NOT_ALLOWED)
}

/// The Tailscale host that answered at `address` as `node`, as a status check is sent to it.
pub fn host(address: SocketAddr, node: &str) -> Option<PublicTarget> {
    let address = PublicAddress::try_from(address).ok()?;
    PublicTarget::selected(vec![address], node.to_owned()).ok()
}

/// The grants a host's status answer reports as `not_granted`. Only that word counts:
/// `unknown` and every other is not guessed at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ungranted {
    screen_recording: bool,
    accessibility: bool,
}

impl Ungranted {
    fn of(status: &HostStatus) -> Self {
        Self {
            screen_recording: status.screen_capture == NOT_GRANTED,
            accessibility: status.accessibility == NOT_GRANTED,
        }
    }
}

/// What one status check of a host found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// The host answered, and said which grants it lacks.
    Answered(Ungranted),
    /// The check ended in this error. `NotPermitted` is the host's refusal.
    Failed(SessionError),
    /// Nothing within `WAIT`, or the wait was ended before it.
    Nothing,
}

impl Found {
    /// Whether the host answered that it does not allow this device. Nothing else is a
    /// refusal, no answer included.
    pub fn is_refusal(self) -> bool {
        self == Self::Failed(SessionError::NotPermitted)
    }
}

/// Whether a status check that ended as `found` may have met a host of another build: the
/// exchange was ended or not understood, which is what a host of another session protocol
/// does, or the connection was closed before any answer. A host whose key this computer saved
/// ends such an exchange as not proving that key (`TargetMismatch`), which another computer
/// does as well. Much else ends the same way, so the host is then asked which build it runs
/// (`update::explain_failed_join`), and what it says decides the words: a saved host's build
/// report is believed only where the saved key signed it, so it tells another version of the
/// host from another computer.
pub fn may_be_other_build(found: Found) -> bool {
    use SessionError::{HandshakeTimeout, InvalidProtocol, Io, LimitExceeded, TargetMismatch};
    matches!(
        found,
        Found::Failed(InvalidProtocol | HandshakeTimeout | LimitExceeded | Io | TargetMismatch)
    )
}

/// Asks the host at `target` for its status once and says what that found.
pub async fn check(target: &PublicTarget) -> Found {
    match tokio::time::timeout(WAIT, Session::query_status(target)).await {
        Ok(Ok(observed)) => Found::Answered(Ungranted::of(&observed.status)),
        Ok(Err(error)) => Found::Failed(error),
        Err(_) => Found::Nothing,
    }
}

/// Asks the host at `target` for its status once and says whether it answered that it does
/// not allow this device. Every other end is not a refusal, no answer within `WAIT` included.
pub async fn is_refusing(target: &PublicTarget) -> bool {
    check(target).await.is_refusal()
}

/// [`check`] for a caller without a runtime, which blocks until the answer. `goes_on` is
/// asked every `POLL` meanwhile: false ends the wait, and nothing is then found.
pub fn ask(target: &PublicTarget, goes_on: &mut dyn FnMut() -> bool) -> Found {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        return Found::Nothing;
    };
    runtime.block_on(async {
        let mut answer = std::pin::pin!(check(target));
        loop {
            match tokio::time::timeout(POLL, &mut answer).await {
                Ok(found) => return found,
                Err(_) if !goes_on() => return Found::Nothing,
                Err(_) => {}
            }
        }
    })
}

/// What a join to the Tailscale host `target` that the viewer ended for `reason` ends with,
/// once that host was asked itself and `found` is what that found. `name` is the name the
/// join was typed with, when it was typed as one. A refusal is said in its own sentence and
/// in no other words; a check that found nothing keeps the viewer's reason alone.
pub fn failure(reason: &str, found: Found, name: Option<&str>, target: &PublicTarget) -> String {
    use rdx_words::join;
    use SessionError::*;
    let addresses: Vec<SocketAddr> = target
        .endpoints()
        .iter()
        .map(|address| address.socket_addr())
        .collect();
    let host = join::host(name, &addresses);
    match found {
        Found::Failed(NotPermitted) => NOT_ALLOWED.to_owned(),
        Found::Nothing => reason.to_owned(),
        Found::Answered(missing) => {
            join::grants_missing(&host, missing.screen_recording, missing.accessibility)
                .unwrap_or_else(|| join::answers_now(reason, &host))
        }
        Found::Failed(Io) => join::nothing_accepted(&host),
        Found::Failed(ConnectionTimeout) => join::no_answer(&host, rdx_session::PUBLIC_PORT),
        Found::Failed(InvalidProtocol | HandshakeTimeout | LimitExceeded) => {
            join::other_version(&host)
        }
        Found::Failed(Unauthorized) => join::not_that_device(&host),
        Found::Failed(TargetMismatch) => {
            let device = device_of(name, target);
            saved_key_words(&host, &device, rdx_session::pins::kept(), Surface::Cli)
        }
        Found::Failed(error) => join::found(reason, &host, &error.to_string()),
    }
}

/// Where a refusal of a host as another is said, which decides how clearing a key is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// A command, which names `rdx devices forget-key` and its `rdx tui` counterpart.
    Cli,
    /// The terminal interface, which names its own command.
    Tui,
}

/// What a join says of the host at `host` that did not prove to be the one whose key this
/// computer saved, by what keeps this computer's saved keys: a key to clear where they can be
/// read, all of them where they cannot, and the folder where no clearing would mend anything.
pub fn saved_key_words(
    host: &str,
    device: &str,
    kept: rdx_session::pins::Kept,
    surface: Surface,
) -> String {
    use rdx_session::pins::Kept;
    use rdx_words::join;
    match (kept, surface) {
        (Kept::Readable, Surface::Cli) => join::not_the_saved_key(host, device),
        (Kept::Readable, Surface::Tui) => join::not_the_saved_key_here(host, device),
        (Kept::Unreadable, Surface::Cli) => join::saved_keys_unreadable(host, device),
        (Kept::Unreadable, Surface::Tui) => join::saved_keys_unreadable_here(host, device),
        (Kept::Unprotected, _) => join::saved_keys_unprotected(host),
    }
}

/// What `rdx devices forget-key` is given for the host of a join: the name the join was typed
/// with, else the node it was sent to, else its first address.
pub fn device_of(name: Option<&str>, target: &PublicTarget) -> String {
    name.or(target.expected_node())
        .map(str::to_owned)
        .or_else(|| {
            let address = target.endpoints().first()?;
            Some(address.socket_addr().ip().to_string())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// A failed join to a Tailscale host says what asking that host found: the step that
    /// failed, at the name and address the join tried, and what to do. A refusal is said in
    /// its sentence alone, whatever the viewer's reason, and a check that found nothing
    /// leaves the viewer's reason as it was.
    #[test]
    fn a_failed_join_says_what_asking_its_host_found() {
        let address = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        let target = host(address, "node-fixture").unwrap();
        let reason = "The host connection failed.";
        let at = format!("panic at {address}");
        let other_version = format!("Reached {at}, but its RDX does not speak this version's protocol, or the exchange did not complete. Update both computers to the same RDX build.");
        let not_that_device = format!("Reached {at}, but host identity verification failed. Check that it is the device you meant and one of your own Tailscale devices.");
        for (found, expected) in [
            (Found::Failed(SessionError::NotPermitted), NOT_ALLOWED.to_owned()),
            (Found::Nothing, reason.to_owned()),
            (
                Found::Answered(Ungranted::default()),
                format!("{reason} Asked again just now, {at} answered, so try again."),
            ),
            (
                Found::Failed(SessionError::Io),
                format!("Could not connect to {at}: nothing accepted the connection, or it was closed before RDX answered. Check that rdx host is running on that computer."),
            ),
            (
                Found::Failed(SessionError::ConnectionTimeout),
                format!("Could not connect to {at}: it did not answer on the RDX port. Check that it is on and connected to Tailscale, that rdx host is running there, and that the tailnet policy and its firewall allow port 49379."),
            ),
            (Found::Failed(SessionError::InvalidProtocol), other_version.clone()),
            (Found::Failed(SessionError::HandshakeTimeout), other_version.clone()),
            (Found::Failed(SessionError::LimitExceeded), other_version),
            (Found::Failed(SessionError::Unauthorized), not_that_device),
            (
                Found::Failed(SessionError::DaemonUnavailable),
                format!("{reason} Asking {at} again found: Tailscale identity is unavailable."),
            ),
        ] {
            assert_eq!(
                failure(reason, found, Some("panic"), &target),
                expected,
                "{found:?}"
            );
        }
        // A join typed as an address clears the key by the node the join was sent to. A refusal
        // stays the refusal under the identity failure's reason too.
        assert_eq!(device_of(Some("panic"), &target), "panic");
        assert_eq!(device_of(None, &target), "node-fixture");
        assert_eq!(
            failure(reason, Found::Failed(SessionError::Io), None, &target),
            format!("Could not connect to {address}: nothing accepted the connection, or it was closed before RDX answered. Check that rdx host is running on that computer.")
        );
        let identity =
            "Host identity verification failed or the selected hosting instance changed.";
        let refused = Found::Failed(SessionError::NotPermitted);
        assert_eq!(failure(identity, refused, None, &target), NOT_ALLOWED);
        assert!(refused.is_refusal());
    }

    /// A host that did not prove to be the one whose key this computer saved is said by what
    /// keeps the saved keys: the one key to clear where they can be read, every key where the
    /// file cannot be, and the folder where no clearing would mend anything, without naming a
    /// command that could not.
    #[test]
    fn a_host_that_is_not_the_saved_key_is_said_by_what_keeps_the_keys() {
        use rdx_session::pins::Kept;
        let words = |kept, surface| saved_key_words("panic at host", "panic", kept, surface);
        assert_eq!(
            words(Kept::Readable, Surface::Cli),
            "Reached panic at host, but it did not prove to be the host whose key this computer saved, it is not the device you meant, or it runs another RDX version (rdx update panic). If RDX's pairing storage on that computer was reset, clear the saved key with rdx devices forget-key panic, or /forget-key panic in rdx tui, and join again."
        );
        assert_eq!(
            words(Kept::Readable, Surface::Tui),
            "Reached panic at host, but it did not prove to be the host whose key this computer saved, it is not the device you meant, or it runs another RDX version (/update panic). If RDX's pairing storage on that computer was reset, clear the saved key with /forget-key panic, and join again."
        );
        assert_eq!(
            words(Kept::Unreadable, Surface::Cli),
            "Reached panic at host, but this computer's saved host keys cannot be read, so it believes no host over Tailscale. Clear them with rdx devices forget-key panic, or /forget-key panic in rdx tui, which clears every saved key, and join again."
        );
        assert_eq!(
            words(Kept::Unreadable, Surface::Tui),
            "Reached panic at host, but this computer's saved host keys cannot be read, so it believes no host over Tailscale. Clear them with /forget-key panic, which clears every saved key, and join again."
        );
        let unprotected = "Reached panic at host, but this computer cannot check that it is the host it saved a key for: another user of this computer could change RDX's folder that holds the saved host keys, so they are not read. Make that folder private to this account, then join again.";
        for surface in [Surface::Cli, Surface::Tui] {
            assert_eq!(
                words(Kept::Unprotected, surface),
                unprotected,
                "{surface:?}"
            );
        }
    }

    /// A host of another build is looked for only where the check ended the way one ends it,
    /// never for a refusal, an answer or a failure of this computer's own. A host whose key
    /// this computer saved and whose greeting cannot be read ends as not proving that key, so
    /// that end is one too: its signed build report is what tells it from another computer.
    #[test]
    fn only_an_ended_or_unreadable_exchange_may_be_a_host_of_another_build() {
        for error in [
            SessionError::InvalidProtocol,
            SessionError::HandshakeTimeout,
            SessionError::LimitExceeded,
            SessionError::Io,
            SessionError::TargetMismatch,
        ] {
            assert!(may_be_other_build(Found::Failed(error)), "{error:?}");
        }
        for error in [
            SessionError::NotPermitted,
            SessionError::Unauthorized,
            SessionError::ConnectionTimeout,
            SessionError::DaemonUnavailable,
        ] {
            assert!(!may_be_other_build(Found::Failed(error)), "{error:?}");
        }
        assert!(!may_be_other_build(Found::Nothing));
        assert!(!may_be_other_build(Found::Answered(Ungranted::default())));
    }

    /// A host that answers that a grant is missing is told so in place of "try again", which
    /// would never help; a grant it does not know is not guessed to be missing.
    #[test]
    fn a_host_that_lacks_a_grant_is_not_told_to_try_again() {
        let address = SocketAddr::new(Ipv4Addr::new(100, 100, 100, 100).into(), 49379);
        let target = host(address, "node-fixture").unwrap();
        let status = |screen: &str, accessibility: &str| HostStatus {
            availability: Default::default(),
            listener: "listening".into(),
            screen_capture: screen.into(),
            accessibility: accessibility.into(),
            desktop: "verification_pending".into(),
            occupancy: "vacant".into(),
        };
        let said = |screen: &str, accessibility: &str| {
            let found = Found::Answered(Ungranted::of(&status(screen, accessibility)));
            failure(
                "The host connection failed.",
                found,
                Some("macmini"),
                &target,
            )
        };
        let at = format!("macmini at {address}");
        assert!(said("not_granted", "granted").starts_with(&format!(
            "Reached {at}, but it cannot take a session: Screen Recording is not granted"
        )));
        assert!(said("granted", "not_granted").contains(
            "session: Accessibility (Device Control and Data Access on macOS 27) is not granted"
        ));
        assert!(said("not_granted", "not_granted").contains(
            "Screen Recording and Accessibility (Device Control and Data Access on macOS 27) are not granted"
        ));
        let retry = format!(
            "The host connection failed. Asked again just now, {at} answered, so try again."
        );
        assert_eq!(said("granted", "granted"), retry);
        assert_eq!(said("unknown", "unknown"), retry);
    }
}
