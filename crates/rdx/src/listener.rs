use super::{
    component::Component,
    discovery::{Observation, Observations, Refusing},
    installed_viewer::{messages, policy, InstalledDiscovery, ManagedViewer, ViewerEvent},
    join_terminal::Terminal,
    owner_client::Connection,
    refusal,
};
use rdx_control::{client_owner::wire::ErrorCode, invalid, ViewerOutcome};
use rdx_session::PublicTarget;
use selection::{text, Choice, Listener, State, COALESCE};
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};
use viewers::Viewers;

#[cfg(all(test, target_os = "macos"))]
mod recovery_fixture;
pub(crate) mod selection;
mod viewers;

pub fn listen(
    output: &mut impl Write,
    launcher: Option<super::launcher_owner::LauncherOwner>,
) -> io::Result<()> {
    let mut terminal = Terminal::capture(launcher).map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted {
            invalid("Listening requires a live terminal or stdin owner stream.")
        } else {
            error
        }
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The app is validated, and installed where `rdx join` would, before an indefinite wait
    // begins.
    let installed_app = super::component::app_available;
    let viewers = Viewers::start(installed_app, launch, &mut terminal)?;
    runtime.block_on(run(output, &mut terminal, viewers))
}

/// Verifies the RDX app, installs it where `rdx join` would, launches it and starts a watch on
/// its owner that counts what is new from now.
fn launch(terminal: &mut Terminal) -> io::Result<InstalledDiscovery> {
    let bundle = super::component::ensure(Component::App, &mut || {
        terminal.poll()?;
        Ok(!terminal.alive)
    })?;
    let connection = Connection::launch(&bundle, &mut || terminal.check())?;
    InstalledDiscovery::watch_on(connection, None, &mut || terminal.check())
}

async fn run(
    output: &mut impl Write,
    terminal: &mut Terminal,
    mut viewers: Viewers,
) -> io::Result<()> {
    let mut listener = Listener::new(State::Baseline);
    let mut cursor = 0;
    writeln!(output, "{}", text::CHECKING)?;
    output.flush()?;
    let mut tailscale_warning = None;
    let mut lan_was_partial = false;
    // The hosts that refused this device, which the next passes leave unasked for a while.
    let mut refusing = Refusing::default();
    while terminal.alive {
        terminal.poll()?;
        if !terminal.alive {
            break;
        }
        viewers.poll()?;
        match Observations::collect(cursor, &refusing.unasked(Instant::now())) {
            Ok(mut observations) => {
                listener.capture_inventory(observations.nodes());
                tailscale_warning = None;
                loop {
                    terminal.poll()?;
                    if !terminal.alive || listener.selection_ready(Instant::now()) {
                        break;
                    }
                    if !viewers.poll()?.0.is_empty() {
                        break;
                    }
                    match observations.next(&mut cursor).await {
                        Observation::Complete(completion) => {
                            if completion.is_refused {
                                refusing.note(&completion.node, Instant::now());
                            }
                            listener.complete(completion, Instant::now())
                        }
                        Observation::Pending => (),
                        Observation::Finished => break,
                    }
                }
            }
            Err(unread) => {
                if tailscale_warning.as_ref() != Some(&unread) {
                    for line in unread.lines() {
                        writeln!(output, "{line}")?;
                    }
                    output.flush()?;
                    tailscale_warning = Some(unread);
                }
            }
        }
        if !terminal.alive {
            break;
        }
        if let Some(baseline) = listener.end_baseline() {
            if baseline.is_inventory_pending {
                writeln!(output, "{}", text::STARTUP_UNAVAILABLE)?;
            }
            writeln!(output, "{}", text::skipping(baseline.skipped))?;
            writeln!(
                output,
                "Listening for newly available hosts. Ctrl+C stops this listener."
            )?;
            output.flush()?;
        }
        while listener.is_selecting() && !listener.selection_ready(Instant::now()) && terminal.alive
        {
            terminal.poll()?;
            viewers.poll()?;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut candidates: Vec<Choice> = listener
            .candidates()
            .into_iter()
            .map(Choice::Tailscale)
            .collect();
        let (lan_rows, partial) = viewers.poll()?;
        if partial && !lan_was_partial {
            writeln!(output, "{}", text::LAN_PARTIAL)?;
            output.flush()?;
        }
        lan_was_partial = partial;
        if !lan_rows.is_empty() {
            let until = Instant::now() + COALESCE;
            while Instant::now() < until && terminal.alive {
                terminal.poll()?;
                viewers.poll()?;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let (rows, _) = viewers.poll()?;
            candidates.extend(rows.into_iter().map(Choice::Lan));
        }
        if !candidates.is_empty() && terminal.alive {
            if let Some(target) = select(output, terminal, &candidates, |_, _| {
                viewers.poll().map(drop)
            })
            .await?
            {
                listener.state = State::Active(target.clone());
                if matches!(&target,Choice::Lan(row) if row.trust==rdx_control::client_owner::wire::DiscoveryTrust::Unverified)
                {
                    writeln!(output, "{}", text::unverified(target.name()))?;
                } else {
                    writeln!(output, "{}", text::connecting(target.name()))?;
                }
                output.flush()?;
                let joined = viewers.join(output, terminal, &mut listener, &target);
                let is_refused = joined.await?;
                after_join(&mut listener, &mut refusing, target, is_refused);
            } else {
                for candidate in candidates {
                    match candidate {
                        Choice::Tailscale(candidate) => listener.suppress(candidate.host),
                        Choice::Lan(row) => viewers.source().dismiss(row.selection)?,
                    }
                }
            }
            listener.state = State::Listening;
            if terminal.alive {
                writeln!(output, "{}", text::LISTENING)?;
                output.flush()?;
            }
        }
        for _ in 0..10 {
            terminal.poll()?;
            if !terminal.alive {
                break;
            }
            viewers.poll()?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    writeln!(output, "Listener stopped.")
}

/// Asks which of `candidates` to join. `renew` keeps the watch renewed while the person
/// chooses.
async fn select<O: Write>(
    output: &mut O,
    terminal: &mut Terminal,
    candidates: &[Choice],
    mut renew: impl FnMut(&mut O, &mut Terminal) -> io::Result<()>,
) -> io::Result<Option<Choice>> {
    if candidates.len() == 1 {
        return Ok(candidates.first().cloned());
    }
    if !terminal.begin_picker()? {
        return Ok(None);
    }
    let result = async {
        writeln!(output, "{}", text::NEW_HOSTS)?;
        for (index, candidate) in candidates.iter().enumerate() {
            writeln!(output, "  {}. {}", index + 1, candidate.name())?;
        }
        writeln!(
            output,
            "Choose a number, or q to skip these hosting instances:"
        )?;
        output.flush()?;
        while terminal.alive {
            renew(output, terminal)?;
            if let Some(line) = terminal.read_line()? {
                if line == "q" {
                    return Ok(None);
                }
                if let Some(candidate) = line
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| index.checked_sub(1))
                    .and_then(|index| candidates.get(index))
                {
                    return Ok(Some(candidate.clone()));
                }
                writeln!(output, "Enter a listed number or q.")?;
                output.flush()?;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(None)
    }
    .await;
    terminal.end_picker();
    result
}

/// The join of `target` is over. A Tailscale hosting instance is not offered again. A host
/// that refused the join recorded this device once more, so the rounds leave it unasked as
/// they do after a probe it refused.
fn after_join(listener: &mut Listener, refusing: &mut Refusing, target: Choice, is_refused: bool) {
    let Choice::Tailscale(target) = target else {
        return;
    };
    if is_refused {
        refusing.note(&target.host.node, Instant::now());
    }
    listener.suppress(target.host);
}

fn cleanup_unconfirmed(consequence: &str) -> io::Error {
    invalid(&format!("{} {consequence}", messages::CLEANUP_UNCONFIRMED))
}

fn channel_lost() -> io::Error {
    invalid("Lost the viewer owner channel. Cleanup is unconfirmed; listener stopped.")
}

/// The Tailscale host a choice names, which is asked itself when the viewer owner cannot say
/// why a join to it failed. None for a host on this network: a pairing admits there.
fn tailscale_host(choice: &Choice) -> Option<PublicTarget> {
    match choice {
        Choice::Tailscale(candidate) => refusal::host(candidate.address, &candidate.host.node),
        Choice::Lan(_) => None,
    }
}

/// When the host of an attempt that ended is asked whether it refused this device
/// (`was_refused`). The owner has no code for a refusal, only codes one hides behind. The
/// answer can take seconds, in which nothing is printed and no try is scheduled, so the
/// listener asks as the interface does (`tui::access`): not at the loss of a session that
/// showed its desktop, which is asked for again at once (if its host took the access away,
/// the try that follows is the one that is refused and asked about), and once until a
/// desktop shows again.
#[derive(Default)]
struct Asking {
    /// The open attempt has shown its desktop.
    is_shown: bool,
    /// The host was asked since a desktop last showed.
    has_asked: bool,
}

impl Asking {
    /// The open attempt shows its desktop, so its host lets this device in.
    fn shown(&mut self) {
        self.is_shown = true;
        self.has_asked = false;
    }

    /// The open attempt ended as `outcome`, for the owner's reason `code` if it gave one.
    /// Returns whether its host is asked now. A fatal end is asked about also after the
    /// desktop showed: nothing asks for it again, and the RDX app ends a session its host
    /// took the access away from so.
    fn ended(&mut self, outcome: ViewerOutcome, code: Option<ErrorCode>) -> bool {
        let was_shown = std::mem::take(&mut self.is_shown);
        // A refused attempt can end as a lost connection, which is otherwise asked for again.
        let has_failed = refusal::may_end_as(outcome);
        let may_be_refused = has_failed && code.is_some_and(refusal::may_be_refusal);
        let is_final = outcome != ViewerOutcome::ConnectionLost;
        let is_asked = may_be_refused && (!was_shown || is_final) && !self.has_asked;
        self.has_asked |= is_asked;
        is_asked
    }
}

/// Whether `host`, the Tailscale host of the attempt that just ended, answers that it does
/// not allow this device. The viewer is polled while the answer is waited for: its discovery
/// watch lapses unpolled, and an attempt that has ended and is not being stopped reports
/// nothing more. A listener that is told to stop does not wait.
async fn was_refused(
    viewer: &mut ManagedViewer,
    terminal: &mut Terminal,
    host: &PublicTarget,
) -> io::Result<bool> {
    let mut answer = std::pin::pin!(refusal::is_refusing(host));
    loop {
        let wait = Duration::from_millis(50);
        if let Ok(is_refused) = tokio::time::timeout(wait, &mut answer).await {
            return Ok(is_refused);
        }
        terminal.poll()?;
        if !terminal.alive {
            return Ok(false);
        }
        viewer.poll().map_err(|_| channel_lost())?;
    }
}

/// How a viewer the listener ran came to a stop.
enum Ended {
    /// The join is over; `is_refused` says its host answered that it does not allow this
    /// device.
    Over { is_refused: bool },
    /// The owner gave `direct_unavailable` as its reason for the end: only the RDX app does.
    /// The viewer was stopped and its cleanup confirmed, and nothing was printed of the end:
    /// the caller says how to fix that on the host (`Viewers`).
    NoDirect,
    /// The owner's connection closed before it bound an attempt, so no session started.
    OwnerGone,
}

/// Ends any active pairing-code prompt, marks the listener as draining, asks the viewer
/// owner to cancel the attempt, and returns the cleanup drain deadline.
fn begin_drain(
    terminal: &mut Terminal,
    listener: &mut Listener,
    viewer: &mut ManagedViewer,
) -> io::Result<Instant> {
    terminal.end_code();
    listener.state = State::Draining;
    viewer.stop()?;
    Ok(Instant::now() + policy::DRAIN_DEADLINE)
}

/// Runs the viewer until it has stopped. `asked` is the Tailscale host it was opened for, if
/// it is one, which is asked itself when an attempt may have ended by its refusal (`Asking`).
async fn run_viewer(
    output: &mut impl Write,
    terminal: &mut Terminal,
    listener: &mut Listener,
    viewer: &mut ManagedViewer,
    asked: Option<&PublicTarget>,
) -> io::Result<Ended> {
    let mut drain_deadline = None;
    let mut retry_at = None;
    let mut opening_deadline = Some(Instant::now() + policy::OPENING_DEADLINE);
    let mut code_deadline = None;
    let mut ever_displayed = false;
    // The owner's reason for the end of the attempt, where it is reported (`ManagedViewer`).
    let mut reason = None;
    let mut asking = Asking::default();
    let mut has_host_refused = false;
    // The owner gave `direct_unavailable` for the attempt (`Ended::NoDirect`).
    let mut is_no_direct = false;
    // A non-cancellation error recorded while entering drain, returned once cleanup is confirmed.
    let mut pending_error: Option<io::Error> = None;
    loop {
        if drain_deadline.is_none() {
            if let Err(error) = terminal.poll() {
                pending_error = Some(error);
                is_no_direct = false;
                code_deadline = None;
                opening_deadline = None;
                drain_deadline = Some(begin_drain(terminal, listener, viewer)?);
            }
        } else {
            let _ = terminal.poll();
        }
        if !terminal.alive && drain_deadline.is_none() {
            // A listener told to stop makes no other join and says nothing more of this one.
            is_no_direct = false;
            code_deadline = None;
            opening_deadline = None;
            drain_deadline = Some(begin_drain(terminal, listener, viewer)?);
        }
        let now = Instant::now();
        if (opening_deadline.is_some_and(|deadline| now >= deadline)
            || code_deadline.is_some_and(|deadline| now >= deadline))
            && drain_deadline.is_none()
        {
            code_deadline = None;
            opening_deadline = None;
            drain_deadline = Some(begin_drain(terminal, listener, viewer)?);
        }
        if drain_deadline.is_some_and(|deadline| now >= deadline) {
            return Err(cleanup_unconfirmed(
                "Listener stopped without opening another client.",
            ));
        }
        let event = match viewer.poll() {
            Ok(event) => event,
            Err(error) if !viewer.has_attempt() && viewers::is_owner_gone(&error) => {
                return Ok(Ended::OwnerGone)
            }
            Err(_) => return Err(channel_lost()),
        };
        if let Some(event) = event {
            match event {
                ViewerEvent::Rejected => {
                    writeln!(output, "{}", messages::HOST_UNAVAILABLE)?;
                    output.flush()?;
                    return Ok(Ended::Over { is_refused: false });
                }
                ViewerEvent::NeedCode { expires } => {
                    if drain_deadline.is_some() {
                        continue;
                    }
                    match terminal.begin_code() {
                        Ok(()) => {
                            writeln!(output, "Enter the pairing code shown by the host:")?;
                            output.flush()?;
                            code_deadline = Some(expires);
                            opening_deadline = None;
                        }
                        Err(error) => {
                            if error.kind() != io::ErrorKind::Interrupted || terminal.alive {
                                pending_error = Some(error);
                            }
                            is_no_direct = false;
                            code_deadline = None;
                            opening_deadline = None;
                            drain_deadline = Some(begin_drain(terminal, listener, viewer)?);
                        }
                    }
                }
                // Only `rdx tui` names the pairing a code made; nothing is printed for it here.
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                ViewerEvent::CodeAccepted => {}
                ViewerEvent::Opened => {
                    opening_deadline = None;
                }
                ViewerEvent::Connected => {
                    writeln!(output, "{}", messages::DESKTOP_DISPLAYED)?;
                    output.flush()?;
                    if let State::Recovering { target, .. } = &listener.state {
                        listener.state = State::Active(target.clone());
                        retry_at = None;
                        if ever_displayed {
                            writeln!(output, "{}", messages::CONNECTION_RESTORED)?;
                            output.flush()?;
                        }
                    }
                    ever_displayed = true;
                    asking.shown();
                }
                ViewerEvent::Ended(outcome) => {
                    terminal.end_code();
                    code_deadline = None;
                    opening_deadline = None;
                    if outcome == ViewerOutcome::CleanupUncertain {
                        return Err(cleanup_unconfirmed(
                            "Listener stopped without opening another client.",
                        ));
                    }
                    if drain_deadline.is_some() {
                        continue;
                    }
                    if is_no_direct {
                        listener.state = State::Draining;
                        if outcome != ViewerOutcome::IntentionalDisconnect {
                            viewer.stop()?;
                        }
                        drain_deadline = Some(Instant::now() + policy::DRAIN_DEADLINE);
                        continue;
                    }
                    // A listener that is being stopped asks nothing.
                    let code = reason.take().filter(|_| drain_deadline.is_none());
                    let is_asked = asking.ended(outcome, code);
                    let is_refused = match asked.filter(|_| is_asked) {
                        Some(host) => was_refused(viewer, terminal, host).await?,
                        None => false,
                    };
                    has_host_refused |= is_refused;
                    // The answer may have taken seconds.
                    let now = Instant::now();
                    if !is_refused && drain_deadline.is_none() && listener.ended(outcome, now) {
                        writeln!(output, "{}", messages::reconnecting(ever_displayed))?;
                        output.flush()?;
                        retry_at = Some(now + policy::RETRY_DELAY);
                    } else {
                        listener.state = State::Draining;
                        match outcome {
                            _ if is_refused => writeln!(
                                output,
                                "{} This hosting instance will be skipped.",
                                refusal::NOT_ALLOWED
                            )?,
                            ViewerOutcome::Fatal => writeln!(
                                output,
                                "{} This hosting instance will be skipped.",
                                messages::CONNECTION_FAILED
                            )?,
                            ViewerOutcome::RemoteEnded => {
                                writeln!(output, "{}", messages::HOST_ENDED)?
                            }
                            ViewerOutcome::ConnectionLost => {
                                writeln!(output, "{}", messages::recovery_failed(ever_displayed))?
                            }
                            _ => (),
                        }
                        output.flush()?;
                        if outcome != ViewerOutcome::IntentionalDisconnect {
                            viewer.stop()?;
                        }
                        drain_deadline = Some(now + policy::DRAIN_DEADLINE);
                    }
                }
                ViewerEvent::Stopped(outcome) => {
                    if outcome == ViewerOutcome::CleanupUncertain {
                        return Err(cleanup_unconfirmed("Listener stopped."));
                    }
                    if let Some(error) = pending_error.take() {
                        return Err(error);
                    }
                    if is_no_direct {
                        return Ok(Ended::NoDirect);
                    }
                    let is_refused = has_host_refused;
                    return Ok(Ended::Over { is_refused });
                }
                // Kept for the end that follows, where it decides whether the host is asked or
                // the end is `Ended::NoDirect`. A listener that is being stopped takes none.
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                ViewerEvent::Failure(code) => {
                    let is_answer = code == ErrorCode::DirectUnavailable;
                    is_no_direct |= is_answer && drain_deadline.is_none();
                    reason = Some(code);
                }
                // What the owner says between these is shown by `rdx tui` only: the listener's
                // lines are matched by scripts, so nothing is printed for it here. Its watch
                // never asks for steps, so the owner sends it none.
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                ViewerEvent::Bound | ViewerEvent::Phase(_) | ViewerEvent::Step(_) => {}
            }
        }
        if code_deadline.is_some() && terminal.alive && drain_deadline.is_none() {
            match terminal.poll_code() {
                Ok(Some(code)) => match viewer.supply_code(code) {
                    Ok(()) => {
                        code_deadline = None;
                        opening_deadline = Some(Instant::now() + policy::OPENING_DEADLINE);
                    }
                    Err(error) => {
                        pending_error = Some(error);
                        is_no_direct = false;
                        code_deadline = None;
                        opening_deadline = None;
                        drain_deadline = Some(begin_drain(terminal, listener, viewer)?);
                    }
                },
                Ok(None) => (),
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    writeln!(output, "{error}")?;
                    output.flush()?;
                }
                Err(error) => {
                    if error.kind() != io::ErrorKind::Interrupted || terminal.alive {
                        pending_error = Some(error);
                    }
                    is_no_direct = false;
                    code_deadline = None;
                    opening_deadline = None;
                    drain_deadline = Some(begin_drain(terminal, listener, viewer)?);
                }
            }
        }
        if let State::Recovering { since, retries, .. } = &mut listener.state {
            if now.duration_since(*since) >= policy::RECOVERY_WINDOW {
                viewer.stop()?;
                listener.state = State::Draining;
                drain_deadline = Some(now + policy::DRAIN_DEADLINE);
            } else if retry_at.is_some_and(|deadline| now >= deadline) {
                *retries += 1;
                viewer.retry()?;
                opening_deadline = Some(now + policy::OPENING_DEADLINE);
                retry_at = None;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::client_owner::wire::ErrorCode::{
        AuthenticationFailed, ConnectionFailed, Internal,
    };
    use rdx_control::ViewerOutcome::{ConnectionLost, Fatal, RemoteEnded};

    #[test]
    fn a_host_is_asked_once_and_not_at_the_loss_of_a_session_that_showed_its_desktop() {
        // An attempt that showed no desktop, as either viewer reports one the host refused.
        let reports = [
            (ConnectionLost, ConnectionFailed),
            (Fatal, AuthenticationFailed),
        ];
        for (outcome, code) in reports {
            let mut asking = Asking::default();
            assert!(asking.ended(outcome, Some(code)), "{outcome:?}");
            // Once: a recovery try that fails the same way waits for no answer.
            assert!(!asking.ended(outcome, Some(code)), "{outcome:?}");
        }
        // A session that showed its desktop is asked for again at once when it is lost. The
        // try that follows is the one its host is asked about, once.
        let mut asking = Asking::default();
        asking.shown();
        assert!(!asking.ended(ConnectionLost, Some(ConnectionFailed)));
        assert!(asking.ended(ConnectionLost, Some(ConnectionFailed)));
        assert!(!asking.ended(ConnectionLost, Some(ConnectionFailed)));
        // A desktop that shows again starts that over.
        asking.shown();
        assert!(!asking.ended(ConnectionLost, Some(ConnectionFailed)));
        assert!(asking.ended(Fatal, Some(AuthenticationFailed)));
        // A fatal end is asked about after the desktop showed too: nothing asks for it again,
        // and the RDX app ends a session its host took the access away from so.
        let mut asking = Asking::default();
        asking.shown();
        assert!(asking.ended(Fatal, Some(AuthenticationFailed)));

        // Ends and reasons no refusal hides behind ask nothing, and use up no question.
        let mut asking = Asking::default();
        assert!(!asking.ended(RemoteEnded, Some(ConnectionFailed)));
        assert!(!asking.ended(Fatal, Some(Internal)));
        assert!(!asking.ended(ConnectionLost, None));
        assert!(asking.ended(Fatal, Some(AuthenticationFailed)));
    }

    #[test]
    fn after_a_join_its_host_refused_the_rounds_leave_that_host_unasked() {
        for is_refused in [true, false] {
            let host = rdx_session::HostIdentity {
                node: "one".into(),
                instance: "a".repeat(64).parse().unwrap(),
            };
            let target = Choice::Tailscale(crate::discovery::Candidate {
                address: "192.0.2.1:49379".parse().unwrap(),
                name: "Synthetic host".into(),
                host,
            });
            let mut listener = Listener::new(State::Listening);
            let mut refusing = Refusing::default();
            after_join(&mut listener, &mut refusing, target, is_refused);
            let unasked = refusing.unasked(Instant::now());
            assert_eq!(unasked == ["one"], is_refused, "{unasked:?}");
        }
    }
}

#[cfg(all(test, unix))]
mod boundary_tests {
    use super::*;
    use crate::discovery::Candidate;
    use rdx_session::HostIdentity;

    fn host(node: &str, instance: char) -> Candidate {
        Candidate {
            address: "192.0.2.1:49379".parse().unwrap(),
            name: node.into(),
            host: HostIdentity {
                node: node.into(),
                instance: instance.to_string().repeat(64).parse().unwrap(),
            },
        }
    }

    #[cfg(unix)]
    mod terminal {
        use super::*;
        use std::{
            fs::File,
            os::{
                fd::{AsRawFd, FromRawFd},
                unix::net::UnixStream,
            },
        };

        struct PromptOutput {
            bytes: Vec<u8>,
            writer: UnixStream,
            reply: &'static [u8],
            sent: bool,
        }
        impl Write for PromptOutput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                if !self.sent && String::from_utf8_lossy(&self.bytes).contains("Choose a number") {
                    self.sent = true;
                    self.writer.write_all(self.reply)?;
                }
                Ok(())
            }
        }

        #[tokio::test]
        async fn picker_discards_stale_choices_and_keeps_fresh_lines_across_reprompts() {
            for stale in [b"1\n".as_slice(), b"q\n"] {
                let (reader, mut writer) = UnixStream::pair().unwrap();
                let mut terminal = Terminal::fixture(reader.as_raw_fd(), None);
                writer.write_all(stale).unwrap();
                terminal.poll().unwrap();
                assert!(terminal.idle());
                writer.write_all(stale).unwrap();
                let mut output = PromptOutput {
                    bytes: Vec::new(),
                    writer,
                    reply: b"invalid\n2\n1\n",
                    sent: false,
                };
                let candidates = [host("one", 'a').into(), host("two", 'b').into()];
                let selected = tokio::time::timeout(
                    Duration::from_secs(2),
                    select(&mut output, &mut terminal, &candidates, |_, _| Ok(())),
                )
                .await
                .unwrap()
                .unwrap()
                .unwrap();
                assert!(matches!(selected, Choice::Tailscale(row) if row.host.node == "two"));
                assert!(
                    String::from_utf8_lossy(&output.bytes).contains("Enter a listed number or q.")
                );
                assert!(terminal.idle());
            }
        }

        #[test]
        fn launcher_eof_ends_listener_ownership_while_input_stays_open() {
            let (reader, _input_writer) = UnixStream::pair().unwrap();
            let (launcher_reader, mut launcher_writer) = UnixStream::pair().unwrap();
            launcher_writer
                .write_all(b"RDX-LAUNCHER-OWNER/1\n")
                .unwrap();
            let launcher = crate::launcher_owner::LauncherOwner::from_channel(
                std::fs::File::from(std::os::fd::OwnedFd::from(launcher_reader)),
                Duration::from_millis(50),
            )
            .unwrap();
            let mut terminal = Terminal::fixture(reader.as_raw_fd(), Some(launcher));
            terminal.poll().unwrap();
            assert!(terminal.alive);
            drop(launcher_writer);
            terminal.poll().unwrap();
            assert!(!terminal.alive);
        }

        #[tokio::test]
        async fn fresh_skip_is_accepted_after_a_stale_selection_was_discarded() {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            let mut terminal = Terminal::fixture(reader.as_raw_fd(), None);
            writer.write_all(b"1\n").unwrap();
            let mut output = PromptOutput {
                bytes: Vec::new(),
                writer,
                reply: b"q\n",
                sent: false,
            };
            let candidates = [host("one", 'a').into(), host("two", 'b').into()];
            assert!(tokio::time::timeout(
                Duration::from_secs(2),
                select(&mut output, &mut terminal, &candidates, |_, _| Ok(()))
            )
            .await
            .unwrap()
            .unwrap()
            .is_none());
            assert!(terminal.idle());
        }

        /// `rdx join --listen` prints for a session exactly what it printed before the viewer
        /// passed on the owner's acceptance, its phases and its reason for an end: release
        /// verifier scripts match these lines.
        #[cfg(target_os = "macos")]
        #[tokio::test]
        async fn what_the_owner_says_between_the_listeners_lines_prints_nothing() {
            use crate::owner_client::Connection;
            use rdx_control::client_owner::{
                wire::{self, TerminalCommand, TerminalEvent},
                AttemptPhase, Owner,
            };
            let mut control = Owner::new().unwrap();
            let (client, mut server) = UnixStream::pair().unwrap();
            let path = std::path::PathBuf::from("/unused-synthetic-owner");
            let connection = Connection::for_test(client, control.incarnation(), path);
            let address = std::net::Ipv4Addr::new(10, 0, 0, 7);
            let target = wire::Target::Lan {
                route: std::net::SocketAddr::new(address.into(), 49379).to_string(),
                saved: None,
                expected_instance: Some("a".repeat(64).parse().unwrap()),
            };
            let opened = ManagedViewer::open_for_test(connection, target, &mut || Ok(()));
            let mut viewer = opened.unwrap();
            let TerminalCommand::Open { request, mode, .. } =
                wire::read_terminal_command(&mut server).unwrap()
            else {
                panic!("the viewer did not start with an open");
            };
            let now = Instant::now();
            let accepted = control.accept_terminal(now).unwrap();
            let attempt = control.open(accepted, request, mode, now).unwrap();
            let owner = control.incarnation();
            let progress = |phase| TerminalEvent::Progress { attempt, phase };
            let mut said = vec![TerminalEvent::Bound { owner, attempt }];
            said.extend(
                [
                    AttemptPhase::Starting,
                    AttemptPhase::Connecting,
                    AttemptPhase::Negotiating,
                    AttemptPhase::Negotiating,
                    AttemptPhase::Active,
                ]
                .map(progress),
            );
            // The error comes before the report of the stop, as for a session that ends by
            // itself: the viewer passes on none that comes after it. Of what the viewer now
            // passes on, the reason is the one thing that has words to print.
            let code = wire::ErrorCode::ConnectionFailed;
            said.push(TerminalEvent::Error { code });
            said.push(progress(AttemptPhase::Stopping));
            let outcome = ViewerOutcome::RemoteEnded;
            said.push(TerminalEvent::Ended { attempt, outcome });
            for event in &said {
                wire::write_terminal_event(&mut server, event).unwrap();
            }
            let (reader, _input) = UnixStream::pair().unwrap();
            let mut terminal = Terminal::fixture(reader.as_raw_fd(), None);
            let mut listener = Listener::new(State::Active(host("one", 'a').into()));
            let mut output = Vec::new();
            let ended = run_viewer(&mut output, &mut terminal, &mut listener, &mut viewer, None);
            ended.await.unwrap();
            let expected = format!(
                "{}\n{}\n",
                messages::DESKTOP_DISPLAYED,
                messages::HOST_ENDED
            );
            assert_eq!(String::from_utf8(output).unwrap(), expected);
        }

        /// Errors or cancellation during pairing code entry (`begin_code` on a non-TTY and
        /// Ctrl-D during `poll_code` on a PTY) must stop the active `ManagedViewer` and drain
        /// `ViewerEvent::Stopped` before returning from `run_viewer`.
        #[cfg(target_os = "macos")]
        #[tokio::test]
        async fn code_entry_error_and_cancel_stop_and_drain_the_viewer() {
            use crate::owner_client::Connection;
            use rdx_control::client_owner::{
                wire::{self, TerminalCommand, TerminalEvent},
                Owner, PromptId,
            };

            fn open_needing_code() -> (ManagedViewer, std::thread::JoinHandle<bool>) {
                let mut control = Owner::new().unwrap();
                let (client, mut server) = UnixStream::pair().unwrap();
                server
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let path = std::path::PathBuf::from("/unused-synthetic-owner");
                let connection = Connection::for_test(client, control.incarnation(), path);
                let address = std::net::Ipv4Addr::new(10, 0, 0, 7);
                let target = wire::Target::Lan {
                    route: std::net::SocketAddr::new(address.into(), 49379).to_string(),
                    saved: None,
                    expected_instance: Some("a".repeat(64).parse().unwrap()),
                };
                let viewer =
                    ManagedViewer::open_for_test(connection, target, &mut || Ok(())).unwrap();
                let owner_thread = std::thread::spawn(move || {
                    let TerminalCommand::Open { request, mode, .. } =
                        wire::read_terminal_command(&mut server).unwrap()
                    else {
                        panic!("the viewer did not start with an open");
                    };
                    let now = Instant::now();
                    let accepted = control.accept_terminal(now).unwrap();
                    let attempt = control.open(accepted, request, mode, now).unwrap();
                    let owner = control.incarnation();
                    for event in [
                        TerminalEvent::Bound { owner, attempt },
                        TerminalEvent::NeedCode {
                            attempt,
                            prompt: PromptId::from_bytes([9; 32]),
                            expires_in_ms: 60_000,
                        },
                    ] {
                        wire::write_terminal_event(&mut server, &event).unwrap();
                    }
                    loop {
                        match wire::read_terminal_command(&mut server) {
                            Ok(TerminalCommand::Renew { .. }) => continue,
                            Ok(TerminalCommand::Cancel { attempt: actual })
                                if actual == attempt =>
                            {
                                wire::write_terminal_event(
                                    &mut server,
                                    &TerminalEvent::Ended {
                                        attempt,
                                        outcome: ViewerOutcome::IntentionalDisconnect,
                                    },
                                )
                                .unwrap();
                                return true;
                            }
                            _ => return false,
                        }
                    }
                });
                (viewer, owner_thread)
            }

            // 1. Non-TTY stdin makes `terminal.begin_code()` fail with InvalidInput.
            let (mut viewer, owner) = open_needing_code();
            let (reader, _writer) = UnixStream::pair().unwrap();
            let mut terminal = Terminal::fixture(reader.as_raw_fd(), None);
            let mut listener = Listener::new(State::Active(host("one", 'a').into()));
            let mut output = Vec::new();
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                run_viewer(&mut output, &mut terminal, &mut listener, &mut viewer, None),
            )
            .await
            .unwrap();
            let error = result.err().expect("non-TTY begin_code must return Err");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(
                owner.join().unwrap(),
                "owner must receive Cancel before run_viewer returns"
            );
            assert_eq!(
                viewer.outcome_for_test(),
                Some(ViewerOutcome::IntentionalDisconnect)
            );

            // 2. Ctrl-D during `terminal.poll_code()` on a real PTY cancels and drains cleanly.
            struct CancelCodeOutput {
                bytes: Vec<u8>,
                master: File,
                sent: bool,
            }
            impl Write for CancelCodeOutput {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    self.bytes.extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    if !self.sent
                        && String::from_utf8_lossy(&self.bytes).contains("Enter the pairing code")
                    {
                        self.sent = true;
                        self.master.write_all(b"\x04")?;
                    }
                    Ok(())
                }
            }
            let (mut master_fd, mut slave_fd) = (-1, -1);
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master_fd,
                        &mut slave_fd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            let master = unsafe { File::from_raw_fd(master_fd) };
            let slave = unsafe { File::from_raw_fd(slave_fd) };
            let (mut viewer, owner) = open_needing_code();
            let mut terminal = Terminal::fixture(slave.as_raw_fd(), None);
            let mut listener = Listener::new(State::Active(host("one", 'a').into()));
            let mut output = CancelCodeOutput {
                bytes: Vec::new(),
                master,
                sent: false,
            };
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                run_viewer(&mut output, &mut terminal, &mut listener, &mut viewer, None),
            )
            .await
            .unwrap();
            assert!(matches!(result, Ok(Ended::Over { is_refused: false })));
            assert!(!terminal.alive);
            assert!(
                owner.join().unwrap(),
                "owner must receive Cancel after Ctrl-D during poll_code"
            );
            assert_eq!(
                viewer.outcome_for_test(),
                Some(ViewerOutcome::IntentionalDisconnect)
            );
        }

        fn next_line(terminal: &mut Terminal) -> String {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if let Some(line) = terminal.read_line().unwrap() {
                    return line;
                }
                assert!(terminal.alive && Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn canonical_picker_discards_an_unfinished_old_line_but_accepts_fresh_input() {
            let (mut master_fd, mut slave_fd) = (-1, -1);
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master_fd,
                        &mut slave_fd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            let mut master = unsafe { File::from_raw_fd(master_fd) };
            let slave = unsafe { File::from_raw_fd(slave_fd) };
            let mut termios = std::mem::MaybeUninit::uninit();
            assert_eq!(
                unsafe { libc::tcgetattr(slave.as_raw_fd(), termios.as_mut_ptr()) },
                0
            );
            let mut termios = unsafe { termios.assume_init() };
            termios.c_lflag |= libc::ICANON;
            assert_eq!(
                unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios) },
                0
            );
            let mut terminal = Terminal::fixture(slave.as_raw_fd(), None);
            master.write_all(b"1").unwrap();
            std::thread::sleep(Duration::from_millis(10));
            assert!(terminal.begin_picker().unwrap());
            master.write_all(b"\n").unwrap();
            assert_eq!(next_line(&mut terminal), "");
            master.write_all(b"2\n").unwrap();
            assert_eq!(next_line(&mut terminal), "2");
            drop(master);
            let deadline = Instant::now() + Duration::from_secs(1);
            while terminal.alive && Instant::now() < deadline {
                terminal.poll().unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!terminal.alive);
        }
    }
}
