//! The local-API backend (the Tailscale integration design, §4.2 and §4.4): the questions of
//! [`LocalTailscale`] asked of Tailscale's own daemon over HTTP, on a connection that is
//! kept between questions.
//!
//! This is the client only. It is handed connections by a [`Connector`], which belongs to a
//! platform's endpoint rule and gives a connection only after verifying what answers on it;
//! the client itself never looks for an endpoint and never judges one. It judges no answer
//! either: a complete `200` goes up as bytes for the parsers above the seam, and every other
//! outcome is [`NoAnswer`], which is never a refusal of a peer and never an answer.
//!
//! Nothing is cached, and no question is asked twice: one that fails leaves the admission or
//! re-check it belonged to without an answer, as a failed run of the command does. A
//! connection on which anything went wrong is dropped, so the next question opens a new one
//! through the connector, which verifies again.
//!
//! Nothing here writes a log line, and nothing that holds an address, a name, a token or an
//! answer can be printed with `Debug`.

// Only a platform's endpoint rule constructs the client, and so far only macOS has one that
// does. Elsewhere the client still has to build, and nothing but its tests uses it.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows", test)),
    allow(dead_code)
)]

use std::{
    fmt,
    future::{poll_fn, Future},
    net::IpAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

use serde_json::{Map, Value};

use base64::Engine;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::Semaphore,
    time::{timeout_at, Instant},
};

use super::local::{
    route, Answer, Asked, Changes, LocalPrefs, LocalTailscale, NoAnswer, PeerPath, Peers,
    PingReport, Proto, Subject, Ticks, DEADLINE,
};
use crate::NodeId;

mod bus;
mod http;
#[cfg(test)]
pub(crate) mod stand_in;
#[cfg(test)]
mod tests;

/// How long a lookup waits for an endpoint's rule and its one question. A daemon answers in
/// milliseconds. Whoever called the lookup waits for it: a command on its own thread, and a
/// host, a connect or an admission on a thread for blocking work, away from the one that
/// serves connections. One that takes longer is given up for the command-line program, so
/// that a daemon that says nothing holds no bind and no list for more than this.
pub(in crate::tailscale) const LOOKUP_WAIT: Duration = Duration::from_secs(1);

/// The most connections one client has open at once: the one it keeps, and up to three more
/// while several questions are asked together, as a device list asks `whois` of many devices.
/// A question past that waits its turn within its own deadline.
pub(crate) const MAX_CONNECTIONS: usize = 4;

/// Opens connections to the local API for one client. An implementation is one platform's
/// endpoint rule: it gives a connection only once it has verified the endpoint and the server
/// behind it, and it is asked again for every new connection, so the rule is applied again
/// each time.
pub(crate) trait Connector: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// One new, verified connection. The time it takes counts against the deadline of the
    /// question that needs it, and the future is dropped where that runs out.
    fn connect(&self) -> Connecting<'_, Self::Stream>;
}

/// A connection on its way.
pub(crate) type Connecting<'a, S> =
    Pin<Box<dyn Future<Output = Result<Connected<S>, NoConnection>> + Send + 'a>>;

/// There is no verified connection to be had now. The question that needed it gets no
/// answer; why is the connector's to know and is not carried here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NoConnection;

/// A connection to a verified server, with what the server asks of each request on it.
pub(crate) struct Connected<S> {
    stream: S,
    authorization: Option<String>,
}

impl<S> Connected<S> {
    pub(crate) fn new(stream: S) -> Self {
        Self {
            stream,
            authorization: None,
        }
    }

    /// Sends `credentials` with every request on this connection. They belong to the
    /// connection because the daemon that published them is the one it was verified to reach.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) fn with_credentials(mut self, credentials: &Credentials) -> Self {
        self.authorization = Some(credentials.authorization());
        self
    }
}

/// The token a server asks for: the password of HTTP Basic authentication, with no user
/// name, as Tailscale's own client sends it.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) struct Credentials {
    token: String,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
impl Credentials {
    pub(crate) fn token(token: String) -> Self {
        Self { token }
    }

    fn authorization(&self) -> String {
        let pair = format!(":{}", self.token);
        let encoded = base64::engine::general_purpose::STANDARD.encode(pair);
        format!("Basic {encoded}")
    }
}

/// That there are credentials, never what they are.
impl fmt::Debug for Credentials {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Credentials(..)")
    }
}

/// The local Tailscale, asked through its local API.
pub(crate) struct ApiTailscale<C: Connector> {
    /// Shared with the subscription to the notification bus, which opens its own connections.
    connector: Arc<C>,
    /// How long one question may take, from before it waits for its turn, and how long the
    /// subscription may take to be opened.
    deadline: Duration,
    /// One turn per connection that may be open.
    turns: Semaphore,
    /// The connection kept for the next question. A question takes it out and puts it back
    /// only after a reply that was an answer, so a question that fails or is given up
    /// midway leaves nothing here.
    kept: Mutex<Option<Connected<C::Stream>>>,
    /// The subscription to the notification bus, where anyone reads it.
    ticks: Ticks,
}

impl<C: Connector> ApiTailscale<C> {
    /// A client that opens its connections through `connector`, as admission and every
    /// command ask it: each question within [`DEADLINE`]. It opens none until asked.
    pub(crate) fn new(connector: C) -> Self {
        Self::within(connector, DEADLINE)
    }

    /// A client whose every question is given up at `deadline`, as the lookup's one question
    /// is at the lookup's wait.
    pub(crate) fn within(connector: C, deadline: Duration) -> Self {
        Self {
            connector: Arc::new(connector),
            deadline,
            turns: Semaphore::new(MAX_CONNECTIONS),
            kept: Mutex::new(None),
            ticks: Ticks::default(),
        }
    }

    /// Asks one question and gives its reply's body. The future may be dropped at any point:
    /// the connection it was using is then closed and never used again.
    async fn ask(&self, target: String) -> Result<Answer, NoAnswer> {
        let until = Instant::now() + self.deadline;
        match timeout_at(until, self.exchange(&target, false, until)).await {
            Ok(answered) => answered,
            Err(_) => Err(NoAnswer::IdentityTimeout),
        }
    }

    async fn post(&self, target: String) -> Result<Answer, NoAnswer> {
        let until = Instant::now() + self.deadline;
        match timeout_at(until, self.exchange(&target, true, until)).await {
            Ok(answered) => answered,
            Err(_) => Err(NoAnswer::IdentityTimeout),
        }
    }

    async fn exchange(
        &self,
        target: &str,
        is_post: bool,
        until: Instant,
    ) -> Result<Answer, NoAnswer> {
        let _turn = self
            .turns
            .acquire()
            .await
            .map_err(|_| NoAnswer::DaemonUnavailable)?;
        // A turn that comes only as the deadline does is not taken: the timeout around this
        // looks at the clock after this has run, which would open a connection, and could
        // send the question, for an answer nobody waits for.
        if Instant::now() >= until {
            return Err(NoAnswer::IdentityTimeout);
        }
        let mut connection = match self.take_kept().await {
            Some(kept) => kept,
            None => self
                .connector
                .connect()
                .await
                .map_err(|NoConnection| NoAnswer::DaemonUnavailable)?,
        };
        let request = if is_post {
            http::post_request(target, connection.authorization.as_deref())
        } else {
            http::request(target, connection.authorization.as_deref())
        };
        let sent = async {
            connection.stream.write_all(&request).await?;
            connection.stream.flush().await
        };
        sent.await.map_err(|_| NoAnswer::DaemonUnavailable)?;
        // Any error leaves `connection` to be dropped here, and so does a caller that stops
        // waiting.
        let reply = http::read_reply(&mut connection.stream).await?;
        let answer = Answer::new(reply.body)?;
        if reply.is_kept {
            self.keep(connection);
        }
        Ok(answer)
    }

    /// The kept connection, where it is still fit to carry a question.
    async fn take_kept(&self) -> Option<Connected<C::Stream>> {
        let mut kept = self.kept.lock().ok()?.take()?;
        is_quiet(&mut kept.stream).await.then_some(kept)
    }

    /// Keeps `connection` for the next question. Only one is kept: of those that were open
    /// together the others are closed.
    fn keep(&self, connection: Connected<C::Stream>) {
        if let Ok(mut kept) = self.kept.lock() {
            *kept = Some(connection);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeReply {
    Answered,
    Unauthorized,
    Unavailable,
}

pub(crate) async fn probe_answers<S>(mut verified: Connected<S>, wait: Duration) -> ProbeReply
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let target = http::status(Peers::Omitted);
    let request = http::request(&target, verified.authorization.as_deref());
    let until = Instant::now() + wait;
    let outcome = timeout_at(until, async {
        if verified.stream.write_all(&request).await.is_err()
            || verified.stream.flush().await.is_err()
        {
            return ProbeReply::Unavailable;
        }
        match http::read_reply_classified(&mut verified.stream).await {
            Ok(reply) => {
                if Answer::new(reply.body)
                    .ok()
                    .and_then(|status| {
                        serde_json::from_slice::<Map<String, Value>>(status.as_bytes()).ok()
                    })
                    .is_some()
                {
                    ProbeReply::Answered
                } else {
                    ProbeReply::Unavailable
                }
            }
            Err(http::ReplyError::Unauthorized) => ProbeReply::Unauthorized,
            Err(http::ReplyError::Other(_)) => ProbeReply::Unavailable,
        }
    })
    .await;
    outcome.unwrap_or(ProbeReply::Unavailable)
}

/// The lookup's one question (§4.3), put on `verified`, a connection whose server the
/// caller's rule has just verified: whether a `status` without peers comes back as a 200
/// that holds a JSON object within `wait`, which for the lookup is [`LOOKUP_WAIT`]. The
/// question admits nobody and its answer is not kept. Anything else says that this server
/// is not one to ask, and the lookup goes on to the command-line program.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
pub(crate) async fn answers<S>(verified: Connected<S>, wait: Duration) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    probe_answers(verified, wait).await == ProbeReply::Answered
}

/// Runs what a lookup has to wait for, an endpoint's rule and its one question, and gives
/// what it came to, or None where it did not within `wait` or could not be run. Every lookup
/// waits [`LOOKUP_WAIT`].
///
/// The lookup is not asynchronous: commands call it with no runtime, and a host calls it
/// from inside one, where a second cannot be entered. So this runs on a thread of its own
/// with a runtime of its own, and nothing made here is used after it: a connection belongs
/// to the runtime it was opened on, which is why the client a lookup hands back opens its
/// own. Only a blocking thread that the system still holds is left to end by itself.
pub(crate) fn at_lookup<T, F>(wait: Duration, asking: F) -> Option<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let waited = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let asked = runtime.block_on(async { tokio::time::timeout(wait, asking).await.ok() });
        // Dropping the runtime would wait for its blocking threads, and a process start that
        // the system holds is on one. What such a start gives later is dropped with the task
        // that was given up. A process started that late is not killed: it is left to end by
        // itself, once it writes to its closed output. It does not hold the lookup and does not
        // affect admission.
        runtime.shutdown_background();
        asked
    };
    let thread = std::thread::Builder::new().name("rdx-tailscale-lookup".to_owned());
    thread.spawn(waited).ok()?.join().ok()?
}

/// Whether nothing waits to be read on a connection that no question is using. A server that
/// closed it shows as an end, and bytes there belong to no question: either way it is not
/// used again. Checking before a question is sent is not asking twice.
async fn is_quiet<S: AsyncRead + Unpin>(stream: &mut S) -> bool {
    let mut byte = [0; 1];
    let looked = poll_fn(|context| {
        let mut read = ReadBuf::new(&mut byte);
        Poll::Ready(
            Pin::new(&mut *stream)
                .poll_read(context, &mut read)
                .is_pending(),
        )
    });
    // Tokio makes a stream say "nothing yet" once a task has done much without yielding,
    // which here would read as quiet with bytes waiting.
    tokio::task::unconstrained(looked).await
}

impl<C: Connector> LocalTailscale for ApiTailscale<C> {
    fn status(&self, peers: Peers) -> Asked<'_, Answer> {
        Box::pin(self.ask(http::status(peers)))
    }

    fn whois(&self, proto: Proto, about: Subject) -> Asked<'_, Answer> {
        Box::pin(self.ask(http::whois(proto, about)))
    }

    /// Ticks from the daemon's notification bus, read on a verified connection of its own
    /// beside those that carry questions. Every reader shares the one subscription, which
    /// lasts while any of them does.
    fn changes(&self) -> Changes {
        self.bus()
    }

    fn prefs(&self) -> Asked<'_, LocalPrefs> {
        Box::pin(async move {
            let answer = self.ask(http::prefs()).await?;
            LocalPrefs::parse(answer.as_bytes())
        })
    }

    fn ping(&self, ip: IpAddr) -> Asked<'_, PingReport> {
        Box::pin(async move {
            let answer = self.post(http::ping(ip)).await?;
            PingReport::parse(answer.as_bytes())
        })
    }

    fn peer_path_by_id<'a>(&'a self, node_id: &'a NodeId) -> Asked<'a, Option<PeerPath>> {
        Box::pin(async move {
            match self.ask(http::peer_by_id(node_id)).await {
                Ok(answer) => {
                    if let Some(path) = route::peer_path_entry(answer.as_bytes(), node_id) {
                        return Ok(Some(path));
                    }
                }
                Err(NoAnswer::IdentityTimeout) => return Err(NoAnswer::IdentityTimeout),
                Err(NoAnswer::DaemonUnavailable | NoAnswer::LimitExceeded) => {}
            }
            let status = self.status(Peers::Included).await?;
            let node = node_id.clone();
            tokio::task::spawn_blocking(move || route::peer_path_found(status.as_bytes(), &node))
                .await
                .map_err(|_| NoAnswer::DaemonUnavailable)
        })
    }
}

impl<C: Connector> ApiTailscale<C> {
    /// The subscription to the notification bus, started where nobody reads it yet.
    fn bus(&self) -> Changes {
        let (connector, deadline) = (Arc::clone(&self.connector), self.deadline);
        self.ticks
            .subscribe(|ticker| bus::follow(connector, deadline, ticker))
    }
}
