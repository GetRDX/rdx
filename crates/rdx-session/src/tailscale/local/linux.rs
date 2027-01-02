use super::{ApiEndpoint, EndpointRefusal};
use crate::tailscale::{
    api::{self, ApiTailscale, Connected, Connecting, Connector, NoConnection},
    lookup::{Reason, Walk},
};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
    sync::Arc,
};
use tokio::net::UnixStream;

const SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
const ROOT: u32 = 0;
const NO_GROUPS: [u32; 0] = [];

pub(super) fn api_endpoint() -> ApiEndpoint {
    Rule::system().endpoint()
}

#[derive(Clone)]
struct Rule {
    socket: PathBuf,
    account: u32,
    socket_owner: u32,
    server: u32,
}

type Unused = Option<EndpointRefusal>;

impl Rule {
    fn system() -> Self {
        Self {
            socket: PathBuf::from(SOCKET),
            account: ROOT,
            socket_owner: ROOT,
            server: ROOT,
        }
    }

    fn endpoint(&self) -> ApiEndpoint {
        if let Err(unused) = self.trusted_socket() {
            return unused.map_or(ApiEndpoint::NotSelected, ApiEndpoint::Refused);
        }
        let rule = self.clone();
        let asked = api::at_lookup(api::LOOKUP_WAIT, async move {
            let server = rule.verified().await?;
            Ok::<bool, Unused>(api::answers(Connected::new(server), api::LOOKUP_WAIT).await)
        });
        match asked {
            Some(Ok(true)) => ApiEndpoint::Selected(Arc::new(ApiTailscale::new(self.clone()))),
            Some(Err(Some(refused))) => ApiEndpoint::Refused(refused),
            Some(Ok(false) | Err(None)) | None => ApiEndpoint::NotSelected,
        }
    }

    fn trusted_socket(&self) -> Result<PathBuf, Unused> {
        let is_missing = fs::symlink_metadata(&self.socket)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        if is_missing {
            return Err(None);
        }
        let (_, socket, found) = Walk::reach(&self.socket, self.account, &NO_GROUPS)
            .map_err(|(_, reason)| unused_for(reason))?;
        if !found.file_type().is_socket() {
            return Err(None);
        }
        if found.uid() != self.socket_owner {
            return Err(Some(EndpointRefusal::Owner));
        }
        Ok(socket)
    }

    async fn verified(&self) -> Result<UnixStream, Unused> {
        let socket = self.trusted_socket()?;
        let stream = UnixStream::connect(&socket).await.map_err(|_| None)?;
        let server = stream
            .peer_cred()
            .map_err(|_| Some(EndpointRefusal::Unchecked))?;
        if server.uid() != self.server {
            return Err(Some(EndpointRefusal::Server));
        }
        Ok(stream)
    }
}

fn unused_for(reason: Reason) -> Unused {
    match reason {
        Reason::Owner(_) => Some(EndpointRefusal::Owner),
        Reason::Group(_) | Reason::Everyone(_) | Reason::Acl(_) => Some(EndpointRefusal::Writable),
        Reason::TooManyLinks | Reason::Unreadable => Some(EndpointRefusal::Unchecked),
        Reason::Dangling | Reason::NotAProgram => None,
    }
}

impl Connector for Rule {
    type Stream = UnixStream;

    fn connect(&self) -> Connecting<'_, UnixStream> {
        Box::pin(async {
            let verified = self.verified().await;
            verified.map(Connected::new).map_err(|_| NoConnection)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Rule, ROOT};
    use crate::{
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

        fn daemon(
            &self,
            script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static,
        ) -> StandIn {
            StandIn::start_at(&self.socket(), script)
        }

        fn rule(&self) -> Rule {
            Rule {
                socket: self.socket(),
                account: me(),
                socket_owner: me(),
                server: me(),
            }
        }

        async fn find(&self, rule: &Rule) -> Result<TailscaleBackend, NoLocalTailscale> {
            let rule = rule.clone();
            let endpoint = tokio::task::spawn_blocking(move || rule.endpoint());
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

    #[tokio::test]
    async fn missing_stale_or_non_socket_endpoint_falls_back_to_cli() {
        let bench = Bench::new();
        let found = bench.find(&bench.rule()).await;
        assert!(is_the_command(&found, &bench.program));
        assert_eq!(found.ok().map(|b| b.source()), Some(TailscaleSource::Cli));

        drop(std::os::unix::net::UnixListener::bind(bench.socket()).unwrap());
        assert!(bench.socket().exists());
        assert!(is_the_command(
            &bench.find(&bench.rule()).await,
            &bench.program
        ));

        std::fs::remove_file(bench.socket()).unwrap();
        std::fs::write(bench.socket(), "").unwrap();
        assert!(is_the_command(
            &bench.find(&bench.rule()).await,
            &bench.program
        ));
    }

    #[tokio::test]
    async fn failed_endpoint_verification_refuses_fail_closed_without_cli_fallback() {
        type Change = fn(&Bench, &mut Rule);
        let rows: [(&str, Change, EndpointRefusal); 6] = [
            (
                "world writable dir",
                |bench, _| chmod(&bench.run, 0o757),
                EndpointRefusal::Writable,
            ),
            (
                "group writable dir",
                |bench, _| {
                    chmod(&bench.run, 0o775);
                    group(&bench.run, ordinary_gid());
                },
                EndpointRefusal::Writable,
            ),
            (
                "other account dir",
                |_, rule| rule.account = me() + 1,
                EndpointRefusal::Owner,
            ),
            (
                "unreadable dir",
                |bench, _| chmod(&bench.run, 0o000),
                EndpointRefusal::Unchecked,
            ),
            (
                "non-root socket owner",
                |_, rule| rule.socket_owner = ROOT,
                EndpointRefusal::Owner,
            ),
            (
                "non-root peer cred",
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
            chmod(&bench.run, 0o755);
        }
    }

    #[tokio::test]
    async fn verified_linux_daemon_is_selected_and_serves_bus_without_cli() {
        let bench = Bench::new();
        let _daemon = bench.daemon(|question| {
            if question.target.starts_with("/localapi/v0/watch-ipn-bus") {
                let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
                let body = b"{\"State\":6}\n";
                let chunk = [format!("{:x}\r\n", body.len()).as_bytes(), body, b"\r\n"].concat();
                vec![Step::Send(head.to_vec()), Step::Send(chunk), Step::Hold]
            } else if question.target.starts_with("/localapi/v0/status") {
                vec![Step::Send(ok(STATUS))]
            } else {
                vec![Step::Send(b"not http\r\n\r\n".to_vec())]
            }
        });
        let found = bench.find(&bench.rule()).await.unwrap();
        assert_eq!(found.source(), TailscaleSource::Api);
        assert_eq!(found.source().line(), "tailscale source=api");
        let tailscale = found.into_local();

        let mut changes = tailscale.changes();
        tokio::time::timeout(Duration::from_secs(5), changes.changed())
            .await
            .unwrap();

        let local: IpAddr = "192.0.2.1".parse().unwrap();
        let peer: SocketAddr = "192.0.2.2:49152".parse().unwrap();
        assert_eq!(
            tailscale
                .whois(Proto::Tcp, Subject::Socket(peer))
                .await
                .err(),
            Some(NoAnswer::DaemonUnavailable)
        );
        let authority = Authority::asking(tailscale);
        assert_eq!(
            authority.verify_addresses(local, peer).await.err(),
            Some(Unverified::Unanswered(Error::DaemonUnavailable))
        );
        assert!(!bench.command_was_touched());
    }

    #[tokio::test]
    async fn linux_daemon_failing_lookup_probe_falls_back_to_cli() {
        let bench = Bench::new();
        let daemon = bench.daemon(|_| vec![Step::Send(refusal(500, "Internal Server Error"))]);
        assert!(is_the_command(
            &bench.find(&bench.rule()).await,
            &bench.program
        ));
        assert_eq!(daemon.questions().len(), 1);
    }

    #[tokio::test]
    async fn linux_endpoint_is_reverified_on_every_fresh_connection() {
        let bench = Bench::new();
        let head = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            STATUS.len()
        );
        let closing = [head.as_bytes(), STATUS].concat();
        let daemon = bench.daemon(move |_| vec![Step::Send(closing.clone())]);
        let tailscale: Arc<dyn LocalTailscale> = match bench.find(&bench.rule()).await {
            Ok(TailscaleBackend::Api(tailscale)) => tailscale,
            Ok(TailscaleBackend::Cli(_)) => panic!("cli chosen"),
            Err(none) => panic!("not selected: {none:?}"),
        };
        assert_eq!(
            tailscale
                .status(Peers::Omitted)
                .await
                .map(|answer| answer.as_bytes().to_vec()),
            Ok(STATUS.to_vec())
        );
        chmod(&bench.run, 0o757);
        let asked = daemon.questions().len();
        assert_eq!(
            tailscale.status(Peers::Omitted).await.err(),
            Some(NoAnswer::DaemonUnavailable)
        );
        assert_eq!(daemon.questions().len(), asked);
        assert!(!bench.command_was_touched());
        chmod(&bench.run, 0o755);
        assert_eq!(
            tailscale
                .status(Peers::Omitted)
                .await
                .map(|answer| answer.as_bytes().to_vec()),
            Ok(STATUS.to_vec())
        );
    }
}
