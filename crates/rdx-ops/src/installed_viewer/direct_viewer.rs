//! A Direct join for a caller that polls instead of blocking: the terminal interface's "open in
//! its own window". It sends what `rdx join` sends and follows the same rules (`direct` in the
//! parent module, which stays as it is so the CLI's output cannot change): the attempt is
//! renewed until the viewer is ready, released to the viewer by the poll after the one that
//! says so, and never cancelled or opened a second time when the release cannot be confirmed.
//! Unlike the CLI it also reports the owner's acceptance and each phase, which the interface
//! shows while it waits, and it can ask the owner for the steps inside the phases, which the
//! CLI never does. The owner's reason for an end is told with the end, as the CLI tells
//! it, and never before: an error for a bound attempt may also answer something this side
//! sent, namely a renewal the owner refuses because it is stopping the attempt, and that
//! refusal must not be taken for the reason of the end. So an error from before the owner's
//! report of the stop is dropped with that report, and an attempt the owner reported as
//! stopping is no longer renewed. The CLI does neither.
use super::{
    owner_error, policy, release, renew, saved_handle_at_route, saved_lan_inventory,
    saved_lan_target, tailscale_target, wire, wire_target, Command, Event,
};
use crate::owner_client::{Connection, OwnerEndpoint};
use crate::refusal;
use rdx_control::client_owner::{
    AttemptKey, AttemptPhase, OwnerInstance, PromptId, RequestId, RequestMode, ResultToken,
    TransferKey,
};
use rdx_control::{invalid, ViewerOutcome};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// `rdx join`'s own limits and words, so the two cannot be told apart by what they report.
const LONGEST_PROMPT: Duration = Duration::from_millis(120_000);
const DEADLINE_PASSED: &str = "The connection did not finish within its startup deadline.";
const UNEXPECTED: &str = "Unexpected viewer owner response.";
const ENDED_EARLY: &str = "The desktop session ended before the viewer accepted it.";

/// What a Direct join is opened from.
pub enum DirectTarget {
    /// A listed device: the hosting instance its status check named is expected.
    Tailscale {
        address: SocketAddr,
        host: rdx_session::HostIdentity,
    },
    /// A listed paired computer, by the owner's handle and the instance its check named.
    SavedLan {
        route: SocketAddr,
        handle: [u8; 16],
        instance: rdx_control::HostInstance,
    },
    /// A typed Tailscale name or address, as `rdx join` sends it: no instance is expected.
    Named(rdx_session::PublicTarget),
    /// A typed private address, as `rdx join` sends it: the saved pairing that answers there
    /// when there is exactly one, and no expected instance.
    LanAddress {
        route: SocketAddr,
        saved: Option<[u8; 16]>,
    },
}

impl DirectTarget {
    fn into_wire(self) -> wire::Target {
        match self {
            Self::Tailscale { address, host } => tailscale_target(address, host),
            Self::SavedLan {
                route,
                handle,
                instance,
            } => saved_lan_target(route, Some(handle), Some(instance)),
            Self::Named(target) => wire::Target::Tailscale {
                target: wire_target(target),
                expected_instance: None,
            },
            Self::LanAddress { route, saved } => saved_lan_target(route, saved, None),
        }
    }
}

pub enum DirectEvent {
    NeedCode {
        expires: Instant,
    },
    /// The desktop is opening.
    Opened,
    /// The owner accepted the request and bound an attempt to it.
    Bound,
    /// The attempt moved to this phase, or the owner said it again. The first report of the
    /// desktop opening is `Opened`.
    Phase(AttemptPhase),
    /// A step inside the phase the attempt is in, from an owner that was asked for steps with
    /// the open. One may be missing: the owner drops a step sooner than it lets it wait.
    Step(wire::AttemptStep),
    /// The viewer is ready, and the next poll hands the session to it. That poll can take
    /// seconds, so a caller that shows progress hears of it first.
    Releasing,
    /// The viewer took the session over; nothing here can reach it any more.
    HandedOff,
    /// The join ended before the viewer took it and its cleanup is confirmed. `is_busy` says the
    /// host or the viewer was occupied, which a moment's wait can change. `may_be_refusal`
    /// says the owner's reason is one it also gives when the host does not allow this device.
    /// `is_no_direct` says the host offers no Direct session, which a caller that knows the
    /// host's name words itself.
    Failed {
        text: String,
        is_busy: bool,
        may_be_refusal: bool,
        is_no_direct: bool,
    },
    /// The answer to `stop`.
    Stopped(ViewerOutcome),
    /// The release could not be confirmed. The viewer may own the session, so it is neither
    /// cancelled nor opened again.
    HandOffUnconfirmed(String),
}

pub struct DirectViewer {
    connection: Connection,
    request: RequestId,
    key: Option<AttemptKey>,
    prompt: Option<(PromptId, Instant)>,
    /// The last error the owner gave for the bound attempt since it reported the stop, or
    /// without such a report the last it gave: its reason, if the end comes next.
    failure: Option<wire::ErrorCode>,
    /// Why this viewer is stopping itself; reported once the owner confirms the end.
    pending_failure: Option<&'static str>,
    /// The release the last poll announced and the next one makes.
    pending_release: Option<(TransferKey, ResultToken)>,
    is_opened: bool,
    is_stopping: bool,
    /// The owner reported the attempt as stopping, whether or not this side asked for that.
    is_owner_stopping: bool,
    is_finished: bool,
    deadline: Instant,
    renewed: Instant,
    sequence: u64,
}

impl DirectViewer {
    /// Sends the open on `connection`, which must not hold a discovery watch: the owner refuses
    /// a Direct open there. `has_steps` says the owner took a request for steps on a watch of
    /// its own, and only then does the open ask for them: an owner that does not know the
    /// request would end the connection, and the join with it.
    /// `display` is the place in the host's first list of the display the window starts on
    /// (`/open <target> --display <n>`), and `app` the bundle identifier of the application
    /// whose window alone it shows (`/stream`); only the RDX app's owner takes either.
    pub fn open(
        mut connection: Connection,
        target: DirectTarget,
        has_steps: bool,
        display: Option<u8>,
        app: Option<&str>,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let request =
            RequestId::new().map_err(|_| invalid("Could not create a connection request."))?;
        let command = Command::Open {
            request,
            mode: RequestMode::Direct,
            target: target.into_wire(),
            detail: has_steps.then_some(wire::AttemptDetail::Steps),
            display,
            app: app.map(str::to_owned),
        };
        command.validate()?;
        connection.send(&command, check)?;
        Ok(Self {
            connection,
            request,
            key: None,
            prompt: None,
            failure: None,
            pending_failure: None,
            pending_release: None,
            is_opened: false,
            is_stopping: false,
            is_owner_stopping: false,
            is_finished: false,
            deadline: Instant::now() + policy::DIRECT_STARTUP_DEADLINE,
            renewed: Instant::now(),
            sequence: 0,
        })
    }

    /// Whether the owner bound an attempt that has not ended or been handed over. Only then can
    /// a dead channel leave a session whose cleanup is unknown.
    pub fn has_attempt(&self) -> bool {
        self.key.is_some()
    }

    /// The next thing to report, if any. An error means the owner channel itself failed.
    pub fn poll(&mut self) -> io::Result<Option<DirectEvent>> {
        if self.is_finished {
            return Ok(None);
        }
        if let Some((key, token)) = self.pending_release.take() {
            return Ok(Some(self.hand_off(key, token)));
        }
        if !self.is_stopping && Instant::now() >= self.deadline {
            self.fail_with(DEADLINE_PASSED)?;
        }
        // The owner refuses to renew a Direct attempt that is stopping and extends nothing for
        // it, so none is asked for: each refusal would arrive as an error of the attempt.
        if let Some(key) = self.key.filter(|_| !self.is_ending()) {
            let (renewed, sequence) = (&mut self.renewed, &mut self.sequence);
            renew(&mut self.connection, key, renewed, sequence, &mut || Ok(()))?;
        }
        match self.connection.poll()? {
            Some(event) => self.on_event(event),
            None => Ok(None),
        }
    }

    fn on_event(&mut self, event: Event) -> io::Result<Option<DirectEvent>> {
        match event {
            Event::Bound { owner, attempt } if self.is_own(owner, attempt) => self.bound(attempt),
            Event::NeedCode {
                attempt,
                prompt,
                expires_in_ms,
            } if self.can_prompt(attempt) => Ok(Some(self.need_code(prompt, expires_in_ms))),
            Event::Progress { attempt, phase } if Some(attempt) == self.key => {
                Ok(Some(self.progress(phase)))
            }
            Event::ReadyToTransfer { key, token, .. } if self.can_release(key) => {
                // Releasing can block for seconds, so it is announced first and made by the
                // next poll; a stop that comes between the two cancels instead.
                self.pending_release = Some((key, token));
                Ok(Some(DirectEvent::Releasing))
            }
            Event::Error { code } => Ok(self.refused(code)),
            Event::Ended { attempt, outcome } if Some(attempt) == self.key => {
                Ok(Some(self.ended(outcome)))
            }
            // Never unexpected, whichever attempt it names: steps are best effort.
            Event::Step { attempt, step } => Ok(self.step(attempt, step)),
            // Whatever else arrives while stopping, only the end matters now.
            _ if self.is_stopping => Ok(None),
            // `rdx join` reports this and then drains the attempt; so does this.
            _ => self.fail_with(UNEXPECTED).map(|()| None),
        }
    }

    /// Whether the attempt is being stopped, by this side or by the owner.
    fn is_ending(&self) -> bool {
        self.is_stopping || self.is_owner_stopping
    }

    fn is_own(&self, owner: OwnerInstance, attempt: AttemptKey) -> bool {
        self.key.is_none()
            && owner == self.connection.owner
            && attempt.owner == owner
            && attempt.request == self.request
    }

    fn can_prompt(&self, attempt: AttemptKey) -> bool {
        Some(attempt) == self.key && self.prompt.is_none() && !self.is_stopping
    }

    /// The viewer is released only while no code is being asked for, as `rdx join` does.
    fn can_release(&self, key: TransferKey) -> bool {
        Some(key.attempt) == self.key
            && key.owner == self.connection.owner
            && self.prompt.is_none()
            && !self.is_stopping
    }

    fn bound(&mut self, attempt: AttemptKey) -> io::Result<Option<DirectEvent>> {
        self.key = Some(attempt);
        if self.is_stopping {
            // The stop came before the owner had named the attempt to cancel.
            self.connection
                .send(&Command::Cancel { attempt }, &mut || Ok(()))?;
        }
        Ok(Some(DirectEvent::Bound))
    }

    fn need_code(&mut self, prompt: PromptId, expires_in_ms: u64) -> DirectEvent {
        let lifetime = Duration::from_millis(expires_in_ms).min(LONGEST_PROMPT);
        let expires = Instant::now() + lifetime;
        self.prompt = Some((prompt, expires));
        DirectEvent::NeedCode { expires }
    }

    fn progress(&mut self, phase: AttemptPhase) -> DirectEvent {
        if phase == AttemptPhase::Stopping {
            self.is_owner_stopping = true;
            // The owner gives its reason for the end after this report. What it said before
            // answered something else: the renewal that made it look at the deadline.
            self.failure = None;
        }
        let is_first = phase == AttemptPhase::Negotiating && !self.is_opened && !self.is_stopping;
        self.is_opened |= is_first;
        if is_first {
            DirectEvent::Opened
        } else {
            DirectEvent::Phase(phase)
        }
    }

    /// A step the owner reported. One for another attempt than the bound one, or with a name
    /// this build does not know, is passed over.
    fn step(&self, attempt: AttemptKey, step: wire::AttemptStep) -> Option<DirectEvent> {
        let is_current = Some(attempt) == self.key;
        let is_named = step != wire::AttemptStep::Unknown;
        (is_current && is_named).then_some(DirectEvent::Step(step))
    }

    fn hand_off(&mut self, key: TransferKey, token: ResultToken) -> DirectEvent {
        let released = release(&mut self.connection, key, token, &mut || Ok(()));
        // Release may already have committed when its acknowledgement is lost.
        // Never cancel GUI ownership or create a second session to resolve it.
        self.key = None;
        self.is_finished = true;
        match released {
            Ok(_) => {
                self.connection.close();
                DirectEvent::HandedOff
            }
            Err(error) => DirectEvent::HandOffUnconfirmed(error.to_string()),
        }
    }

    /// An owner error. Before an attempt is bound nothing was started, so it ends the join
    /// with its own words. After that it is kept and nothing is reported: it explains the
    /// end only if the end comes next, because the owner gives its reason right before it.
    /// Until then it may as well answer a renewal this side sent.
    fn refused(&mut self, code: wire::ErrorCode) -> Option<DirectEvent> {
        if self.key.is_some() {
            self.failure = Some(code);
            return None;
        }
        self.is_finished = true;
        Some(match self.pending_failure {
            // This side gave the join up first, and that is the reason to tell.
            Some(text) => failed(text),
            None if self.is_stopping => DirectEvent::Stopped(ViewerOutcome::IntentionalDisconnect),
            None => failed_with(code),
        })
    }

    fn ended(&mut self, outcome: ViewerOutcome) -> DirectEvent {
        self.key = None;
        self.is_finished = true;
        if outcome == ViewerOutcome::CleanupUncertain {
            return DirectEvent::Stopped(outcome);
        }
        if let Some(text) = self.pending_failure {
            return failed(text);
        }
        if self.is_stopping {
            return DirectEvent::Stopped(outcome);
        }
        self.failure
            .map_or_else(|| failed(ENDED_EARLY), failed_with)
    }

    pub fn supply_code(&mut self, code: wire::PairingCode) -> io::Result<()> {
        let (prompt, expires) = self
            .prompt
            .take()
            .ok_or_else(|| invalid("No pairing prompt is active."))?;
        if Instant::now() >= expires {
            return Err(invalid("The pairing prompt expired."));
        }
        let attempt = self
            .key
            .ok_or_else(|| invalid("No viewer attempt is active."))?;
        let command = Command::Code {
            attempt,
            prompt,
            code,
        };
        self.connection.send(&command, &mut || Ok(()))
    }

    /// Asks the owner to cancel the attempt; `poll` reports `Stopped` once it confirms. After a
    /// hand-off there is nothing left to stop.
    pub fn stop(&mut self) -> io::Result<()> {
        if self.is_stopping || self.is_finished {
            return Ok(());
        }
        self.is_stopping = true;
        self.prompt = None;
        // The owner was not asked to release anything yet, so the attempt can still be cancelled.
        self.pending_release = None;
        match self.key {
            Some(attempt) => self
                .connection
                .send(&Command::Cancel { attempt }, &mut || Ok(())),
            None => Ok(()),
        }
    }

    /// Stops the attempt for a reason of this side's own, told once its cleanup is confirmed.
    fn fail_with(&mut self, text: &'static str) -> io::Result<()> {
        self.pending_failure.get_or_insert(text);
        self.stop()
    }
}

fn failed(text: &str) -> DirectEvent {
    DirectEvent::Failed {
        text: text.to_owned(),
        is_busy: false,
        may_be_refusal: false,
        is_no_direct: false,
    }
}

fn failed_with(code: wire::ErrorCode) -> DirectEvent {
    DirectEvent::Failed {
        text: owner_error(code).to_string(),
        is_busy: code == wire::ErrorCode::Busy,
        may_be_refusal: refusal::may_be_refusal(code),
        is_no_direct: code == wire::ErrorCode::DirectUnavailable,
    }
}

/// The saved pairing `rdx join <address>` would use at `route`: the one that answered its
/// authenticated check there, when there is exactly one. Read over a connection of its own,
/// because a listing ends the connection it was asked on.
pub fn saved_handle_for(
    endpoint: &OwnerEndpoint,
    route: SocketAddr,
    check: &mut impl FnMut() -> io::Result<()>,
) -> Option<[u8; 16]> {
    let inventory = saved_lan_inventory(endpoint, check).ok()?;
    saved_handle_at_route(&inventory, &route.to_string())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use rdx_control::client_owner::{HistoricalResult, Owner, TransferId};
    use std::fs;
    use std::net::Ipv4Addr;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::thread;

    fn lan_address() -> DirectTarget {
        DirectTarget::LanAddress {
            route: SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379),
            saved: None,
        }
    }

    /// The viewer owner's end of a Direct join: it answers as the owner would.
    struct Peer {
        control: Owner,
        server: UnixStream,
    }

    impl Peer {
        fn open(target: DirectTarget) -> (Self, DirectViewer) {
            Self::open_asking(target, false)
        }

        /// `has_steps` is whether the owner is known to report the steps of an attempt.
        fn open_asking(target: DirectTarget, has_steps: bool) -> (Self, DirectViewer) {
            Self::open_with(target, has_steps, None, None)
        }

        /// As `open_asking`, for a window that starts on `display` or shows `app` alone.
        fn open_with(
            target: DirectTarget,
            has_steps: bool,
            display: Option<u8>,
            app: Option<&str>,
        ) -> (Self, DirectViewer) {
            let control = Owner::new().unwrap();
            let (client, server) = UnixStream::pair().unwrap();
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let path = PathBuf::from("/unused-synthetic-owner");
            let connection = Connection::for_test(client, control.incarnation(), path);
            let check = &mut || Ok(());
            let opened = DirectViewer::open(connection, target, has_steps, display, app, check);
            (Self { control, server }, opened.unwrap())
        }

        fn say(&mut self, event: &Event) {
            wire::write_terminal_event(&mut self.server, event).unwrap();
        }

        fn hear(&mut self) -> io::Result<Command> {
            wire::read_terminal_command(&mut self.server)
        }

        /// Binds an attempt to the open the viewer sent, which must be a Direct one.
        fn bind(&mut self) -> AttemptKey {
            let Command::Open { request, mode, .. } = self.hear().unwrap() else {
                panic!("the join did not start with an open");
            };
            assert_eq!(mode, RequestMode::Direct);
            let now = Instant::now();
            let terminal = self.control.accept_terminal(now).unwrap();
            let attempt = self.control.open(terminal, request, mode, now).unwrap();
            let owner = self.control.incarnation();
            self.say(&Event::Bound { owner, attempt });
            attempt
        }

        fn transfer(&self, attempt: AttemptKey) -> TransferKey {
            TransferKey {
                owner: self.control.incarnation(),
                attempt,
                transfer: TransferId::from_bytes([3; 32]),
            }
        }

        fn ready(&mut self, key: TransferKey) {
            self.say(&Event::ReadyToTransfer {
                key,
                token: ResultToken::parse(&[4; 32]).unwrap(),
                release_in_ms: 15_000,
            });
        }
    }

    /// Polls until the join's end is reported, for at most two seconds. What is reported on
    /// the way there is passed over.
    fn end_report(viewer: &mut DirectViewer) -> Option<DirectEvent> {
        (0..200).find_map(|_| match viewer.poll().unwrap() {
            Some(DirectEvent::Bound | DirectEvent::Phase(_) | DirectEvent::Releasing) => None,
            None => {
                thread::sleep(Duration::from_millis(10));
                None
            }
            event => event,
        })
    }

    fn text_of(event: Option<DirectEvent>) -> (String, bool) {
        match event {
            Some(DirectEvent::Failed { text, is_busy, .. }) => (text, is_busy),
            _ => panic!("the join did not fail"),
        }
    }

    #[test]
    fn a_join_with_a_code_is_released_to_the_viewer_and_never_cancelled() {
        let (mut peer, mut viewer) = Peer::open(lan_address());
        let attempt = peer.bind();
        assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Bound)));
        let prompt = PromptId::new().unwrap();
        peer.say(&Event::NeedCode {
            attempt,
            prompt,
            expires_in_ms: 600_000,
        });
        let Some(DirectEvent::NeedCode { expires }) = viewer.poll().unwrap() else {
            panic!("no code was asked for");
        };
        assert!(expires <= Instant::now() + LONGEST_PROMPT);
        let code = wire::PairingCode::parse(b"23456789").unwrap();
        viewer.supply_code(code).unwrap();
        assert!(matches!(
            peer.hear().unwrap(),
            Command::Code { attempt: key, prompt: id, .. } if key == attempt && id == prompt
        ));
        let phase = AttemptPhase::Negotiating;
        peer.say(&Event::Progress { attempt, phase });
        assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Opened)));
        let key = peer.transfer(attempt);
        peer.ready(key);
        peer.say(&Event::Transferred { key });
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::Releasing)
        ));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::HandedOff)
        ));
        assert!(!viewer.has_attempt());
        viewer.stop().unwrap();
        assert!(matches!(
            peer.hear().unwrap(),
            Command::Release { attempt: key, .. } if key == attempt
        ));
        assert!(peer.hear().is_err(), "something followed the release");
    }

    #[test]
    fn a_refusal_before_an_attempt_keeps_the_owners_reason_and_says_when_it_was_busy() {
        for (code, expected_busy) in [
            (wire::ErrorCode::Busy, true),
            (wire::ErrorCode::Unavailable, false),
        ] {
            let (mut peer, mut viewer) = Peer::open(lan_address());
            peer.say(&Event::Error { code });
            let (text, is_busy) = text_of(viewer.poll().unwrap());
            assert_eq!(text, owner_error(code).to_string());
            assert_eq!(is_busy, expected_busy);
            assert!(!viewer.has_attempt());
        }
    }

    #[test]
    fn a_join_that_gave_itself_up_before_it_was_bound_fails_with_its_own_reason() {
        let (mut peer, mut viewer) = Peer::open(lan_address());
        // Not an answer to an open: the join stops itself, with no attempt to cancel yet.
        let owner = peer.control.incarnation();
        peer.say(&Event::Hello { owner });
        assert!(viewer.poll().unwrap().is_none());
        let code = wire::ErrorCode::Busy;
        peer.say(&Event::Error { code });
        assert_eq!(
            text_of(viewer.poll().unwrap()),
            (UNEXPECTED.to_owned(), false)
        );
        assert!(!viewer.has_attempt());
    }

    #[test]
    fn an_attempt_that_ends_before_the_viewer_took_it_fails_with_the_reason_given() {
        for (code, expected) in [
            (None, ENDED_EARLY.to_owned()),
            (
                Some(wire::ErrorCode::Busy),
                owner_error(wire::ErrorCode::Busy).to_string(),
            ),
        ] {
            let (mut peer, mut viewer) = Peer::open(lan_address());
            let attempt = peer.bind();
            if let Some(code) = code {
                peer.say(&Event::Error { code });
            }
            let outcome = ViewerOutcome::Fatal;
            peer.say(&Event::Ended { attempt, outcome });
            let reported = end_report(&mut viewer);
            assert_eq!(text_of(reported), (expected, code.is_some()));
        }
    }

    #[test]
    fn a_join_reports_its_acceptance_each_phase_and_the_release_before_it_is_made() {
        use AttemptPhase::{Connecting, Negotiating, Starting, TransferPending};
        let (mut peer, mut viewer) = Peer::open(lan_address());
        let attempt = peer.bind();
        // Each phase once, and the desktop's again as the owner repeats it.
        for phase in [
            Starting,
            Connecting,
            Negotiating,
            Negotiating,
            TransferPending,
        ] {
            peer.say(&Event::Progress { attempt, phase });
        }
        let key = peer.transfer(attempt);
        peer.ready(key);
        let mut next = || viewer.poll().unwrap();
        assert!(matches!(next(), Some(DirectEvent::Bound)));
        assert!(matches!(next(), Some(DirectEvent::Phase(Starting))));
        assert!(matches!(next(), Some(DirectEvent::Phase(Connecting))));
        assert!(matches!(next(), Some(DirectEvent::Opened)));
        assert!(matches!(next(), Some(DirectEvent::Phase(Negotiating))));
        assert!(matches!(next(), Some(DirectEvent::Phase(TransferPending))));
        assert!(matches!(next(), Some(DirectEvent::Releasing)));
        // Only announced so far: the owner has not been asked to release anything.
        peer.server.set_nonblocking(true).unwrap();
        assert!(peer.hear().is_err(), "the release was sent unannounced");
        peer.server.set_nonblocking(false).unwrap();
        peer.say(&Event::Transferred { key });
        assert!(matches!(next(), Some(DirectEvent::HandedOff)));
        assert!(matches!(peer.hear().unwrap(), Command::Release { .. }));
    }

    /// An owner from before steps cannot decode the request and would end the connection, and
    /// the join with it, so it is only made of an owner that took it on a watch.
    #[test]
    fn the_open_asks_for_steps_only_of_an_owner_known_to_report_them() {
        for has_steps in [false, true] {
            let (mut peer, _viewer) = Peer::open_asking(lan_address(), has_steps);
            let Command::Open { detail, .. } = peer.hear().unwrap() else {
                panic!("the join did not start with an open");
            };
            let steps = Some(wire::AttemptDetail::Steps);
            assert_eq!(detail, steps.filter(|_| has_steps));
        }
    }

    /// `/open <target> --display <n>` names the display in the open it sends, and only then,
    /// and `/stream` the application.
    #[test]
    fn the_open_names_the_display_the_window_starts_on() {
        for display in [None, Some(4)] {
            let (mut peer, _viewer) = Peer::open_with(lan_address(), false, display, None);
            let Command::Open { display: sent, .. } = peer.hear().unwrap() else {
                panic!("the join did not start with an open");
            };
            assert_eq!(sent, display);
        }
        let app = "com.apple.TextEdit";
        let (mut peer, _viewer) = Peer::open_with(lan_address(), false, None, Some(app));
        let Command::Open { app: sent, .. } = peer.hear().unwrap() else {
            panic!("the join did not start with an open");
        };
        assert_eq!(sent.as_deref(), Some(app));
    }

    #[test]
    fn a_step_is_reported_for_the_bound_attempt_and_none_ends_or_delays_the_join() {
        use std::io::Write;
        use wire::AttemptStep::{MediaConnected, OfferSent};
        let (mut peer, mut viewer) = Peer::open_asking(lan_address(), true);
        let attempt = peer.bind();
        let other = AttemptKey {
            request: RequestId::from_bytes([9; 32]),
            ..attempt
        };
        let step = |attempt, step| Event::Step { attempt, step };
        peer.say(&step(other, OfferSent));
        // A newer owner names a step this build has no words for.
        let later = crate::installed_viewer::later_step_frame(attempt);
        peer.server.write_all(&later).unwrap();
        peer.say(&step(attempt, OfferSent));
        let key = peer.transfer(attempt);
        peer.ready(key);
        // One that was on its way when the viewer became ready is read during the release.
        peer.say(&step(attempt, MediaConnected));
        peer.say(&Event::Transferred { key });
        let mut next = || viewer.poll().unwrap();
        assert!(matches!(next(), Some(DirectEvent::Bound)));
        assert!(next().is_none());
        assert!(next().is_none());
        assert!(matches!(next(), Some(DirectEvent::Step(OfferSent))));
        assert!(matches!(next(), Some(DirectEvent::Releasing)));
        // The acknowledgement that follows the step is the release's own: nothing was asked
        // again on another connection, which the synthetic owner could not have answered.
        assert!(matches!(next(), Some(DirectEvent::HandedOff)));
        // And nothing was cancelled over a step.
        assert!(matches!(peer.hear().unwrap(), Command::Release { .. }));
    }

    /// The owner looks at an attempt's deadline when a renewal arrives, too. One that arrives
    /// past it is refused first, the stop is reported next, and the attempt then ends with the
    /// owner's reason, or with none when the host was already connected.
    #[test]
    fn a_renewal_refused_as_the_owner_stops_the_attempt_is_not_why_it_ends() {
        let cancelled = wire::ErrorCode::Cancelled;
        for (reason, expected) in [
            (Some(cancelled), owner_error(cancelled).to_string()),
            (None, ENDED_EARLY.to_owned()),
        ] {
            let (mut peer, mut viewer) = Peer::open(lan_address());
            let attempt = peer.bind();
            let code = wire::ErrorCode::InvalidRequest;
            peer.say(&Event::Error { code });
            let phase = AttemptPhase::Stopping;
            peer.say(&Event::Progress { attempt, phase });
            if let Some(code) = reason {
                peer.say(&Event::Error { code });
            }
            let outcome = ViewerOutcome::IntentionalDisconnect;
            peer.say(&Event::Ended { attempt, outcome });
            assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Bound)));
            assert!(viewer.poll().unwrap().is_none(), "the refusal was reported");
            assert!(matches!(
                viewer.poll().unwrap(),
                Some(DirectEvent::Phase(AttemptPhase::Stopping))
            ));
            let (text, _) = text_of(end_report(&mut viewer));
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn an_attempt_the_owner_is_stopping_is_not_renewed_and_ends_with_the_last_reason_given() {
        let (mut peer, mut viewer) = Peer::open(lan_address());
        let attempt = peer.bind();
        assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Bound)));
        let phase = AttemptPhase::Stopping;
        peer.say(&Event::Progress { attempt, phase });
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::Phase(AttemptPhase::Stopping))
        ));
        // A renewal is due. The owner refuses one for a Direct attempt that is stopping, and
        // its refusal of one sent before that was known is not why the attempt ends.
        viewer.renewed = Instant::now() - Duration::from_secs(2);
        let refused = wire::ErrorCode::InvalidRequest;
        peer.say(&Event::Error { code: refused });
        assert!(viewer.poll().unwrap().is_none());
        let code = wire::ErrorCode::ConnectionFailed;
        peer.say(&Event::Error { code });
        let outcome = ViewerOutcome::Fatal;
        peer.say(&Event::Ended { attempt, outcome });
        assert!(viewer.poll().unwrap().is_none());
        let (text, _) = text_of(viewer.poll().unwrap());
        assert_eq!(text, owner_error(code).to_string());
        peer.server.set_nonblocking(true).unwrap();
        assert!(peer.hear().is_err(), "a stopping attempt was renewed");
    }

    #[test]
    fn a_stop_after_the_release_was_announced_cancels_the_attempt_and_releases_nothing() {
        let (mut peer, mut viewer) = Peer::open(lan_address());
        let attempt = peer.bind();
        peer.ready(peer.transfer(attempt));
        assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Bound)));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::Releasing)
        ));
        viewer.stop().unwrap();
        assert!(viewer.poll().unwrap().is_none());
        assert!(matches!(
            peer.hear().unwrap(),
            Command::Cancel { attempt: key } if key == attempt
        ));
        let outcome = ViewerOutcome::IntentionalDisconnect;
        peer.say(&Event::Ended { attempt, outcome });
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::Stopped(ViewerOutcome::IntentionalDisconnect))
        ));
    }

    #[test]
    fn a_stop_before_the_attempt_is_named_cancels_it_once_it_is() {
        let (mut peer, mut viewer) = Peer::open(lan_address());
        viewer.stop().unwrap();
        let attempt = peer.bind();
        assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Bound)));
        assert!(matches!(
            peer.hear().unwrap(),
            Command::Cancel { attempt: key } if key == attempt
        ));
        let outcome = ViewerOutcome::IntentionalDisconnect;
        peer.say(&Event::Ended { attempt, outcome });
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::Stopped(ViewerOutcome::IntentionalDisconnect))
        ));
    }

    #[test]
    fn a_viewer_that_is_ready_while_a_code_is_asked_for_is_cancelled_not_released() {
        let (mut peer, mut viewer) = Peer::open(lan_address());
        let attempt = peer.bind();
        let prompt = PromptId::new().unwrap();
        peer.say(&Event::NeedCode {
            attempt,
            prompt,
            expires_in_ms: 120_000,
        });
        let key = peer.transfer(attempt);
        peer.ready(key);
        assert!(matches!(viewer.poll().unwrap(), Some(DirectEvent::Bound)));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(DirectEvent::NeedCode { .. })
        ));
        assert!(viewer.poll().unwrap().is_none());
        assert!(matches!(
            peer.hear().unwrap(),
            Command::Cancel { attempt: key } if key == attempt
        ));
        // Nothing is reported until the owner confirms the cleanup.
        let outcome = ViewerOutcome::IntentionalDisconnect;
        peer.say(&Event::Ended { attempt, outcome });
        let (text, _) = text_of(viewer.poll().unwrap());
        assert_eq!(text, UNEXPECTED);
    }

    /// Every Direct open the interface can send passes the owner wire's own check, a listed
    /// row's included: it names an instance, which `rdx join` never does.
    #[test]
    fn typed_targets_expect_no_instance_and_listed_ones_expect_the_one_observed() {
        let address = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379);
        let instance: rdx_control::HostInstance = "b".repeat(64).parse().unwrap();
        let host = rdx_session::HostIdentity {
            node: "synthetic-node".into(),
            instance: instance.clone(),
        };
        let named = rdx_session::PublicTarget::Literal(
            rdx_session::PublicAddress::from_ip(address.ip()).unwrap(),
        );
        let saved = Some([4; 16]);
        let cases = [
            (DirectTarget::Tailscale { address, host }, true),
            (
                DirectTarget::SavedLan {
                    route,
                    handle: [4; 16],
                    instance,
                },
                true,
            ),
            (DirectTarget::Named(named), false),
            (DirectTarget::LanAddress { route, saved }, false),
        ];
        for (target, expects_instance) in cases {
            let command = Command::Open {
                request: RequestId::new().unwrap(),
                mode: RequestMode::Direct,
                target: target.into_wire(),
                detail: None,
                display: None,
                app: None,
            };
            command.validate().unwrap();
            let Command::Open { target, .. } = command else {
                unreachable!()
            };
            assert_eq!(target.expected_instance().is_some(), expects_instance);
        }
    }

    /// A release whose acknowledgement is lost: the owner is asked for the exact receipt on a
    /// new connection, and a restarted owner cannot give one.
    fn lost_acknowledgement(has_owner_restarted: bool) -> Option<DirectEvent> {
        let name = format!("/tmp/rdx-direct-{}", &rdx_control::nonce().unwrap()[..16]);
        let directory = PathBuf::from(name);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let path = directory.join("owner.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let mut control = Owner::new().unwrap();
        let owner = control.incarnation();
        let (client, mut server) = UnixStream::pair().unwrap();
        let timeout = Some(Duration::from_secs(5));
        server.set_read_timeout(timeout).unwrap();
        let connection = Connection::for_test(client, owner, path.clone());
        let mut viewer =
            DirectViewer::open(connection, lan_address(), false, None, None, &mut || Ok(()))
                .unwrap();
        let owner_side = thread::spawn(move || {
            let Command::Open { request, mode, .. } =
                wire::read_terminal_command(&mut server).unwrap()
            else {
                panic!("the join did not start with an open");
            };
            let now = Instant::now();
            let terminal = control.accept_terminal(now).unwrap();
            let attempt = control.open(terminal, request, mode, now).unwrap();
            let key = TransferKey {
                owner,
                attempt,
                transfer: TransferId::from_bytes([3; 32]),
            };
            let token = ResultToken::parse(&[4; 32]).unwrap();
            for event in [
                Event::Bound { owner, attempt },
                Event::ReadyToTransfer {
                    key,
                    token,
                    release_in_ms: 15_000,
                },
            ] {
                wire::write_terminal_event(&mut server, &event).unwrap();
            }
            assert!(matches!(
                wire::read_terminal_command(&mut server).unwrap(),
                Command::Release { .. }
            ));
            drop(server);
            let (mut query, _) = listener.accept().unwrap();
            query.set_read_timeout(timeout).unwrap();
            let answering = if has_owner_restarted {
                OwnerInstance::from_bytes([9; 32])
            } else {
                owner
            };
            wire::write_terminal_event(&mut query, &Event::Hello { owner: answering }).unwrap();
            match wire::read_terminal_command(&mut query) {
                Ok(Command::ResultQuery { key: asked, .. }) if asked == key => {
                    let result = HistoricalResult::Committed;
                    let event = Event::TransferResult { key, result };
                    wire::write_terminal_event(&mut query, &event).unwrap();
                }
                Ok(_) => panic!("the receipt query became another request"),
                Err(_) => assert!(has_owner_restarted),
            }
        });
        let reported = end_report(&mut viewer);
        owner_side.join().unwrap();
        assert!(!viewer.has_attempt());
        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
        reported
    }

    #[test]
    fn a_lost_release_acknowledgement_is_settled_by_the_receipt_or_left_unconfirmed() {
        assert!(matches!(
            lost_acknowledgement(false),
            Some(DirectEvent::HandedOff)
        ));
        let Some(DirectEvent::HandOffUnconfirmed(text)) = lost_acknowledgement(true) else {
            panic!("an unconfirmed release was reported as something else");
        };
        assert!(text.contains("could not be confirmed"), "{text}");
    }
}
