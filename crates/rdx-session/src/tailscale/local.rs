//! The seam for "the local Tailscale" (the Tailscale integration design, §4.1): the questions
//! RDX asks of the Tailscale on this computer, and the raw answers.
//!
//! A backend carries questions and answers and judges nothing. Everything that decides,
//! from reading an identity to the access rule and the watch, stays above the seam and does
//! not know which backend answered. A backend can only fail with [`NoAnswer`], which is
//! never a refusal of the peer.
//!
//! The command-line backend is in `local/cli.rs` and the local-API client in `api.rs`. Which
//! of the two a computer is asked through is the lookup's to say ([`find`]), by the rule in
//! its platform's file under `local/`.

use crate::{Error, NoTailscale, NodeId, TailscaleProgram};
use std::{
    fmt,
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

pub(super) mod cli;
pub(crate) mod reader;
pub(in crate::tailscale) mod route;
pub use route::peer_paths;
#[cfg(target_os = "macos")]
#[path = "local/macos.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "local/windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "local/linux.rs"]
mod platform;
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
#[path = "local/other.rs"]
mod platform;
// The table every backend is fed. The local-API client's driver starts a server on a unix
// socket or a named pipe. The command's starts a shell script, so it feeds the table only
// where there is a shell.
mod subscription;
#[cfg(test)]
pub(crate) mod table;
pub(in crate::tailscale) use subscription::{Ticker, Ticks};
use tokio::{
    sync::mpsc,
    time::{sleep_until, Instant},
};

/// The most one reply may hold.
pub const MAX_ANSWER: usize = 2 * 1024 * 1024;

/// How long one question may take, whichever backend it is put to: from before a process is
/// started, or from waiting for a connection's turn, to the last byte of the reply.
pub(in crate::tailscale) const DEADLINE: Duration = Duration::from_secs(3);

/// The JSON bytes of one reply, unread. Both backends give the same shapes for `status` and
/// `whois`, because the command prints the structures the local API serves, so one set of
/// parsers reads both.
#[derive(Clone, PartialEq, Eq)]
pub struct Answer(Vec<u8>);

/// The length only: an answer holds names and addresses, which go to no log.
impl fmt::Debug for Answer {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "Answer({} bytes)", self.0.len())
    }
}

impl Answer {
    /// A reply past [`MAX_ANSWER`] is no answer.
    pub fn new(bytes: Vec<u8>) -> Result<Self, NoAnswer> {
        if bytes.len() > MAX_ANSWER {
            Err(NoAnswer::LimitExceeded)
        } else {
            Ok(Self(bytes))
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// Why a question got no answer. Each is the [`Error`] of the same name, and none says
/// anything of the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAnswer {
    /// There is nothing to ask, or it did not answer in a form that is an answer.
    DaemonUnavailable,
    /// No answer within the question's deadline.
    IdentityTimeout,
    /// The reply was larger than an answer may be.
    LimitExceeded,
}

impl From<NoAnswer> for Error {
    fn from(none: NoAnswer) -> Self {
        match none {
            NoAnswer::DaemonUnavailable => Self::DaemonUnavailable,
            NoAnswer::IdentityTimeout => Self::IdentityTimeout,
            NoAnswer::LimitExceeded => Self::LimitExceeded,
        }
    }
}

/// Whether a `status` answer lists the other devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peers {
    Included,
    /// Left out: admission and re-checks read only this computer's own entry.
    Omitted,
}

/// The protocol a `whois` question is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
}

/// Whom a `whois` question is about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    Address(IpAddr),
    /// The remote end of a socket: its address and port.
    Socket(SocketAddr),
}

impl Subject {
    /// The subject as a question names it: the address, or the address and port. Both
    /// backends ask about this text, so neither can ask about another device than the other.
    /// It goes into a question and nowhere else.
    pub(in crate::tailscale) fn text(&self) -> String {
        match self {
            Self::Address(address) => address.to_string(),
            Self::Socket(socket) => socket.to_string(),
        }
    }
}

/// Which form the subject has, never the address.
impl fmt::Debug for Subject {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Address(_) => "Subject::Address(..)",
            Self::Socket(_) => "Subject::Socket(..)",
        })
    }
}

/// One answer on its way: the future of a question.
pub type Asked<'a, T> = Pin<Box<dyn Future<Output = Result<T, NoAnswer>> + Send + 'a>>;

/// The Tailscale on this computer, as something that can be asked.
///
/// The methods return boxed futures instead of being `async fn`: an `async fn` in a trait
/// cannot be called through `dyn`, and `Authority` holds its backend as
/// `Arc<dyn LocalTailscale>` so that the code above the seam is compiled once and a test can
/// hand it a stand-in. A question starts one process or one request on a kept connection,
/// so the allocation is nothing beside it.
pub trait LocalTailscale: Send + Sync {
    /// This computer's status; with [`Peers::Omitted`] the peer list is left out.
    fn status(&self, peers: Peers) -> Asked<'_, Answer>;
    /// Who is at `about` for `proto`.
    fn whois(&self, proto: Proto, about: Subject) -> Asked<'_, Answer>;
    /// How this computer currently reaches `node`, read from the status that lists the peers
    /// (see `route.rs`). A status that does not list the node, or lists it in a way that
    /// cannot be read, is a path with an unknown route and no answer is missing. It costs
    /// the one `status` question, so both backends give the same path for the same status.
    /// Reading the answer, which can be large, runs on the blocking pool and not on the
    /// thread of whoever asks; where that pool is gone there is no answer.
    fn path<'a>(&'a self, node: &'a NodeId) -> Asked<'a, PeerPath> {
        Box::pin(async move {
            Ok(self
                .peer_path_by_id(node)
                .await?
                .unwrap_or_else(route::unlisted))
        })
    }
    /// A stream of "something may have changed". It carries no facts.
    fn changes(&self) -> Changes;
    fn prefs(&self) -> Asked<'_, LocalPrefs> {
        Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
    }
    fn ping(&self, ip: IpAddr) -> Asked<'_, PingReport> {
        let _ = ip;
        Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
    }
    fn peer_path_by_id<'a>(&'a self, node_id: &'a NodeId) -> Asked<'a, Option<PeerPath>> {
        Box::pin(async move {
            let status = self.status(Peers::Included).await?;
            let node = node_id.clone();
            tokio::task::spawn_blocking(move || route::peer_path_found(status.as_bytes(), &node))
                .await
                .map_err(|_| NoAnswer::DaemonUnavailable)
        })
    }
}

/// What a platform's local-API endpoint came to at a lookup (§4.3).
pub enum ApiEndpoint {
    /// There is none, it could not be checked, or it did not answer the lookup's one
    /// question: the command-line program is looked for.
    NotSelected,
    /// It is there and failed verification. Tailscale is unavailable, and the command is not
    /// tried, because it would talk to that same endpoint without checking it.
    Refused(EndpointRefusal),
    /// It was verified and answered.
    Selected(Arc<dyn LocalTailscale>),
}

/// Why a local-API endpoint that is present is not used. A fixed reason, which names no
/// path of this computer's own: the one folder a sentence names is the system's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EndpointRefusal {
    /// The endpoint, or something on the way to it, belongs to an account that is not the
    /// system's.
    Owner,
    /// Another account could replace the endpoint or what leads to it.
    Writable,
    /// What answers at the endpoint was seen not to run as the system.
    Server,
    /// The endpoint is there and could not be judged: what leads to it could not be
    /// followed far enough to say who could replace it, or the kernel gave no account for
    /// what answers. Nothing is claimed of who answers. The command would be led the same
    /// way, so it is not asked.
    Unchecked,
    /// A Mac without Tailscale.app still has the port that the standalone app published
    /// under `/Library/Tailscale`. The files outlive the app, and Tailscale's own command
    /// dials that port and sends the token without checking who listens there, so any
    /// local program on a stale port could answer it. The command is not asked.
    Leftover,
    InUseByAnotherUser,
}

/// The line said of an endpoint that is not used: fixed words, with no name and no path but
/// the system's own folder in the one sentence that says what to remove.
impl fmt::Display for EndpointRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        const CORRECTED: &str = "that is corrected";
        let (reason, until) = match self {
            Self::Owner => (
                "it belongs to an account that is not the system's",
                CORRECTED,
            ),
            Self::Writable => ("another account could replace it", CORRECTED),
            Self::Server => ("what answers there does not run as the system", CORRECTED),
            Self::Unchecked => ("it could not be checked", CORRECTED),
            Self::Leftover => (
                "an uninstalled Tailscale app left the files that publish it, and nothing \
                 shows who answers there now",
                "the app is installed again or the folder /Library/Tailscale is removed",
            ),
            Self::InUseByAnotherUser => (
                "another local account is currently using Tailscale",
                "that account stops using Tailscale or RDX runs as the same account",
            ),
        };
        write!(
            out,
            "RDX does not use the local Tailscale's own endpoint: {reason}. Tailscale stays \
             unavailable until {until}."
        )
    }
}

/// Why a lookup gives nothing to ask.
#[derive(Debug, PartialEq, Eq)]
pub enum NoLocalTailscale {
    /// The local-API endpoint is there and is refused. No program was looked for.
    Endpoint(EndpointRefusal),
    /// No endpoint was selected, and this is what the program lookup says.
    Program(NoTailscale),
}

impl NoLocalTailscale {
    /// The line a host says of a Tailscale it found and does not ask, which says what is
    /// wrong with it. None where none was found.
    pub fn refusal(&self) -> Option<String> {
        match self {
            Self::Endpoint(refused) => Some(refused.to_string()),
            Self::Program(none) => none.refusal(),
        }
    }
}

/// What a lookup found to ask.
pub enum TailscaleBackend {
    /// The verified local API.
    Api(Arc<dyn LocalTailscale>),
    /// The command-line program, to be asked through the command-line backend.
    Cli(TailscaleProgram),
}

/// Which of the two a computer's Tailscale is asked through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailscaleSource {
    /// Tailscale's own local API.
    Api,
    /// The `tailscale` program.
    Cli,
}

impl TailscaleSource {
    /// The line a host says of it once it listens on Tailscale, in its own output and its
    /// lifecycle log: a word, and no path.
    pub fn line(self) -> &'static str {
        match self {
            Self::Api => "tailscale source=api",
            Self::Cli => "tailscale source=cli",
        }
    }
}

impl TailscaleBackend {
    pub fn source(&self) -> TailscaleSource {
        match self {
            Self::Api(_) => TailscaleSource::Api,
            Self::Cli(_) => TailscaleSource::Cli,
        }
    }

    /// What was found, as something to ask. Only a lookup finds a backend, and only here is
    /// the command-line one made of the program a lookup gave.
    pub fn into_local(self) -> Arc<dyn LocalTailscale> {
        match self {
            Self::Api(api) => api,
            Self::Cli(program) => Arc::new(cli::CliTailscale::new(program)),
        }
    }
}

/// The one lookup of the local Tailscale, for the host, for joining and for every command
/// (§4.3): the platform's local-API endpoint where it is present and verified, else the
/// program [`TailscaleProgram::find`] gives. It looks in fixed places only. A choice holds
/// for as long as its caller keeps it; a question is never asked again on the other backend.
///
/// Each platform's endpoint rule is a file of its own under `local/`. Nothing else calls the
/// program lookup. Where there is nothing to ask, that is this lookup's error and never
/// something that can be asked.
///
/// A rule that finds its endpoint puts it one question before it answers, and this waits
/// for that where it was called (`api::at_lookup` bounds the wait). Admission, connects and
/// a host's binds therefore call it on a thread for blocking work
/// (`Authority::discover`), and only commands call it on their own thread.
pub fn find() -> Result<TailscaleBackend, NoLocalTailscale> {
    choose(platform::api_endpoint(), TailscaleProgram::find)
}

/// The lookup's three steps over what the platform's endpoint came to. The program is
/// looked for only where no endpoint was selected and none was refused: a refused endpoint
/// is the one the command would talk to, without checking it.
fn choose(
    endpoint: ApiEndpoint,
    program: impl FnOnce() -> Result<TailscaleProgram, NoTailscale>,
) -> Result<TailscaleBackend, NoLocalTailscale> {
    match endpoint {
        ApiEndpoint::Selected(api) => Ok(TailscaleBackend::Api(api)),
        ApiEndpoint::Refused(refused) => Err(NoLocalTailscale::Endpoint(refused)),
        ApiEndpoint::NotSelected => program()
            .map(TailscaleBackend::Cli)
            .map_err(NoLocalTailscale::Program),
    }
}

/// The least time between two ticks that one [`Changes`] gives out. Whoever looks again on a
/// tick therefore looks at most once in this time, however fast a source ticks: a flood can
/// make RDX ask this often and no more.
const TICK_SPACING: Duration = Duration::from_secs(1);

/// Ticks from the local Tailscale: each says "ask again now" and nothing else. Nothing a
/// tick carries is believed, so a source that is wrong, silent or hostile can make RDX ask
/// sooner and can do nothing else. Silence is not an answer: every clock above the seam
/// runs whether ticks come or not.
///
/// Ticks that come closer together than [`TICK_SPACING`] are given out as one, that long
/// after the one before.
pub struct Changes {
    source: Source,
    /// Whether a tick came that was not given out yet.
    has_tick: bool,
    /// The earliest the next tick is given out.
    not_before: Instant,
}

enum Source {
    /// Nothing ticks, or what did has ended.
    Silent,
    Channel(mpsc::Receiver<()>),
    /// One backend's subscription, which every `Changes` of that backend reads.
    Shared(tokio::sync::watch::Receiver<u64>),
}

impl Source {
    /// Waits for the next tick. A source that ended is silent from then on.
    async fn next(&mut self) {
        let is_live = match self {
            Self::Silent => false,
            Self::Channel(ticks) => ticks.recv().await.is_some(),
            Self::Shared(ticks) => ticks.changed().await.is_ok(),
        };
        if !is_live {
            *self = Self::Silent;
            std::future::pending::<()>().await;
        }
    }
}

impl Changes {
    fn from(source: Source) -> Self {
        Self {
            source,
            has_tick: false,
            not_before: Instant::now(),
        }
    }

    /// A source that never ticks, for a backend that has no way to learn of changes.
    pub fn none() -> Self {
        Self::from(Source::Silent)
    }

    /// Ticks as `ticks` yields them. A backend sends into a channel of capacity one and
    /// drops what does not fit, since two ticks say no more than one.
    pub fn new(ticks: mpsc::Receiver<()>) -> Self {
        Self::from(Source::Channel(ticks))
    }

    /// Waits for the next tick. A source that ended never ticks again, so this then waits
    /// for good: whoever selects on it goes on by its own clock. A wait that is given up
    /// loses no tick: the next wait gives it out.
    pub async fn changed(&mut self) {
        if !self.has_tick {
            self.source.next().await;
            self.has_tick = true;
        }
        if Instant::now() < self.not_before {
            sleep_until(self.not_before).await;
        }
        self.has_tick = false;
        self.not_before = Instant::now() + TICK_SPACING;
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct LocalPrefs {
    pub shields_up: bool,
    pub route_all: bool,
    pub exit_node_id: Option<String>,
    pub exit_node_ip: Option<String>,
    pub corp_dns: bool,
}

impl fmt::Debug for LocalPrefs {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("LocalPrefs")
            .field("shields_up", &self.shields_up)
            .field("route_all", &self.route_all)
            .field("has_exit_node_id", &self.exit_node_id.is_some())
            .field("has_exit_node_ip", &self.exit_node_ip.is_some())
            .field("corp_dns", &self.corp_dns)
            .finish()
    }
}

impl LocalPrefs {
    pub fn parse(bytes: &[u8]) -> Result<Self, NoAnswer> {
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(bytes).map_err(|_| NoAnswer::DaemonUnavailable)?;
        Ok(Self {
            shields_up: map
                .get("ShieldsUp")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            route_all: map
                .get("RouteAll")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            exit_node_id: map.get("ExitNodeID").and_then(non_empty_string),
            exit_node_ip: map.get("ExitNodeIP").and_then(non_empty_string),
            corp_dns: map
                .get("CorpDNS")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        })
    }
}

#[derive(Clone, PartialEq, Default)]
pub struct PingReport {
    pub endpoint: Option<String>,
    pub peer_relay: Option<String>,
    pub derp_region_id: Option<u32>,
    pub derp_region_code: Option<String>,
    pub latency_ms: Option<f64>,
    pub err: Option<String>,
}

impl fmt::Debug for PingReport {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PingReport")
            .field("has_endpoint", &self.endpoint.is_some())
            .field("has_peer_relay", &self.peer_relay.is_some())
            .field("derp_region_id", &self.derp_region_id)
            .field("derp_region_code", &self.derp_region_code)
            .field("latency_ms", &self.latency_ms)
            .field("has_err", &self.err.is_some())
            .finish()
    }
}

impl PingReport {
    pub fn parse(bytes: &[u8]) -> Result<Self, NoAnswer> {
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(bytes).map_err(|_| NoAnswer::DaemonUnavailable)?;
        let err = map.get("Err").and_then(non_empty_string);
        let latency_ms = map
            .get("LatencySeconds")
            .and_then(serde_json::Value::as_f64)
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .filter(|seconds| err.is_none() || *seconds > 0.0)
            .map(|seconds| seconds * 1000.0);
        let derp_region_id = map
            .get("DERPRegionID")
            .and_then(serde_json::Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .filter(|id| *id > 0);
        Ok(Self {
            endpoint: map.get("Endpoint").and_then(non_empty_string),
            peer_relay: map.get("PeerRelay").and_then(non_empty_string),
            derp_region_id,
            derp_region_code: map.get("DERPRegionCode").and_then(non_empty_string),
            latency_ms,
            err,
        })
    }
}

fn non_empty_string(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// How this computer reaches a peer over Tailscale (§4.6). It informs and never decides
/// trust: relayed is a reason to expect less, not a reason to refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPath {
    pub route: Route,
    /// Time since the last WireGuard handshake with the peer; None when there was none.
    pub last_handshake: Option<Duration>,
    /// Whether the peer is connected to Tailscale's coordination server.
    pub online: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Direct,
    /// Through a Tailscale relay server; the region's short code when known.
    Relayed {
        region: Option<RelayRegion>,
    },
    /// Through another device of the tailnet acting as a relay.
    PeerRelay,
    Unknown,
}

impl Route {
    /// The route's class as one word, which a log line may carry. Never the region.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relayed { .. } => "relayed",
            Self::PeerRelay => "peer_relay",
            Self::Unknown => "unknown",
        }
    }
}

const MAX_RELAY_REGION: usize = 8;

/// A relay region's short code, such as a city's three letters. It holds 1 to 8 letters
/// `a-z` and so can hold no address, whatever a backend read it from: the endpoint strings
/// of a status answer never leave the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRegion(String);

impl RelayRegion {
    /// None for anything that is not such a code; the route is then shown without a region.
    pub fn new(code: &str) -> Option<Self> {
        let is_code = (1..=MAX_RELAY_REGION).contains(&code.len())
            && code.bytes().all(|byte| byte.is_ascii_lowercase());
        is_code.then(|| Self(code.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever looks again on a tick is paced here, so that a source cannot make it look
    /// more than once a second. A host's loop waits for a tick in short turns and gives each
    /// wait up, and the tick it was waiting out must still reach it.
    #[tokio::test(start_paused = true)]
    async fn ticks_are_given_out_a_second_apart_and_a_wait_that_is_given_up_loses_none() {
        let (tick, ticked) = mpsc::channel(1);
        let mut changes = Changes::new(ticked);
        let began = Instant::now();
        tick.try_send(()).unwrap();
        changes.changed().await;
        assert_eq!(began.elapsed(), Duration::ZERO);

        tick.try_send(()).unwrap();
        let turn = Duration::from_millis(20);
        let mut turns = 0;
        while tokio::time::timeout(turn, changes.changed()).await.is_err() {
            turns += 1;
            assert!(turns < 100, "the tick was lost");
        }
        assert_eq!(began.elapsed(), TICK_SPACING);

        // A source that ended never ticks again, and whoever waits goes on by its own clock.
        drop(tick);
        let waited = tokio::time::timeout(Duration::from_secs(60), changes.changed()).await;
        assert!(waited.is_err());
    }

    #[test]
    fn a_relay_region_is_a_short_code_and_never_an_address() {
        assert_eq!(RelayRegion::new("fra").unwrap().as_str(), "fra");
        assert!(RelayRegion::new("abcdefgh").is_some());
        for refused in [
            "",
            "abcdefghi",
            "FRA",
            "192.0.2.1",
            "2001:db8::1",
            "fra1",
            "fra:41641",
            "a.example",
        ] {
            assert_eq!(RelayRegion::new(refused), None, "{refused}");
        }
    }
}
