//! The socket rule and the lookup's choice, with real folders and sockets and a stand-in
//! server. The tests run as an ordinary account, which cannot be root: they show what is
//! refused, and for what is accepted they name this account as the one the rule trusts.
//! That a real daemon of root's is accepted is a check on hardware. No test connects to the
//! Tailscale of the computer it runs on.

use super::{Rule, ROOT, SYSTEM_GROUPS};
use crate::{
    tailscale::{
        api::stand_in::{ok, refusal, Question, StandIn, Step},
        local::{
            choose, EndpointRefusal, LocalTailscale, NoAnswer, NoLocalTailscale, Peers, Proto,
            Subject, TailscaleBackend, TailscaleSource,
        },
        lookup::{
            fixture::{chmod, group, me, Fixture, STAFF_GID},
            Reason, Thing, Walk,
        },
        Authority, TailscaleProgram, Unverified,
    },
    Error,
};
use std::{
    cell::Cell,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

const STATUS: &[u8] = br#"{"BackendState":"Running","Self":{"ID":"host-fixture","UserID":7,"TailscaleIPs":["192.0.2.1"]}}"#;

/// One test's folders: `run`, where a daemon's socket would be, and a `tailscale` program
/// that leaves a mark when it is run.
struct Bench {
    fixture: Fixture,
    run: PathBuf,
    program: PathBuf,
    is_looked_for: Cell<bool>,
}

impl Bench {
    fn new() -> Self {
        let fixture = Fixture::new();
        let run = fixture.folder("run", 0o755);
        fixture.folder("bin", 0o755);
        let program = fixture.0.join("bin/tailscale");
        std::fs::write(&program, "#!/bin/sh\n: > \"${0%/*}/ran\"\nexit 1\n").unwrap();
        chmod(&program, 0o755);
        Self {
            fixture,
            run,
            program,
            is_looked_for: Cell::new(false),
        }
    }

    fn socket(&self) -> PathBuf {
        self.run.join("s")
    }

    /// A stand-in daemon on the socket.
    fn daemon(&self, script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static) -> StandIn {
        StandIn::start_at(&self.socket(), script)
    }

    /// The rule as it is for a daemon this account runs: the whole of the system's rule,
    /// with this account where the system's is.
    fn rule(&self) -> Rule {
        Rule {
            socket: self.socket(),
            app: Vec::new(),
            port_link: self.fixture.0.join("Library/ipnport"),
            account: me(),
            socket_owner: me(),
            server: me(),
            app_store_enabled: false,
        }
    }

    /// The lookup with `rule` for its endpoint and this bench's program for its command.
    /// The endpoint is looked at away from the test's thread, which the stand-in daemon
    /// answers on and the lookup waits on.
    async fn find(&self, rule: &Rule) -> Result<TailscaleBackend, NoLocalTailscale> {
        let rule = rule.clone();
        let endpoint = tokio::task::spawn_blocking(move || rule.endpoint());
        choose(endpoint.await.unwrap(), || {
            self.is_looked_for.set(true);
            Ok(TailscaleProgram(self.program.clone()))
        })
    }

    /// Whether the command was looked for, or run.
    fn command_was_touched(&self) -> bool {
        self.is_looked_for.get() || self.fixture.0.join("bin/ran").exists()
    }
}

/// Whether the lookup chose the command, and this bench's.
fn is_the_command(found: &Result<TailscaleBackend, NoLocalTailscale>, program: &Path) -> bool {
    matches!(found, Ok(TailscaleBackend::Cli(chosen)) if chosen == &TailscaleProgram(program.to_owned()))
}

#[tokio::test]
async fn a_mac_where_no_daemon_listens_on_the_socket_is_asked_through_the_command() {
    let bench = Bench::new();
    let found = bench.find(&bench.rule()).await;
    assert!(is_the_command(&found, &bench.program));
    let source = found.ok().map(|found| found.source());
    assert_eq!(source, Some(TailscaleSource::Cli));
    assert_eq!(TailscaleSource::Cli.line(), "tailscale source=cli");
    // What a daemon that stopped leaves behind: a socket nothing listens on.
    drop(std::os::unix::net::UnixListener::bind(bench.socket()).unwrap());
    assert!(bench.socket().exists());
    assert!(is_the_command(
        &bench.find(&bench.rule()).await,
        &bench.program
    ));
    // Something at the name that no daemon answers on.
    std::fs::remove_file(bench.socket()).unwrap();
    std::fs::write(bench.socket(), "").unwrap();
    assert!(is_the_command(
        &bench.find(&bench.rule()).await,
        &bench.program
    ));
}

/// Each row is an endpoint that is there and fails its check. Tailscale is then refused for
/// the reason of the row, and the command is neither looked for nor run: it would talk to
/// that same socket without checking it. Nothing is sent to the server either.
#[tokio::test]
async fn an_endpoint_that_fails_its_check_refuses_tailscale_and_the_command_is_never_run() {
    type Change = fn(&Bench, &mut Rule);
    let rows: [(&str, Change, EndpointRefusal); 6] = [
        (
            "a folder everyone may write to",
            |bench, _| chmod(&bench.run, 0o757),
            EndpointRefusal::Writable,
        ),
        (
            "a folder a group other than the system's may write to",
            |bench, _| {
                chmod(&bench.run, 0o775);
                group(&bench.run, STAFF_GID);
            },
            EndpointRefusal::Writable,
        ),
        (
            "a folder of another account",
            |_, rule| rule.account = me() + 1,
            EndpointRefusal::Owner,
        ),
        (
            "a folder that cannot be looked into",
            |bench, _| chmod(&bench.run, 0o000),
            EndpointRefusal::Unchecked,
        ),
        (
            "a socket that is not root's",
            |_, rule| rule.socket_owner = ROOT,
            EndpointRefusal::Owner,
        ),
        (
            "a server that does not run as root",
            |_, rule| rule.server = ROOT,
            EndpointRefusal::Server,
        ),
    ];
    for (name, change, refusal) in rows {
        let bench = Bench::new();
        let daemon = bench.daemon(|_| vec![Step::Send(ok(STATUS))]);
        let mut rule = bench.rule();
        change(&bench, &mut rule);
        let found = bench.find(&rule).await.err();
        assert_eq!(found, Some(NoLocalTailscale::Endpoint(refusal)), "{name}");
        assert!(!bench.command_was_touched(), "{name}");
        assert!(daemon.questions().is_empty(), "{name}");
        // So that the folders can be removed again.
        chmod(&bench.run, 0o755);
    }
}

/// The folder macOS keeps sockets in is root's and open to its `daemon` group. The walk to
/// the daemon's socket passes it, which the walk to a program would not: this is the one
/// place where the two differ, and without it every Mac's endpoint would be refused. The
/// name is one that leads to the folder itself, so the walk says it found no socket and
/// names no fault on the way.
#[test]
fn the_folder_macos_keeps_sockets_in_is_passed_with_its_daemon_group() {
    let run = Path::new("/var/run");
    let stopped = |groups: &'static [u32]| Walk::reach(run, me(), groups).err();
    let at_the_folder = Some((PathBuf::from("/private/var/run"), Reason::NotAProgram));
    assert_eq!(stopped(&SYSTEM_GROUPS), at_the_folder);
    let by_its_group = Some((
        PathBuf::from("/private/var/run"),
        Reason::Group(Thing::Folder),
    ));
    assert_eq!(
        stopped(&[crate::tailscale::lookup::ADMIN_GID]),
        by_its_group
    );
}

/// A verified daemon that answers the lookup's question is the one that is asked from then
/// on. A question it answers with something that is no answer has none, and nothing is
/// asked of the command in its place.
#[tokio::test]
async fn a_verified_daemon_that_answers_is_asked_alone_also_where_it_gives_no_answer() {
    let bench = Bench::new();
    let _daemon = bench.daemon(|question| {
        if question.target.starts_with("/localapi/v0/status") {
            vec![Step::Send(ok(STATUS))]
        } else {
            vec![Step::Send(
                b"neither a reply nor an answer\r\n\r\n".to_vec(),
            )]
        }
    });
    let found = match bench.find(&bench.rule()).await {
        Ok(found) => found,
        Err(none) => panic!("the endpoint was not selected: {none:?}"),
    };
    assert_eq!(found.source(), TailscaleSource::Api);
    assert_eq!(found.source().line(), "tailscale source=api");
    let tailscale = found.into_local();
    let local: IpAddr = "192.0.2.1".parse().unwrap();
    let peer: SocketAddr = "192.0.2.2:49152".parse().unwrap();
    let about_the_peer = tailscale.whois(Proto::Tcp, Subject::Socket(peer)).await;
    assert_eq!(about_the_peer.err(), Some(NoAnswer::DaemonUnavailable));
    let authority = Authority::asking(tailscale);
    let admission = authority.verify_addresses(local, peer).await;
    assert_eq!(
        admission.err(),
        Some(Unverified::Unanswered(Error::DaemonUnavailable))
    );
    assert!(!bench.command_was_touched());
}

#[tokio::test]
async fn a_daemon_that_does_not_answer_the_lookups_question_leaves_the_command_to_ask() {
    let bench = Bench::new();
    let daemon = bench.daemon(|_| vec![Step::Send(refusal(500, "Internal Server Error"))]);
    assert!(is_the_command(
        &bench.find(&bench.rule()).await,
        &bench.program
    ));
    // The lookup's one question, and no other.
    assert_eq!(daemon.questions().len(), 1);
}

/// With Tailscale.app installed its own program is asked, as it was, and a daemon's socket
/// beside it is left alone. One that fails its check still refuses Tailscale.
#[tokio::test]
async fn beside_tailscale_app_a_daemon_is_not_asked_and_a_refused_socket_still_refuses() {
    let bench = Bench::new();
    let daemon = bench.daemon(|_| vec![Step::Send(ok(STATUS))]);
    let mut rule = bench.rule();
    rule.app = vec![bench.fixture.program("Tailscale", 0o755)];
    assert!(is_the_command(&bench.find(&rule).await, &bench.program));
    assert!(daemon.questions().is_empty());
    chmod(&bench.run, 0o757);
    let found = bench.find(&rule).await.err();
    let writable = NoLocalTailscale::Endpoint(EndpointRefusal::Writable);
    assert_eq!(found, Some(writable));
}

/// The standalone Tailscale.app publishes a port in a link that outlives the app, and
/// Tailscale's own command dials that port without checking who listens. So a Mac with the
/// link and without the app is refused Tailscale where the command would be asked, and the
/// command is neither looked for nor run. The link's target here leads nowhere and is never
/// read. With the app installed, and with a verified daemon selected, nothing changes.
#[tokio::test]
async fn a_port_an_uninstalled_tailscale_app_left_refuses_tailscale_where_the_command_would_be_asked(
) {
    let leftover = NoLocalTailscale::Endpoint(EndpointRefusal::Leftover);
    let publish = |bench: &Bench| {
        bench.fixture.folder("Library", 0o755);
        bench.fixture.link("Library/ipnport", "49152");
    };

    let bench = Bench::new();
    publish(&bench);
    assert_eq!(bench.find(&bench.rule()).await.err(), Some(leftover));
    assert!(!bench.command_was_touched());
    // A socket that nothing listens on leaves the command to be asked just the same.
    drop(std::os::unix::net::UnixListener::bind(bench.socket()).unwrap());
    let leftover = NoLocalTailscale::Endpoint(EndpointRefusal::Leftover);
    assert_eq!(bench.find(&bench.rule()).await.err(), Some(leftover));
    assert!(!bench.command_was_touched());
    // Tailscale.app is installed: its own program is asked, as before.
    let mut with_app = bench.rule();
    with_app.app = vec![bench.fixture.program("Tailscale", 0o755)];
    assert!(is_the_command(&bench.find(&with_app).await, &bench.program));

    // A verified daemon that answers is selected, and the command is never asked.
    let bench = Bench::new();
    publish(&bench);
    let _daemon = bench.daemon(|_| vec![Step::Send(ok(STATUS))]);
    let found = bench.find(&bench.rule()).await;
    assert_eq!(
        found.ok().map(|found| found.source()),
        Some(TailscaleSource::Api)
    );
    assert!(!bench.command_was_touched());
}

#[test]
fn the_refusal_for_leftover_files_says_what_was_found_and_what_corrects_it() {
    assert_eq!(
        EndpointRefusal::Leftover.to_string(),
        "RDX does not use the local Tailscale's own endpoint: an uninstalled Tailscale app \
         left the files that publish it, and nothing shows who answers there now. Tailscale \
         stays unavailable until the app is installed again or the folder /Library/Tailscale \
         is removed."
    );
}

/// The rule is put to every new connection and not once at the lookup: an endpoint that
/// stops passing gives no answer from then on, and the command is not asked in its place.
#[tokio::test]
async fn every_new_connection_is_verified_again_and_a_failure_is_no_answer() {
    let bench = Bench::new();
    // The server closes after every reply, so that each question needs a new connection.
    let head = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        STATUS.len()
    );
    let closing = [head.as_bytes(), STATUS].concat();
    let daemon = bench.daemon(move |_| vec![Step::Send(closing.clone())]);
    let tailscale: Arc<dyn LocalTailscale> = match bench.find(&bench.rule()).await {
        Ok(TailscaleBackend::Api(tailscale)) => tailscale,
        Ok(TailscaleBackend::Cli(_)) => panic!("the command was chosen"),
        Err(none) => panic!("the endpoint was not selected: {none:?}"),
    };
    let status = |tailscale: Arc<dyn LocalTailscale>| async move {
        let answer = tailscale.status(Peers::Omitted).await;
        answer.map(|answer| answer.as_bytes().to_vec())
    };
    assert_eq!(status(tailscale.clone()).await, Ok(STATUS.to_vec()));
    chmod(&bench.run, 0o757);
    let asked = daemon.questions().len();
    assert_eq!(
        status(tailscale.clone()).await,
        Err(NoAnswer::DaemonUnavailable)
    );
    assert_eq!(daemon.questions().len(), asked);
    assert!(!bench.command_was_touched());
    // Once the fault is corrected the next connection passes again.
    chmod(&bench.run, 0o755);
    assert_eq!(status(tailscale).await, Ok(STATUS.to_vec()));
}

#[test]
fn app_store_proof_name_parsing_validates_port_and_token() {
    assert_eq!(
        super::parse_app_store_proof_name("sameuserproof-41234-deadbeef01"),
        Some((41234, "deadbeef01".to_owned()))
    );
    assert_eq!(
        super::parse_app_store_proof_name("sameuserproof-0-abc"),
        None
    );
    assert_eq!(
        super::parse_app_store_proof_name("sameuserproof-41234-"),
        None
    );
    assert_eq!(
        super::parse_app_store_proof_name("sameuserproof-41234-bad\rtoken"),
        None
    );
    assert_eq!(super::parse_app_store_proof_name("other-41234-abc"), None);
}

#[tokio::test]
async fn pcblist64_identifies_live_loopback_listener_and_client_uid() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let table = super::read_pcblist64().unwrap();
    assert_eq!(
        super::listener_uid_in_pcblist64(&table, port),
        Ok(Some(me()))
    );

    let client = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (_accepted, _) = listener.accept().await.unwrap();
    let client_port = client.local_addr().unwrap().port();
    let after = super::read_pcblist64().unwrap();
    assert_eq!(
        super::peer_uid_in_pcblist64(&after, client_port, port),
        Ok(Some(me()))
    );
}

#[tokio::test]
async fn standalone_ipnport_verifies_pcblist64_and_falls_back_to_ro_proof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (proof_prefix, expected_auth) in [
        ("sameuserproof", "Authorization: Basic OnJ3LXRva2Vu\r\n"),
        ("sameuserproof-ro", "Authorization: Basic OnJvLXRva2Vu\r\n"),
    ] {
        let bench = Bench::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        bench.fixture.folder("Library", 0o755);
        bench.fixture.link("Library/ipnport", &port.to_string());
        let token_val = if proof_prefix == "sameuserproof" {
            "rw-token"
        } else {
            "ro-token"
        };
        let proof_path = bench
            .fixture
            .0
            .join(format!("Library/{proof_prefix}-{port}"));
        std::fs::write(&proof_path, format!("{token_val}\n")).unwrap();
        chmod(&proof_path, 0o644);

        let seen_auth = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_auth);
        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = Arc::clone(&seen_clone);
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut byte = [0u8; 1];
                    while !req.ends_with(b"\r\n\r\n") {
                        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        req.push(byte[0]);
                    }
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&req).into_owned());
                    let _ = stream.write_all(&ok(STATUS)).await;
                });
            }
        });

        let mut rule = bench.rule();
        rule.app = vec![bench.fixture.program("Tailscale", 0o755)];
        let found = bench.find(&rule).await.unwrap();
        assert_eq!(found.source(), TailscaleSource::Api);
        let local = found.into_local();
        let answer = local.status(Peers::Omitted).await.unwrap();
        assert_eq!(answer.as_bytes(), STATUS);
        let captured = seen_auth.lock().unwrap().clone();
        assert!(captured.iter().all(|req| req.contains(expected_auth)));

        let mut wrong_uid_rule = rule.clone();
        wrong_uid_rule.server = ROOT;
        let refused = bench.find(&wrong_uid_rule).await.err();
        assert_eq!(
            refused,
            Some(NoLocalTailscale::Endpoint(EndpointRefusal::Server))
        );
        server_task.abort();
    }
}
