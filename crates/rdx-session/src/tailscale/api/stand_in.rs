//! A stand-in for Tailscale's local API, for tests: a server on a unix socket in a folder of
//! its own that only this account can enter, which sends exactly the bytes a test scripts.
//! The real client is driven against it through a connector that opens that socket. On
//! Windows the socket is a named pipe of a name of its own (`stand_in/pipe.rs`), and
//! everything else is the same.
//!
//! It verifies nothing and no test here shows a server being verified: that is each
//! platform's endpoint rule, and its tests.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};

use super::{ApiTailscale, Connected, Connecting, Connector, Credentials, NoConnection};
use crate::tailscale::local::Subject;

// What the server listens on, and how a client reaches it.
#[cfg(windows)]
#[path = "stand_in/pipe.rs"]
mod transport;
#[cfg(unix)]
#[path = "stand_in/socket.rs"]
mod transport;
use transport::{Client, Listener};

/// One thing the server does after it has read a question.
pub(crate) enum Step {
    Send(Vec<u8>),
    Wait(Duration),
    /// Goes no further until the test calls [`StandIn::release`].
    Hold,
    Close,
}

/// One question as the server received it.
#[derive(Clone)]
pub(crate) struct Question {
    /// Every byte of the request, up to and with the empty line.
    pub(crate) bytes: Vec<u8>,
    /// The path and query.
    pub(crate) target: String,
    /// Which of the connections it came on, counted from zero.
    pub(crate) connection: usize,
    /// Its place among all questions, counted from zero.
    pub(crate) number: usize,
}

#[derive(Default)]
struct Seen {
    questions: Mutex<Vec<Question>>,
    served: AtomicUsize,
    closed: AtomicUsize,
}

type Script = dyn Fn(&Question) -> Vec<Step> + Send + Sync;

pub(crate) struct StandIn {
    /// The folder made for the socket, where the server made one.
    directory: Option<PathBuf>,
    socket: PathBuf,
    seen: Arc<Seen>,
    held: Arc<Semaphore>,
    accepting: JoinHandle<()>,
}

impl StandIn {
    /// A server that does what `script` says for each question.
    pub(crate) fn start(script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static) -> Self {
        let mut random = [0; 8];
        getrandom::getrandom(&mut random).unwrap();
        // A short name: a socket's path has little room.
        let name = format!("rdx-api-{:x}", u64::from_ne_bytes(random));
        let (directory, socket) = transport::place(&name);
        let mut server = Self::start_at(&socket, script);
        server.directory = directory;
        server
    }

    /// A server on a socket at `socket`, in a folder the test made and removes itself: for
    /// the tests of a rule that judges the path to a socket.
    pub(crate) fn start_at(
        socket: &Path,
        script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static,
    ) -> Self {
        let socket = socket.to_owned();
        let listener = Listener::bind(&socket).unwrap();
        let seen = Arc::new(Seen::default());
        let held = Arc::new(Semaphore::new(0));
        let script: Arc<Script> = Arc::new(script);
        let accepting = tokio::spawn(accept(listener, script, seen.clone(), held.clone()));
        Self {
            directory: None,
            socket,
            seen,
            held,
            accepting,
        }
    }

    /// A server that answers `canned` and says 404 to every other question, as the real one
    /// does of an address it has no node for.
    pub(crate) fn canned(canned: Canned) -> Self {
        Self::start(move |question| match canned.answer(&question.target) {
            Some(json) => vec![Step::Send(ok(json))],
            None => vec![Step::Send(refusal(404, "Not Found"))],
        })
    }

    /// A connector to this server, which sends `token` where one is given.
    pub(crate) fn connector(&self, token: Option<&str>) -> OverSocket {
        OverSocket {
            socket: self.socket.clone(),
            token: token.map(str::to_owned),
            lines: Arc::new(Lines::default()),
        }
    }

    pub(crate) fn questions(&self) -> Vec<Question> {
        self.seen.questions.lock().unwrap().clone()
    }

    /// Lets `count` held steps go on.
    pub(crate) fn release(&self, count: usize) {
        self.held.add_permits(count);
    }

    /// Waits until the server has read `count` questions.
    pub(crate) async fn asked(&self, count: usize) {
        self.until(|seen| seen.questions.lock().unwrap().len() >= count)
            .await;
    }

    /// Waits until the server has done every step of `count` questions.
    pub(crate) async fn served(&self, count: usize) {
        self.until(|seen| seen.served.load(Ordering::SeqCst) >= count)
            .await;
    }

    /// Waits until the server has closed `count` connections.
    pub(crate) async fn closed(&self, count: usize) {
        self.until(|seen| seen.closed.load(Ordering::SeqCst) >= count)
            .await;
    }

    async fn until(&self, is_so: impl Fn(&Seen) -> bool) {
        let waited = tokio::time::timeout(Duration::from_secs(10), async {
            while !is_so(&self.seen) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        waited.await.expect("the stand-in server never got there");
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        // Ending the accepting task ends every connection's task with it.
        self.accepting.abort();
        transport::remove(&self.socket, self.directory.as_deref());
    }
}

async fn accept(
    mut listener: Listener,
    script: Arc<Script>,
    seen: Arc<Seen>,
    held: Arc<Semaphore>,
) {
    let mut connections = JoinSet::new();
    let mut connection = 0;
    while let Ok(stream) = listener.accept().await {
        connections.spawn(serve(
            stream,
            connection,
            script.clone(),
            seen.clone(),
            held.clone(),
        ));
        connection += 1;
    }
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    connection: usize,
    script: Arc<Script>,
    seen: Arc<Seen>,
    held: Arc<Semaphore>,
) {
    'questions: while let Some(bytes) = read_request(&mut stream).await {
        let question = {
            let mut questions = seen.questions.lock().unwrap();
            let question = Question {
                target: target_of(&bytes),
                bytes,
                connection,
                number: questions.len(),
            };
            questions.push(question.clone());
            question
        };
        for step in script(&question) {
            match step {
                Step::Send(bytes) => {
                    if stream.write_all(&bytes).await.is_err() {
                        break 'questions;
                    }
                }
                Step::Wait(time) => tokio::time::sleep(time).await,
                Step::Hold => held.acquire().await.unwrap().forget(),
                Step::Close => break 'questions,
            }
        }
        seen.served.fetch_add(1, Ordering::SeqCst);
    }
    drop(stream);
    seen.closed.fetch_add(1, Ordering::SeqCst);
}

/// One request's bytes, or None once the client has closed.
pub(crate) async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut byte = [0; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        bytes.push(byte[0]);
    }
    Some(bytes)
}

fn target_of(request: &[u8]) -> String {
    let text = String::from_utf8_lossy(request);
    text.split(' ').nth(1).unwrap_or_default().to_owned()
}

/// A complete 200 that carries `body` by its length.
pub(crate) fn ok(body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body].concat()
}

/// A complete 200 that carries `parts` as one chunk each.
pub(crate) fn chunked(parts: &[&[u8]]) -> Vec<u8> {
    let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for part in parts {
        reply.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        reply.extend_from_slice(part);
        reply.extend_from_slice(b"\r\n");
    }
    reply.extend_from_slice(b"0\r\n\r\n");
    reply
}

/// A complete reply of another status, with a line of text as the real server sends.
pub(crate) fn refusal(code: u16, reason: &str) -> Vec<u8> {
    let body = "stand-in says no\n";
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body.as_bytes()].concat()
}

/// Answers by question, for a server that plays a whole local Tailscale: one `status` and a
/// `whois` per subject. A test of the path from a question to a verdict fills it with the
/// same JSON it gives the stand-in command.
#[derive(Default)]
pub(crate) struct Canned {
    status: Option<Vec<u8>>,
    whois: HashMap<String, Vec<u8>>,
}

impl Canned {
    /// The answer to `status`, with or without peers.
    pub(crate) fn status(mut self, json: &[u8]) -> Self {
        self.status = Some(json.to_vec());
        self
    }

    /// The answer to `whois` over TCP about `about`.
    pub(crate) fn whois(mut self, about: Subject, json: &[u8]) -> Self {
        self.whois.insert(about.text(), json.to_vec());
        self
    }

    fn answer(&self, target: &str) -> Option<&[u8]> {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        match path {
            "/localapi/v0/status" if matches!(query, "" | "peers=false") => self.status.as_deref(),
            "/localapi/v0/whois" => {
                let about = query.strip_prefix("proto=tcp&addr=")?;
                self.whois.get(&unescaped(about)?).map(Vec::as_slice)
            }
            _ => None,
        }
    }
}

/// A query value with its percent escapes read, the server's way and not the client's.
fn unescaped(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut plain = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let pair = [bytes.next()?, bytes.next()?];
            let pair = std::str::from_utf8(&pair).ok()?;
            plain.push(u8::from_str_radix(pair, 16).ok()?);
        } else {
            plain.push(byte);
        }
    }
    String::from_utf8(plain).ok()
}

/// A deadline that no question to a stand-in server comes to, however loaded the computer
/// that runs it is. A test that asks within it is about which answer comes back and not
/// about when; the tests about a question's time keep the real deadline.
pub(crate) const PATIENT: Duration = Duration::from_secs(60);

/// The real client over a stand-in server that answers `canned`, asking within [`PATIENT`].
/// Keep the server for as long as the client is asked.
pub(crate) fn api_with(canned: Canned) -> (ApiTailscale<OverSocket>, StandIn) {
    let server = StandIn::canned(canned);
    let api = ApiTailscale::within(server.connector(None), PATIENT);
    (api, server)
}

/// The connections a connector has opened.
#[derive(Default)]
pub(crate) struct Lines {
    attempts: AtomicUsize,
    opened: AtomicUsize,
    open: AtomicUsize,
    most_open: AtomicUsize,
}

impl Lines {
    /// How often the client asked for a connection.
    pub(crate) fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }

    /// How many connections were opened in all.
    pub(crate) fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }

    /// How many the client holds now.
    pub(crate) fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// The most the client ever held at once.
    pub(crate) fn most_open(&self) -> usize {
        self.most_open.load(Ordering::SeqCst)
    }
}

/// Connects to the stand-in's socket.
pub(crate) struct OverSocket {
    socket: PathBuf,
    token: Option<String>,
    lines: Arc<Lines>,
}

impl OverSocket {
    pub(crate) fn lines(&self) -> Arc<Lines> {
        self.lines.clone()
    }
}

impl Connector for OverSocket {
    type Stream = Counted;

    fn connect(&self) -> Connecting<'_, Counted> {
        Box::pin(async {
            self.lines.attempts.fetch_add(1, Ordering::SeqCst);
            let stream = transport::connect(&self.socket)
                .await
                .map_err(|_| NoConnection)?;
            self.lines.opened.fetch_add(1, Ordering::SeqCst);
            let open = self.lines.open.fetch_add(1, Ordering::SeqCst) + 1;
            self.lines.most_open.fetch_max(open, Ordering::SeqCst);
            let connected = Connected::new(Counted {
                stream,
                lines: self.lines.clone(),
            });
            Ok(match &self.token {
                Some(token) => connected.with_credentials(&Credentials::token(token.clone())),
                None => connected,
            })
        })
    }
}

/// A connection that is counted as open until the client lets go of it.
pub(crate) struct Counted {
    stream: Client,
    lines: Arc<Lines>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.lines.open.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        read: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, read)
    }
}

impl AsyncWrite for Counted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, bytes)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}
