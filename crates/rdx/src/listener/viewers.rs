//! The RDX app the listener watches and joins on, as `rdx join <target>` launches it. The
//! listener stays on it for its whole run. A host that offers no Direct session is skipped
//! with how to fix that on the host; an app that closes stops the listener, since there is
//! nothing left to watch on.
use super::{run_viewer, tailscale_host, Choice, Ended, Listener};
use crate::{
    installed_viewer::{require_app, InstalledDiscovery},
    join_terminal::Terminal,
};
use rdx_control::{client_owner::wire::DiscoveryRow, invalid};
use std::io::{self, Write};

/// Whether `error` is the owner's connection closing under the listener.
pub(super) fn is_owner_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

pub(super) struct Viewers {
    /// The watch the listener reads, on the app.
    source: InstalledDiscovery,
}

impl Viewers {
    /// Launches the RDX app, or is refused as `rdx join <target>` is, and starts the
    /// listener's watch on it. `launch` verifies the app, installs it where `rdx join` would,
    /// launches it and starts a watch on its owner.
    pub(super) fn start<T>(
        installed_app: impl FnOnce() -> io::Result<T>,
        launch: impl FnOnce(&mut Terminal) -> io::Result<InstalledDiscovery>,
        terminal: &mut Terminal,
    ) -> io::Result<Self> {
        require_app(installed_app)?;
        let source = launch(terminal)?;
        Ok(Self { source })
    }

    pub(super) fn source(&mut self) -> &mut InstalledDiscovery {
        &mut self.source
    }

    /// Renews the watch and returns what it offers.
    pub(super) fn poll(&mut self) -> io::Result<(Vec<DiscoveryRow>, bool)> {
        let polled = self.source.poll();
        polled.map_err(closed)
    }

    /// Joins `target` until its session is over, and returns whether its host answered that
    /// it does not allow this device.
    pub(super) async fn join(
        &mut self,
        output: &mut impl Write,
        terminal: &mut Terminal,
        listener: &mut Listener,
        target: &Choice,
    ) -> io::Result<bool> {
        let asked = tailscale_host(target);
        let opened = self.source.open(target.target(), &mut || terminal.check());
        let mut viewer = opened.map_err(closed)?;
        let ended = run_viewer(output, terminal, listener, &mut viewer, asked.as_ref());
        match ended.await? {
            Ended::Over { is_refused } => {
                self.source.resume(viewer)?;
                Ok(is_refused)
            }
            Ended::NoDirect => {
                self.source.resume(viewer)?;
                let machine = address_of(target);
                let machine = machine.as_deref().unwrap_or("<machine>");
                let fix = rdx_words::direct_unavailable(machine);
                writeln!(output, "{fix} {SKIPPED}")?;
                output.flush()?;
                Ok(false)
            }
            Ended::OwnerGone => Err(invalid(rdx_words::APP_CLOSED_LISTENER_STOPPED)),
        }
    }
}

/// What the listener stops with when the app's connection failed: an app that closed, as one
/// the person quits does, says so.
fn closed(error: io::Error) -> io::Error {
    if is_owner_gone(&error) {
        invalid(rdx_words::APP_CLOSED_LISTENER_STOPPED)
    } else {
        error
    }
}

/// What the listener adds when it skips a host it chose.
const SKIPPED: &str = "This hosting instance will be skipped.";

/// The address the listener reached a Tailscale host at, as `rdx update` takes it.
fn address_of(target: &Choice) -> Option<String> {
    match target {
        Choice::Tailscale(candidate) => Some(candidate.address.ip().to_string()),
        Choice::Lan(_) => None,
    }
}

/// Every build that can have the app: a development build, or a macOS release build whose pins
/// name it (`component::has_app`), each test asks first.
#[cfg(all(
    test,
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )
))]
mod tests {
    use super::super::State;
    use super::*;
    use crate::{discovery::Candidate, installed_viewer::messages, owner_client::Connection};
    use rdx_control::{
        client_owner::{
            wire::{self, TerminalCommand as Command, TerminalEvent as Event},
            AttemptKey, AttemptPhase, Owner, RequestId, RequestMode, SelectionId, WatchId,
        },
        ViewerOutcome,
    };
    use std::{
        os::{fd::AsRawFd, unix::net::UnixStream},
        path::PathBuf,
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    /// What a scripted owner says of a managed open once it has bound it.
    type Script = fn(AttemptKey) -> Vec<Event>;

    /// How a scripted owner answers.
    #[derive(Clone, Copy)]
    enum Says {
        /// It binds each open and says the script of it.
        Script(Script),
        /// It closes its connection once it answered the watch's start, as a quitting app does.
        ClosesAfterStart,
        /// It closes its connection on an open, before binding it.
        ClosesOnOpen,
    }

    /// The app's answer that the host offers no Direct session, as its owner gives it.
    fn no_direct(attempt: AttemptKey) -> Vec<Event> {
        let mut said = no_direct_yet(attempt);
        let outcome = ViewerOutcome::Fatal;
        said.push(Event::Ended { attempt, outcome });
        said
    }

    /// That answer, with the end still to come: it comes when the attempt is cancelled.
    fn no_direct_yet(attempt: AttemptKey) -> Vec<Event> {
        let phase = AttemptPhase::Starting;
        let code = wire::ErrorCode::DirectUnavailable;
        vec![Event::Progress { attempt, phase }, Event::Error { code }]
    }

    /// A session that showed the desktop and that the host then ended.
    fn shown_then_ended(attempt: AttemptKey) -> Vec<Event> {
        let phase = AttemptPhase::Active;
        let outcome = ViewerOutcome::RemoteEnded;
        vec![
            Event::Progress { attempt, phase },
            Event::Ended { attempt, outcome },
        ]
    }

    fn row(name: &str) -> DiscoveryRow {
        DiscoveryRow {
            selection: SelectionId::new().unwrap(),
            name: name.into(),
            trust: wire::DiscoveryTrust::Unverified,
            saved: None,
        }
    }

    fn snapshot(watch: WatchId, rows: &[DiscoveryRow]) -> Event {
        Event::DiscoverySnapshot {
            watch,
            rows: rows.to_vec(),
            partial: false,
            cause: None,
            local_network: None,
        }
    }

    /// What the owner says of an open it binds: that it bound it, then `script`.
    fn bound(
        control: &mut Owner,
        request: RequestId,
        mode: RequestMode,
        script: Script,
    ) -> Vec<Event> {
        let now = Instant::now();
        let terminal = control.accept_terminal(now).unwrap();
        let attempt = control.open(terminal, request, mode, now).unwrap();
        let owner = control.incarnation();
        let mut said = vec![Event::Bound { owner, attempt }];
        said.extend(script(attempt));
        said
    }

    /// An owner on the far end of a connection the listener launched, run by a thread: it
    /// answers the start of a watch and each renewal of it with the rows it lists, forgets a
    /// dismissed row, binds an open and says its script, and ends a cancelled attempt. It
    /// returns the target of each open once the connection is closed.
    fn owner(says: Says, mut rows: Vec<DiscoveryRow>) -> (Connection, JoinHandle<Vec<String>>) {
        let mut control = Owner::new().unwrap();
        let (client, mut server) = UnixStream::pair().unwrap();
        let path = PathBuf::from("/unused-synthetic-owner");
        let connection = Connection::for_test(client, control.incarnation(), path);
        let thread = thread::spawn(move || {
            let mut opened = Vec::new();
            while let Ok(command) = wire::read_terminal_command(&mut server) {
                let said = match (command, says) {
                    (Command::DiscoverStart { .. }, Says::ClosesAfterStart) => {
                        let started = snapshot(WatchId::new().unwrap(), &rows);
                        let _ = wire::write_terminal_event(&mut server, &started);
                        return opened;
                    }
                    (Command::DiscoverStart { .. }, _) => {
                        vec![snapshot(WatchId::new().unwrap(), &rows)]
                    }
                    (Command::DiscoverPoll { watch }, _) => vec![snapshot(watch, &rows)],
                    (Command::DiscoverDismiss { selection, .. }, _) => {
                        rows.retain(|row| row.selection != selection);
                        Vec::new()
                    }
                    (Command::Open { target, .. }, Says::ClosesOnOpen) => {
                        opened.push(format!("{target:?}"));
                        return opened;
                    }
                    (
                        Command::Open {
                            request,
                            mode,
                            target,
                            ..
                        },
                        Says::Script(script),
                    ) => {
                        opened.push(format!("{target:?}"));
                        bound(&mut control, request, mode, script)
                    }
                    (
                        Command::OpenObserved {
                            selection, request, ..
                        },
                        Says::Script(script),
                    ) => {
                        opened.push(format!("{selection:?}"));
                        bound(&mut control, request, RequestMode::Managed, script)
                    }
                    (Command::Cancel { attempt }, _) => {
                        let outcome = ViewerOutcome::IntentionalDisconnect;
                        vec![Event::Ended { attempt, outcome }]
                    }
                    _ => Vec::new(),
                };
                for event in &said {
                    if wire::write_terminal_event(&mut server, event).is_err() {
                        return opened;
                    }
                }
            }
            opened
        });
        (connection, thread)
    }

    /// The address of [`tailscale_host`]: the owner accepts only Tailscale addresses for a
    /// Tailscale open.
    fn tailscale_address() -> std::net::Ipv4Addr {
        std::net::Ipv4Addr::new(100, 64, 0, 1)
    }

    fn tailscale_host() -> Choice {
        let address = tailscale_address();
        Choice::Tailscale(Candidate {
            address: std::net::SocketAddr::new(address.into(), 49379),
            name: "Synthetic host".into(),
            host: rdx_session::HostIdentity {
                node: "synthetic-node".into(),
                instance: "a".repeat(64).parse().unwrap(),
            },
        })
    }

    /// The listener's viewers, started in a build that has the app, on an owner that answers
    /// as `says` does and lists `rows`: its owner's thread and the terminal it ran on. The terminal stays alive until `input` is dropped,
    /// as Ctrl-C ends it.
    struct Run {
        viewers: Viewers,
        owner: JoinHandle<Vec<String>>,
        terminal: Terminal,
        input: Option<UnixStream>,
        _reader: UnixStream,
        output: Vec<u8>,
    }

    impl Run {
        fn start(says: Says, rows: Vec<DiscoveryRow>) -> Self {
            let (reader, input) = UnixStream::pair().unwrap();
            let mut terminal = Terminal::fixture(reader.as_raw_fd(), None);
            let mut thread = None;
            let launch = |_: &mut Terminal| {
                let (connection, owner) = owner(says, rows);
                thread = Some(owner);
                InstalledDiscovery::watch_on(connection, None, &mut || Ok(()))
            };
            let installed = || Ok(());
            let viewers = Viewers::start(installed, launch, &mut terminal).unwrap();
            Self {
                viewers,
                owner: thread.unwrap(),
                terminal,
                input: Some(input),
                _reader: reader,
                output: Vec::new(),
            }
        }

        /// What the listener printed since this was last asked.
        fn said(&mut self) -> String {
            String::from_utf8(std::mem::take(&mut self.output)).unwrap()
        }

        /// Joins `target` as the listener does once it chose it.
        async fn join(&mut self, target: &Choice) -> io::Result<bool> {
            let mut listener = Listener::new(State::Active(target.clone()));
            let (output, terminal) = (&mut self.output, &mut self.terminal);
            let joined = self.viewers.join(output, terminal, &mut listener, target);
            tokio::time::timeout(Duration::from_secs(10), joined)
                .await
                .unwrap()
        }

        /// The rows the listener's watch reads now, by name.
        fn watched(&mut self) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let (rows, _) = self.viewers.poll().unwrap();
                if !rows.is_empty() || Instant::now() >= deadline {
                    return rows.into_iter().map(|row| row.name).collect();
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// What the listener says of a host that offers no Direct session, `machine` named as
    /// `rdx update` takes it, before it skips the host.
    fn no_direct_said(machine: &str) -> String {
        format!(
            "This host does not offer Direct sessions. A host offers them when RDX on it is up \
             to date (rdx update {machine}) and it has an H.264 encoder; a Linux host built from \
             source also needs the linux-direct-session feature. This hosting instance will be \
             skipped.\n"
        )
    }

    /// A host that offers no Direct session is skipped with how to fix that on the host,
    /// wherever the host was found: the app's watch is handed back, so the listener goes on
    /// watching on it.
    #[tokio::test]
    async fn a_host_without_direct_sessions_is_skipped_with_how_to_update_it() {
        if !crate::component::has_app() {
            return;
        }
        let address = tailscale_address().to_string();
        for (target, machine) in [
            (tailscale_host(), address.as_str()),
            (Choice::Lan(row("Synthetic LAN host")), "<machine>"),
        ] {
            let rows = vec![row("Seen by the app")];
            let mut run = Run::start(Says::Script(no_direct), rows);
            assert!(!run.join(&target).await.unwrap(), "{machine}");
            assert_eq!(run.said(), no_direct_said(machine), "{machine}");
            assert_eq!(run.watched(), ["Seen by the app"], "{machine}");
        }
    }

    /// The listener watches again once a session on the app ends, on the same connection,
    /// which keeps what the app's watch counted.
    #[tokio::test]
    async fn the_listener_watches_again_once_a_session_ends() {
        if !crate::component::has_app() {
            return;
        }
        let rows = vec![row("Seen by the app")];
        let mut run = Run::start(Says::Script(shown_then_ended), rows);
        run.join(&tailscale_host()).await.unwrap();
        let said = format!(
            "{}\n{}\n",
            messages::DESKTOP_DISPLAYED,
            messages::HOST_ENDED
        );
        assert_eq!(run.said(), said);
        assert_eq!(run.watched(), ["Seen by the app"]);
    }

    /// Ctrl-C that lands between the app's answer that the host offers no Direct session and
    /// the end of that attempt stops the listener without a word.
    #[tokio::test]
    async fn ctrl_c_after_an_answer_without_direct_sessions_says_nothing_more() {
        if !crate::component::has_app() {
            return;
        }
        let mut run = Run::start(Says::Script(no_direct_yet), Vec::new());
        let input = run.input.take().unwrap();
        let ctrl_c = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            drop(input);
        });
        run.join(&tailscale_host()).await.unwrap();
        ctrl_c.join().unwrap();
        assert!(!run.terminal.alive);
        assert_eq!(run.said(), "");
    }

    /// An app that closes while nothing runs on it, as one the person quits does, stops the
    /// listener with that, whether it closes under the watch or under a join it had not bound
    /// yet: there is nothing left to watch on.
    #[tokio::test]
    async fn an_app_that_closes_stops_the_listener() {
        if !crate::component::has_app() {
            return;
        }
        let stopped = "RDX closed; listener stopped.";
        for says in [Says::ClosesAfterStart, Says::ClosesOnOpen] {
            let mut run = Run::start(says, Vec::new());
            let ended = if matches!(says, Says::ClosesAfterStart) {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !run.owner.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                run.viewers.poll().map(drop)
            } else {
                run.join(&tailscale_host()).await.map(drop)
            };
            let error = ended.expect_err("the listener went on");
            assert_eq!(error.to_string(), stopped, "{}", run.said());
        }
    }
}
