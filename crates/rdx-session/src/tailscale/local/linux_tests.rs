use super::{Lookup, FALLBACK_SOCKET, PRIMARY_SOCKET, ROOT};
use crate::{
    access::{self, Denial, Origin, Refusal, CAPABILITY},
    tailscale::{
        api::stand_in::{ok, refusal, Question, StandIn, Step},
        local::{
            choose, EndpointRefusal, LocalTailscale, NoAnswer, NoLocalTailscale, Peers, Proto,
            Subject, TailscaleBackend, TailscaleSource,
        },
        lookup::fixture::{chmod, group, me, ordinary_gid, Fixture},
        Authority, TailscaleProgram, Unverified,
    },
    Error,
};
use std::{
    cell::Cell,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const STATUS: &[u8] = br#"{"BackendState":"Running","Self":{"ID":"host-fixture","UserID":7,"TailscaleIPs":["192.0.2.1"]}}"#;
const WHOIS_LOCAL: &[u8] = br#"{"Node":{"StableID":"host-fixture","User":7,"Addresses":["192.0.2.1/32"],"MachineAuthorized":true},"UserProfile":{"ID":7},"CapMap":null}"#;
const WHOIS_GRANTED: &[u8] = br#"{"Node":{"StableID":"peer-fixture","User":7,"Addresses":["192.0.2.2/32"],"MachineAuthorized":true},"UserProfile":{"ID":7},"CapMap":{"getrdx.io/cap/rdx":[]}}"#;
const WHOIS_NO_CAP: &[u8] = br#"{"Node":{"StableID":"peer-fixture","User":7,"Addresses":["192.0.2.2/32"],"MachineAuthorized":true},"UserProfile":{"ID":7},"CapMap":null}"#;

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
        self.run.join("tailscaled.sock")
    }

    fn daemon(&self, script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static) -> StandIn {
        StandIn::start_at(&self.socket(), script)
    }

    fn lookup(&self) -> Lookup {
        Lookup {
            candidates: vec![self.socket()],
            account: me(),
            socket_owner: me(),
            server: me(),
        }
    }

    async fn find(&self, lookup: &Lookup) -> Result<TailscaleBackend, NoLocalTailscale> {
        let lookup = lookup.clone();
        let endpoint = tokio::task::spawn_blocking(move || lookup.endpoint());
        choose(endpoint.await.unwrap(), || {
            self.is_looked_for.set(true);
            Ok(TailscaleProgram(self.program.clone()))
        })
    }

    fn command_was_touched(&self) -> bool {
        self.is_looked_for.get() || self.fixture.0.join("bin/ran").exists()
    }
}

fn is_the_command(found: &Result<TailscaleBackend, NoLocalTailscale>, program: &Path) -> bool {
    matches!(found, Ok(TailscaleBackend::Cli(chosen)) if chosen == &TailscaleProgram(program.to_owned()))
}

#[test]
fn system_lookup_requires_root_and_uses_standard_linux_socket_paths() {
    let system = Lookup::system();
    assert_eq!(
        system.candidates,
        vec![
            PathBuf::from(PRIMARY_SOCKET),
            PathBuf::from(FALLBACK_SOCKET),
        ]
    );
    assert_eq!(system.account, ROOT);
    assert_eq!(system.socket_owner, ROOT);
    assert_eq!(system.server, ROOT);
}

#[tokio::test]
async fn missing_stale_non_socket_or_dangling_link_falls_back_to_command() {
    let bench = Bench::new();
    let found = bench.find(&bench.lookup()).await;
    assert!(is_the_command(&found, &bench.program));
    assert_eq!(found.ok().map(|b| b.source()), Some(TailscaleSource::Cli));
    assert_eq!(TailscaleSource::Cli.line(), "tailscale source=cli");

    drop(std::os::unix::net::UnixListener::bind(bench.socket()).unwrap());
    assert!(bench.socket().exists());
    assert!(is_the_command(
        &bench.find(&bench.lookup()).await,
        &bench.program
    ));

    std::fs::remove_file(bench.socket()).unwrap();
    std::fs::write(bench.socket(), "").unwrap();
    assert!(is_the_command(
        &bench.find(&bench.lookup()).await,
        &bench.program
    ));

    std::fs::remove_file(bench.socket()).unwrap();
    bench.fixture.link("run/tailscaled.sock", "missing.sock");
    assert!(is_the_command(
        &bench.find(&bench.lookup()).await,
        &bench.program
    ));
}

#[tokio::test]
async fn refused_endpoint_fails_closed_without_running_command_or_touching_server() {
    type Change = fn(&Bench, &mut Lookup);
    let rows: [(&str, Change, EndpointRefusal); 8] = [
        (
            "world-writable parent directory",
            |bench, _| chmod(&bench.run, 0o757),
            EndpointRefusal::Writable,
        ),
        (
            "group-writable parent directory",
            |bench, _| {
                chmod(&bench.run, 0o775);
                group(&bench.run, ordinary_gid());
            },
            EndpointRefusal::Writable,
        ),
        (
            "directory owned by another account",
            |_, lookup| lookup.account = me() + 1,
            EndpointRefusal::Owner,
        ),
        (
            "unreadable parent directory",
            |bench, _| chmod(&bench.run, 0o000),
            EndpointRefusal::Unchecked,
        ),
        (
            "symlink pointing into world-writable directory",
            |bench, lookup| {
                let open = bench.fixture.folder("open", 0o757);
                let link_dir = bench.fixture.folder("via", 0o755);
                let target = open.join("s");
                std::os::unix::fs::symlink(bench.socket(), &target).unwrap();
                let entry = link_dir.join("tailscaled.sock");
                std::os::unix::fs::symlink(&target, &entry).unwrap();
                lookup.candidates = vec![entry];
            },
            EndpointRefusal::Writable,
        ),
        (
            "symlink loop",
            |bench, lookup| {
                let a = bench.fixture.link("a", "b");
                bench.fixture.link("b", "a");
                lookup.candidates = vec![a];
            },
            EndpointRefusal::Unchecked,
        ),
        (
            "socket not owned by root",
            |_, lookup| lookup.socket_owner = ROOT,
            EndpointRefusal::Owner,
        ),
        (
            "peer credentials not root",
            |_, lookup| lookup.server = ROOT,
            EndpointRefusal::Server,
        ),
    ];
    for (name, change, expected) in rows {
        let bench = Bench::new();
        let daemon = bench.daemon(|_| vec![Step::Send(ok(STATUS))]);
        let mut lookup = bench.lookup();
        change(&bench, &mut lookup);
        let found = bench.find(&lookup).await.err();
        assert_eq!(found, Some(NoLocalTailscale::Endpoint(expected)), "{name}");
        assert!(!bench.command_was_touched(), "{name}");
        assert!(daemon.questions().is_empty(), "{name}");
        chmod(&bench.run, 0o755);
    }
}

#[tokio::test]
async fn verified_socket_is_selected_and_preserves_access_rule_invariants() {
    let bench = Bench::new();
    let grant_mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let mode_for_daemon = Arc::clone(&grant_mode);
    let _daemon = bench.daemon(move |question| {
        if question.target.starts_with("/localapi/v0/status") {
            vec![Step::Send(ok(STATUS))]
        } else if question.target.contains("addr=192.0.2.1")
            && !question.target.contains("addr=192.0.2.2")
        {
            vec![Step::Send(ok(WHOIS_LOCAL))]
        } else {
            match mode_for_daemon.load(std::sync::atomic::Ordering::Acquire) {
                0 => vec![Step::Send(ok(WHOIS_GRANTED))],
                1 => vec![Step::Send(ok(WHOIS_NO_CAP))],
                _ => vec![Step::Send(b"malformed\r\n\r\n".to_vec())],
            }
        }
    });

    let found = match bench.find(&bench.lookup()).await {
        Ok(found) => found,
        Err(none) => panic!("endpoint was not selected: {none:?}"),
    };
    assert_eq!(found.source(), TailscaleSource::Api);
    assert_eq!(found.source().line(), "tailscale source=api");

    let tailscale = found.into_local();
    let local: IpAddr = "192.0.2.1".parse().unwrap();
    let peer: SocketAddr = "192.0.2.2:49152".parse().unwrap();
    let authority = Authority::asking(tailscale.clone());

    let verified = authority
        .verify_addresses(local, peer)
        .await
        .expect("verified same-owner peer");
    assert_eq!(CAPABILITY, "getrdx.io/cap/rdx");
    assert_eq!(
        access::decide(Origin::AnotherDevice, verified.peer.capability),
        Ok(())
    );

    grant_mode.store(1, std::sync::atomic::Ordering::Release);
    let without_cap = authority
        .verify_addresses(local, peer)
        .await
        .expect("identity verified without capability");
    assert_eq!(
        access::decide(Origin::AnotherDevice, without_cap.peer.capability),
        Err(Denial::Device(Refusal::NotGranted))
    );

    grant_mode.store(2, std::sync::atomic::Ordering::Release);
    assert_eq!(
        tailscale
            .whois(Proto::Tcp, Subject::Socket(peer))
            .await
            .err(),
        Some(NoAnswer::DaemonUnavailable)
    );
    assert_eq!(
        authority.verify_addresses(local, peer).await.err(),
        Some(Unverified::Unanswered(Error::DaemonUnavailable))
    );
    assert!(!bench.command_was_touched());
}

#[tokio::test]
async fn unanswered_daemon_falls_back_to_command() {
    let bench = Bench::new();
    let daemon = bench.daemon(|_| vec![Step::Send(refusal(500, "Internal Server Error"))]);
    assert!(is_the_command(
        &bench.find(&bench.lookup()).await,
        &bench.program
    ));
    assert_eq!(daemon.questions().len(), 1);
}

#[tokio::test]
async fn fallback_candidate_and_safe_symlink_walk_behave_fail_closed() {
    let bench = Bench::new();
    let _daemon = bench.daemon(|_| vec![Step::Send(ok(STATUS))]);

    let missing_primary = bench.fixture.0.join("missing/tailscaled.sock");
    let mut lookup = bench.lookup();
    lookup.candidates = vec![missing_primary.clone(), bench.socket()];
    let found = bench.find(&lookup).await;
    assert_eq!(found.ok().map(|b| b.source()), Some(TailscaleSource::Api));
    assert!(!bench.command_was_touched());

    let var = bench.fixture.folder("var", 0o755);
    bench.fixture.link("var/run", "../run");
    let via_symlink = var.join("run/tailscaled.sock");
    lookup.candidates = vec![via_symlink];
    let found = bench.find(&lookup).await;
    assert_eq!(found.ok().map(|b| b.source()), Some(TailscaleSource::Api));
    assert!(!bench.command_was_touched());

    let bad_dir = bench.fixture.folder("bad", 0o757);
    let bad_sock = bad_dir.join("tailscaled.sock");
    std::fs::write(&bad_sock, "").unwrap();
    lookup.candidates = vec![bad_sock, bench.socket()];
    assert_eq!(
        bench.find(&lookup).await.err(),
        Some(NoLocalTailscale::Endpoint(EndpointRefusal::Writable))
    );
    assert!(!bench.command_was_touched());

    let bench_stale = Bench::new();
    drop(std::os::unix::net::UnixListener::bind(bench_stale.socket()).unwrap());
    let var_stale = bench_stale.fixture.folder("var", 0o755);
    bench_stale.fixture.link("var/run", "../run");
    let mut stale_lookup = bench_stale.lookup();
    stale_lookup.candidates = vec![bench_stale.socket(), var_stale.join("run/tailscaled.sock")];
    assert!(is_the_command(
        &bench_stale.find(&stale_lookup).await,
        &bench_stale.program
    ));
}

#[tokio::test]
async fn every_new_connection_re_verifies_path_and_recovers_when_corrected() {
    let bench = Bench::new();
    let head = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        STATUS.len()
    );
    let closing = [head.as_bytes(), STATUS].concat();
    let daemon = bench.daemon(move |_| vec![Step::Send(closing.clone())]);
    let tailscale: Arc<dyn LocalTailscale> = match bench.find(&bench.lookup()).await {
        Ok(TailscaleBackend::Api(tailscale)) => tailscale,
        Ok(TailscaleBackend::Cli(_)) => panic!("command was chosen"),
        Err(none) => panic!("endpoint was not selected: {none:?}"),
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
    chmod(&bench.run, 0o755);
    assert_eq!(status(tailscale).await, Ok(STATUS.to_vec()));
}

#[tokio::test]
async fn watch_ipn_bus_ticks_on_linux_api_backend() {
    let bench = Bench::new();
    let _daemon = bench.daemon(|question| {
        if question.target.starts_with("/localapi/v0/watch-ipn-bus") {
            let line = b"{\"State\":6}\n";
            let chunk = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                line.len()
            );
            let mut reply = chunk.into_bytes();
            reply.extend_from_slice(line);
            reply.extend_from_slice(b"\r\n");
            vec![Step::Send(reply), Step::Wait(Duration::from_secs(5))]
        } else {
            vec![Step::Send(ok(STATUS))]
        }
    });
    let tailscale = match bench.find(&bench.lookup()).await {
        Ok(TailscaleBackend::Api(tailscale)) => tailscale,
        Ok(TailscaleBackend::Cli(_)) => panic!("command was chosen"),
        Err(none) => panic!("endpoint was not selected: {none:?}"),
    };
    let mut changes = tailscale.changes();
    tokio::time::timeout(Duration::from_secs(2), changes.changed())
        .await
        .expect("watch-ipn-bus delivered a tick on Linux");
}
