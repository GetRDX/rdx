//! `rdx-term tmux-rpc --protocol 2`: the request loop over stdin and stdout and the session
//! with the user's default tmux server. Ported from `runTmuxRPCV2` and
//! `DefaultTmuxRPCSession` (`tmuxRpcV2.ts`), for the requests in `SERVED_FEATURES`; every
//! other request is refused as `unsupported_request`.
//!
//! Diagnostics name error codes only, never pane bytes, paths, host or user names.

use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::command::{encode_tmux_command, server_guard_format};
use crate::error::HelperError;
use crate::protocol::limits::{MAX_CAPTURE_BYTES, MAX_REQUEST_BYTES};
use crate::protocol::{
    encode_frame, error_frame, parse_request, Direction, Feature, Frame, ProtocolError, ReadyFrame,
    Request, ResultFrame, ResultPayload, ServerEndedFrame, SnapshotFrame, WorkspaceDescriptor,
};
use crate::replay::bounded_pane_capture;
use crate::server::{server_epoch, ServerIdentity};
use crate::socket::{random_identifier, resolve_default_server, same_server};
use crate::tmux::Tmux;
use crate::topology::{parse_topology, topology_format};
use crate::version::check_version_output;
use crate::version::version_label;

/// The features this helper serves. The Node helper's others are not ported yet.
pub const SERVED_FEATURES: [Feature; 6] = [
    Feature::Workspaces,
    Feature::Tabs,
    Feature::Panes,
    Feature::PaneResize,
    Feature::WindowResize,
    Feature::PaneCapture,
];

/// Request ids remembered to refuse a repeated one.
const MAX_RECENT_REQUEST_IDS: usize = 4_096;
const TOPOLOGY_ATTEMPTS: usize = 3;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_QUEUED_REQUESTS: usize = 256;
/// One request line is already capped on its own.
const MAX_QUEUED_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// The same bound as one tmux command.
const OUTPUT_WRITE_DEADLINE: Duration = Duration::from_secs(10);
const REVISION_TICKS_PER_MILLISECOND: u64 = 1_000;
/// The largest integer JavaScript represents exactly; the Swift client reads revisions as
/// the Node helper wrote them.
const MAX_REVISION: u64 = (1 << 53) - 1;

pub struct Options {
    pub tmux: Tmux,
    /// The account's home directory, which `~` in a request's `cwd` expands against;
    /// empty when the account has none.
    pub home: String,
    pub helper_version: String,
    pub poll_interval: Duration,
}

/// Serves requests from `input` until it ends; the process's exit code.
pub fn serve<R, W>(input: R, output: W, options: Options) -> i32
where
    R: Read + Send + 'static,
    W: Write + AsRawFd,
{
    let mut writer = FrameWriter { output };
    let (label, tmux_status) = read_tmux_version(&options.tmux);
    let ready = Frame::Ready(ReadyFrame {
        helper_version: options.helper_version.clone(),
        tmux_version: label,
        features: if tmux_status.is_ok() {
            SERVED_FEATURES.to_vec()
        } else {
            Vec::new()
        },
    });
    if writer.send(&ready).is_err() {
        return 1;
    }
    let mut server = Server {
        options,
        tmux_status,
        session: None,
        recent: RecentIds::default(),
        exit_code: 0,
    };
    let requests = spawn_request_reader(input);
    match server.run(&requests, &mut writer) {
        Ok(()) => server.exit_code,
        Err(Failure::Fatal) => 1,
        Err(Failure::Output(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
            server.exit_code
        }
        Err(Failure::Output(error)) if error.kind() == io::ErrorKind::TimedOut => {
            eprintln!("rdx-term tmux-rpc: output_timeout");
            1
        }
        Err(Failure::Output(_)) => 1,
        Err(Failure::Request(error)) => {
            eprintln!("rdx-term tmux-rpc: {}", error.code);
            let frame = error_frame(error.code, &error.message, true, None, server.position());
            let _ = writer.send(&Frame::Error(frame));
            1
        }
    }
}

fn read_tmux_version(tmux: &Tmux) -> (String, Result<(), HelperError>) {
    let output = match tmux.version_output() {
        Ok(output) => output,
        Err(error) => return ("unavailable".to_owned(), Err(error)),
    };
    let label = version_label(&output).unwrap_or_else(|| "unavailable".to_owned());
    let status = check_version_output(&output)
        .map(|_| ())
        .map_err(|refusal| HelperError::new(refusal.code, refusal.message));
    (label, status)
}

/// Why a request, or the whole loop, stopped.
enum Failure {
    /// The request is answered with an error frame; the loop goes on unless it is fatal.
    Request(HelperError),
    /// A fatal `HelperError` was already emitted as an error frame; stop the RPC loop.
    Fatal,
    /// Stdout failed: nothing more can be said.
    Output(io::Error),
}

impl From<HelperError> for Failure {
    fn from(error: HelperError) -> Self {
        Self::Request(error)
    }
}

type Outcome = Result<(), Failure>;

trait Output: Write + AsRawFd {}

impl<T: Write + AsRawFd> Output for T {}

struct FrameWriter<W> {
    output: W,
}

impl<W: Output> FrameWriter<W> {
    fn send(&mut self, frame: &Frame) -> Outcome {
        let encoded = encode_frame(frame).map_err(protocol_failure)?;
        write_all_until(
            &self.output,
            &encoded,
            Instant::now() + OUTPUT_WRITE_DEADLINE,
        )
        .map_err(Failure::Output)
    }
}

/// Stdin and stdout on an SSH exec channel with no pty are one open file. Setting
/// `O_NONBLOCK` on stdout would make the next read return `EAGAIN` and end the helper.
fn write_all_until(output: &impl Output, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    let fd = output.as_raw_fd();
    if is_socket(fd) {
        send_all_until(fd, bytes, deadline)
    } else {
        write_all_on_thread(fd, bytes, deadline)
    }
}

fn is_socket(fd: RawFd) -> bool {
    let mut kind: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut kind as *mut libc::c_int).cast(),
            &mut len,
        ) == 0
    }
}

fn send_all_until(fd: RawFd, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        let sent =
            unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), libc::MSG_DONTWAIT) };
        if sent > 0 {
            bytes = &bytes[sent as usize..];
            continue;
        }
        if sent == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.kind() == io::ErrorKind::WouldBlock {
            wait_until_writable(fd, deadline)?;
            continue;
        }
        return Err(error);
    }
    Ok(())
}

/// A timeout leaves that thread blocked; the caller must not write the fd again.
fn write_all_on_thread(fd: RawFd, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    let bytes = bytes.to_vec();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(write_all_blocking(fd, &bytes));
    });
    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(io::ErrorKind::TimedOut.into()),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("stdout write stopped")),
    }
}

fn write_all_blocking(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
            continue;
        }
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
    Ok(())
}

fn wait_until_writable(fd: std::os::fd::RawFd, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let millis = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut poll, 1, millis.max(1)) };
        if ready > 0 {
            return Ok(());
        }
        if ready == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn protocol_failure(error: ProtocolError) -> HelperError {
    HelperError::new(error.code.as_str(), error.message)
}

/// The request ids seen most recently, oldest first.
#[derive(Default)]
struct RecentIds {
    order: VecDeque<String>,
    known: HashSet<String>,
}

impl RecentIds {
    /// Remembers `id`; false when it was already remembered.
    fn insert(&mut self, id: &str) -> bool {
        if !self.known.insert(id.to_owned()) {
            return false;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > MAX_RECENT_REQUEST_IDS {
            if let Some(oldest) = self.order.pop_front() {
                self.known.remove(&oldest);
            }
        }
        true
    }
}

/// Reads request lines on their own thread, so the loop can poll the topology while no
/// request arrives. A line that breaks the stream's rules ends it with a fatal error.
fn spawn_request_reader<R: Read + Send + 'static>(mut input: R) -> RequestQueue {
    let queue = RequestQueue::new();
    let incoming = queue.clone();
    thread::spawn(move || {
        let mut lines = LineReader::default();
        let mut buffer = vec![0_u8; READ_CHUNK_BYTES];
        let mut stopped = false;
        loop {
            let read = match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    incoming.push(Err(HelperError::fatal(
                        "input_failed",
                        "The tmux request stream could not be read",
                    )));
                    return;
                }
            };
            if stopped {
                continue;
            }
            for line in lines.feed(&buffer[..read]) {
                let is_fault = line.is_err();
                if !incoming.push(line) || is_fault {
                    stopped = true;
                    break;
                }
            }
        }
        if !stopped {
            if let Some(line) = lines.finish() {
                incoming.push(line);
            }
        }
        incoming.close();
    });
    queue
}

#[derive(Clone)]
struct RequestQueue {
    shared: Arc<RequestQueueShared>,
}

struct RequestQueueShared {
    inner: Mutex<RequestQueueInner>,
    ready: Condvar,
}

struct RequestQueueInner {
    lines: VecDeque<Result<String, HelperError>>,
    bytes: usize,
    /// One overflow already queued a fatal error. Later lines are discarded.
    faulted: bool,
    closed: bool,
}

impl RequestQueue {
    fn new() -> Self {
        Self {
            shared: Arc::new(RequestQueueShared {
                inner: Mutex::new(RequestQueueInner {
                    lines: VecDeque::new(),
                    bytes: 0,
                    faulted: false,
                    closed: false,
                }),
                ready: Condvar::new(),
            }),
        }
    }

    /// False means the reader keeps draining stdin and queues nothing else.
    fn push(&self, line: Result<String, HelperError>) -> bool {
        let mut guard = self.lock();
        if guard.faulted {
            return false;
        }
        let add = line.as_ref().map(String::len).unwrap_or(0);
        let over_limit = line.is_ok()
            && (guard.lines.len() >= MAX_QUEUED_REQUESTS
                || guard.bytes.saturating_add(add) > MAX_QUEUED_REQUEST_BYTES);
        if over_limit {
            guard.lines.push_back(Err(HelperError::fatal(
                "too_many_requests",
                "Too many tmux requests are waiting",
            )));
            guard.faulted = true;
            self.shared.ready.notify_one();
            return false;
        }
        guard.bytes += add;
        let accepted = line.is_ok();
        guard.lines.push_back(line);
        if !accepted {
            guard.faulted = true;
        }
        self.shared.ready.notify_one();
        accepted
    }

    fn close(&self) {
        let mut guard = self.lock();
        guard.closed = true;
        self.shared.ready.notify_one();
    }

    fn recv(&self) -> Result<Result<String, HelperError>, RecvTimeoutError> {
        let mut guard = self.lock();
        loop {
            if let Some(line) = Self::pop(&mut guard) {
                return Ok(line);
            }
            if guard.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            guard = self
                .shared
                .ready
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<String, HelperError>, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock();
        loop {
            if let Some(line) = Self::pop(&mut guard) {
                return Ok(line);
            }
            if guard.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecvTimeoutError::Timeout);
            }
            let (next, wait) = self
                .shared
                .ready
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
            if wait.timed_out() && guard.lines.is_empty() {
                return Err(if guard.closed {
                    RecvTimeoutError::Disconnected
                } else {
                    RecvTimeoutError::Timeout
                });
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RequestQueueInner> {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn pop(guard: &mut RequestQueueInner) -> Option<Result<String, HelperError>> {
        let line = guard.lines.pop_front()?;
        if let Ok(text) = &line {
            guard.bytes = guard.bytes.saturating_sub(text.len());
        }
        Some(line)
    }
}

/// NDJSON request lines: split at LF, one CR before it dropped, empty lines skipped, each
/// at most `MAX_REQUEST_BYTES` and UTF-8 (the Node helper's `NDJSONDecoder`).
#[derive(Default)]
struct LineReader {
    partial: Vec<u8>,
}

impl LineReader {
    fn feed(&mut self, chunk: &[u8]) -> Vec<Result<String, HelperError>> {
        let mut lines = Vec::new();
        let mut rest = chunk;
        while let Some(newline) = rest.iter().position(|&byte| byte == b'\n') {
            self.partial.extend_from_slice(&rest[..newline]);
            rest = &rest[newline + 1..];
            if self.partial.last() == Some(&b'\r') {
                self.partial.pop();
            }
            if let Some(line) = self.take_line() {
                lines.push(line);
            }
        }
        self.partial.extend_from_slice(rest);
        if self.partial.len() > MAX_REQUEST_BYTES {
            lines.push(Err(request_too_large()));
        }
        lines
    }

    fn finish(&mut self) -> Option<Result<String, HelperError>> {
        self.take_line()
    }

    fn take_line(&mut self) -> Option<Result<String, HelperError>> {
        let line = std::mem::take(&mut self.partial);
        if line.is_empty() {
            return None;
        }
        if line.len() > MAX_REQUEST_BYTES {
            return Some(Err(request_too_large()));
        }
        Some(
            String::from_utf8(line).map_err(|_| {
                HelperError::fatal("invalid_encoding", "NDJSON requests must use UTF-8")
            }),
        )
    }
}

fn request_too_large() -> HelperError {
    HelperError::fatal("request_too_large", "NDJSON request exceeds the size limit")
}

/// The loop's state: what tmux is, the session once attached, and the ids seen.
struct Server {
    options: Options,
    tmux_status: Result<(), HelperError>,
    session: Option<Session>,
    recent: RecentIds,
    exit_code: i32,
}

impl Server {
    fn position(&self) -> Option<(&str, u64)> {
        self.session.as_ref().map(Session::position)
    }

    fn run<W: Output>(&mut self, requests: &RequestQueue, out: &mut FrameWriter<W>) -> Outcome {
        // Discovery is polled on a schedule of its own, so a steady stream of requests does
        // not hold back unsolicited snapshots.
        let mut next_poll = Instant::now() + self.options.poll_interval;
        loop {
            let next = if self.session.is_some() {
                requests.recv_timeout(next_poll.saturating_duration_since(Instant::now()))
            } else {
                requests.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match next {
                Ok(Ok(line)) => self.handle_line(&line, out)?,
                Ok(Err(fault)) => return Err(Failure::Request(fault)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if self.session.is_some() && Instant::now() >= next_poll {
                self.poll(out)?;
                next_poll = Instant::now() + self.options.poll_interval;
            }
        }
    }

    /// An unsolicited snapshot when the topology changed; a non-fatal failure is reported
    /// and the loop goes on, while a fatal failure reports `fatal: true` and ends the loop.
    fn poll<W: Output>(&mut self, out: &mut FrameWriter<W>) -> Outcome {
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        match session.refresh(&self.options.tmux, out, None, false) {
            Err(Failure::Request(error)) => {
                let fatal = error.fatal;
                let code = error.code;
                let frame =
                    error_frame(code, &error.message, fatal, None, Some(session.position()));
                if fatal {
                    self.exit_code = 1;
                }
                out.send(&Frame::Error(frame))?;
                if fatal {
                    eprintln!("rdx-term tmux-rpc: {code}");
                    return Err(Failure::Fatal);
                }
                Ok(())
            }
            other => other,
        }
    }

    fn handle_line<W: Output>(&mut self, line: &str, out: &mut FrameWriter<W>) -> Outcome {
        let request = match parse_request(line, &self.options.home) {
            Ok(request) => request,
            Err(error) => {
                let frame = error_frame(
                    error.code.as_str(),
                    &error.message,
                    false,
                    error.request_id.as_deref(),
                    self.position(),
                );
                return out.send(&Frame::Error(frame));
            }
        };
        let request_id = request.request_id().to_owned();
        if !self.recent.insert(&request_id) {
            return self.refuse(
                out,
                &request_id,
                HelperError::new("duplicate_request_id", "request_id must be unique"),
            );
        }
        let result = match request {
            Request::Attach { .. } => self.attach(out, &request_id),
            other => self.handle_request(out, other),
        };
        match result {
            Err(Failure::Request(error)) => {
                let fatal = error.fatal;
                let code = error.code;
                if fatal {
                    self.exit_code = 1;
                }
                self.refuse(out, &request_id, error)?;
                if fatal {
                    eprintln!("rdx-term tmux-rpc: {code}");
                    return Err(Failure::Fatal);
                }
                Ok(())
            }
            other => other,
        }
    }

    fn refuse<W: Output>(
        &mut self,
        out: &mut FrameWriter<W>,
        request_id: &str,
        error: HelperError,
    ) -> Outcome {
        let frame = error_frame(
            error.code,
            &error.message,
            error.fatal,
            Some(request_id),
            self.position(),
        );
        out.send(&Frame::Error(frame))
    }

    fn attach<W: Output>(&mut self, out: &mut FrameWriter<W>, request_id: &str) -> Outcome {
        if self.session.is_some() {
            return Err(HelperError::new(
                "already_attached",
                "This helper is already discovering the default tmux server",
            )
            .into());
        }
        self.tmux_status.clone()?;
        let mut session = Session::new()?;
        let attached = session.refresh(&self.options.tmux, out, Some(request_id), true);
        if let Err(Failure::Request(error)) = attached {
            let fatal = error.fatal;
            let code = error.code;
            let frame = error_frame(
                code,
                &error.message,
                fatal,
                Some(request_id),
                Some(session.position()),
            );
            if fatal {
                self.exit_code = 1;
            }
            out.send(&Frame::Error(frame))?;
            if fatal {
                eprintln!("rdx-term tmux-rpc: {code}");
                return Err(Failure::Fatal);
            }
            return Ok(());
        }
        attached?;
        self.session = Some(session);
        Ok(())
    }

    fn handle_request<W: Output>(&mut self, out: &mut FrameWriter<W>, request: Request) -> Outcome {
        let Some(session) = self.session.as_mut() else {
            return Err(HelperError::new(
                "not_attached",
                "Attach to default tmux discovery before sending other requests",
            )
            .into());
        };
        session.handle(&self.options.tmux, out, request)
    }
}

/// Discovery of the default server: its epoch, the revision counter and the last snapshot.
struct Session {
    epoch: String,
    revision: u64,
    socket: Option<ServerIdentity>,
    workspaces: Vec<WorkspaceDescriptor>,
    /// The JSON of the last snapshot's workspaces, to emit a snapshot only on change.
    fingerprint: Option<String>,
    /// The epoch the request being served named, while one is served.
    request_epoch: Option<String>,
}

impl Session {
    fn new() -> Result<Self, HelperError> {
        Ok(Self {
            epoch: random_identifier()?,
            revision: revision_floor(0)?,
            socket: None,
            workspaces: Vec::new(),
            fingerprint: None,
            request_epoch: None,
        })
    }

    /// Refuses the request being served once its server was replaced under it (the Node
    /// helper's request guard), so nothing it asked for runs on, or answers for, another
    /// server.
    fn check_request_epoch(&self) -> Result<(), HelperError> {
        match &self.request_epoch {
            Some(epoch) if *epoch != self.epoch => Err(server_changed()),
            _ => Ok(()),
        }
    }

    fn position(&self) -> (&str, u64) {
        (&self.epoch, self.revision)
    }

    fn next_revision(&mut self) -> Result<u64, HelperError> {
        if self.revision >= MAX_REVISION {
            return Err(HelperError::fatal(
                "revision_exhausted",
                "The tmux revision counter was exhausted",
            ));
        }
        self.revision += 1;
        Ok(self.revision)
    }

    fn handle<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
        request: Request,
    ) -> Outcome {
        let request_id = request.request_id().to_owned();
        let epoch = match &request {
            Request::Refresh { server_epoch, .. }
            | Request::PaneResize { server_epoch, .. }
            | Request::WindowResize { server_epoch, .. }
            | Request::PaneCapture { server_epoch, .. } => server_epoch.clone(),
            _ => {
                return Err(HelperError::new(
                    "unsupported_request",
                    "rdx-term does not serve this request type yet",
                )
                .into())
            }
        };
        if epoch != self.epoch {
            return Err(HelperError::new(
                "server_epoch_mismatch",
                "The default tmux server identity no longer matches",
            )
            .into());
        }
        self.request_epoch = Some(epoch);
        let outcome = match request {
            Request::PaneResize {
                pane_id,
                direction,
                cells,
                ..
            } => {
                let flag = match direction {
                    Direction::Left => "-L",
                    Direction::Right => "-R",
                    Direction::Up => "-U",
                    Direction::Down => "-D",
                };
                let cells = cells.to_string();
                self.resize(
                    tmux,
                    out,
                    &request_id,
                    &pane_id,
                    ResizeTarget::Pane {
                        flag,
                        cells: &cells,
                    },
                )
            }
            Request::WindowResize {
                pane_id,
                columns,
                rows,
                ..
            } => {
                let (columns, rows) = (columns.to_string(), rows.to_string());
                self.resize(
                    tmux,
                    out,
                    &request_id,
                    &pane_id,
                    ResizeTarget::Window {
                        columns: &columns,
                        rows: &rows,
                    },
                )
            }
            Request::PaneCapture {
                pane_id,
                line_count,
                ..
            } => self.capture(tmux, out, &request_id, &pane_id, line_count),
            _ => self.refresh(tmux, out, Some(&request_id), true),
        };
        self.request_epoch = None;
        outcome
    }

    /// A snapshot of the topology: always when `force`, else only when it changed since the
    /// last one.
    fn refresh<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
        request_id: Option<&str>,
        force: bool,
    ) -> Outcome {
        let workspaces = self.query_topology(tmux, out)?;
        self.check_request_epoch()?;
        let fingerprint = serde_json::to_string(&workspaces).map_err(|_| {
            HelperError::new("topology_invalid", "The tmux topology could not be encoded")
        })?;
        if !force && self.fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return Ok(());
        }
        let revision = self.next_revision()?;
        self.workspaces = workspaces.clone();
        self.fingerprint = Some(fingerprint);
        out.send(&Frame::Snapshot(SnapshotFrame {
            request_id: request_id.map(str::to_owned),
            server_epoch: self.epoch.clone(),
            revision,
            workspaces,
            orphaned_bindings: None,
        }))
    }

    /// The default server's topology, checking that the server did not change while it was
    /// read; a changed server rotates the epoch first.
    fn query_topology<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
    ) -> Result<Vec<WorkspaceDescriptor>, Failure> {
        for _ in 0..TOPOLOGY_ATTEMPTS {
            let Some(resolved) = resolve_default_server(tmux)? else {
                self.replace_socket(out, None)?;
                return Ok(Vec::new());
            };
            self.replace_socket(out, Some(resolved.clone()))?;
            let format = topology_format();
            let listed =
                tmux.on_socket(&resolved.path, &["list-panes", "-a", "-F", &format], false)?;
            let workspaces = parse_topology(&output_lines(&listed.stdout))?;
            let rechecked = resolve_default_server(tmux)?;
            if same_server(Some(&resolved), rechecked.as_ref()) {
                return Ok(workspaces);
            }
            self.replace_socket(out, rechecked)?;
        }
        Err(HelperError::new(
            "server_changed",
            "The default tmux server changed during discovery",
        )
        .into())
    }

    /// Moves to `next`: a server that ended or was replaced is announced on its own epoch,
    /// then the epoch and revision floor of `next` take over.
    fn replace_socket<W: Output>(
        &mut self,
        out: &mut FrameWriter<W>,
        next: Option<ServerIdentity>,
    ) -> Outcome {
        if same_server(self.socket.as_ref(), next.as_ref()) {
            return Ok(());
        }
        if self.socket.is_some() {
            let revision = self.next_revision()?;
            let reason = if next.is_some() {
                "The default tmux server was replaced"
            } else {
                "The default tmux server ended"
            };
            out.send(&Frame::ServerEnded(ServerEndedFrame {
                server_epoch: self.epoch.clone(),
                revision,
                reason: reason.to_owned(),
            }))?;
        }
        self.epoch = match &next {
            Some(identity) => server_epoch(identity)?,
            None => random_identifier()?,
        };
        self.revision = revision_floor(self.revision)?;
        self.socket = next;
        self.workspaces.clear();
        self.fingerprint = None;
        Ok(())
    }

    fn require_pane(&self, pane_id: &str) -> Result<&str, HelperError> {
        self.workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find(|tab| tab.panes.iter().any(|pane| pane.id == pane_id))
            .map(|tab| tab.id.as_str())
            .ok_or_else(|| HelperError::new("pane_not_found", "The exact tmux pane does not exist"))
    }

    fn resize<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
        request_id: &str,
        pane_id: &str,
        target: ResizeTarget<'_>,
    ) -> Outcome {
        self.refresh(tmux, out, None, false)?;
        let tab_id = self.require_pane(pane_id)?.to_owned();
        let payload = match target {
            ResizeTarget::Pane { flag, cells } => {
                self.run_guarded(tmux, out, &["resize-pane", "-t", pane_id, flag, cells])?;
                ResultPayload::PaneResize {
                    pane_id: pane_id.to_owned(),
                }
            }
            ResizeTarget::Window { columns, rows } => {
                self.run_guarded(
                    tmux,
                    out,
                    &["resize-window", "-t", &tab_id, "-x", columns, "-y", rows],
                )?;
                ResultPayload::WindowResize {
                    pane_id: pane_id.to_owned(),
                }
            }
        };
        self.send_result(out, request_id, payload)?;
        self.refresh(tmux, out, None, true)
    }

    fn capture<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
        request_id: &str,
        pane_id: &str,
        line_count: u32,
    ) -> Outcome {
        self.refresh(tmux, out, None, false)?;
        self.require_pane(pane_id)?;
        let start = format!("-{line_count}");
        let captured = self.run_guarded(
            tmux,
            out,
            &["capture-pane", "-p", "-S", &start, "-t", pane_id],
        )?;
        let bounded = bounded_pane_capture(&captured, line_count, MAX_CAPTURE_BYTES);
        self.send_result(
            out,
            request_id,
            ResultPayload::PaneCapture {
                pane_id: pane_id.to_owned(),
                captured_data: bounded.data,
                captured_line_count: bounded.line_count,
                capture_truncated: bounded.truncated,
            },
        )
    }

    fn send_result<W: Output>(
        &mut self,
        out: &mut FrameWriter<W>,
        request_id: &str,
        payload: ResultPayload,
    ) -> Outcome {
        self.check_request_epoch()?;
        let revision = self.next_revision()?;
        out.send(&Frame::Result(ResultFrame {
            request_id: request_id.to_owned(),
            server_epoch: self.epoch.clone(),
            revision,
            payload,
        }))
    }

    /// Runs one command only on the server this session knows: the server is checked before
    /// and after, and tmux itself checks the server's lifetime and nonce before running it.
    /// Its stdout.
    fn run_guarded<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
        args: &[&str],
    ) -> Result<Vec<u8>, Failure> {
        let socket = self.require_current_server(tmux, out)?;
        let marker = format!("STDIO_SERVER_GUARD_MISMATCH_{}", random_identifier()?);
        let command = encode_tmux_command(args)?;
        let mismatch = encode_tmux_command(&["display-message", "-p", &marker])?;
        let guard = server_guard_format(&socket);
        let output = match tmux.on_socket(
            &socket.path,
            &["if-shell", "-F", &guard, &command, &mismatch],
            false,
        ) {
            Ok(output) => output,
            Err(error) => {
                self.require_current_server(tmux, out)?;
                return Err(error.into());
            }
        };
        if String::from_utf8_lossy(&output.stdout).trim() == marker {
            return Err(server_changed().into());
        }
        self.require_current_server(tmux, out)?;
        Ok(output.stdout)
    }

    /// The session's server, once the default server is shown to still be it.
    fn require_current_server<W: Output>(
        &mut self,
        tmux: &Tmux,
        out: &mut FrameWriter<W>,
    ) -> Result<ServerIdentity, Failure> {
        let known = self.socket.clone().ok_or_else(|| {
            HelperError::new("server_not_found", "No default tmux server is running")
        })?;
        let resolved = resolve_default_server(tmux)?;
        if !same_server(Some(&known), resolved.as_ref()) {
            self.replace_socket(out, resolved)?;
            return Err(server_changed().into());
        }
        Ok(known)
    }
}

enum ResizeTarget<'a> {
    Pane { flag: &'static str, cells: &'a str },
    Window { columns: &'a str, rows: &'a str },
}

fn server_changed() -> HelperError {
    HelperError::new(
        "server_changed",
        "The default tmux server changed during the request",
    )
}

/// The nonempty lines of a command's output.
fn output_lines(output: &[u8]) -> Vec<Vec<u8>> {
    output
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// The first revision of a new epoch: never below `previous` nor below the clock, so a
/// helper restarted on the same server does not repeat revisions while the clock moves on.
fn revision_floor(previous: u64) -> Result<u64, HelperError> {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok());
    let base = milliseconds
        .and_then(|ms| ms.checked_mul(REVISION_TICKS_PER_MILLISECOND))
        .filter(|&base| base <= MAX_REVISION)
        .ok_or_else(|| {
            HelperError::fatal(
                "revision_exhausted",
                "The tmux revision clock is outside the supported range",
            )
        })?;
    Ok(previous.max(base))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::FromRawFd;

    use super::*;

    #[test]
    fn a_stdout_write_nobody_reads_ends_at_the_deadline() {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let blob = vec![0_u8; 64 * 1024];
        loop {
            match writer.write(&blob) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        let started = Instant::now();
        let error = write_all_until(
            &writer,
            b"more",
            Instant::now() + Duration::from_millis(200),
        )
        .expect_err("a full socket accepts no more bytes");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        drop(reader);
    }

    #[test]
    fn a_pipe_write_nobody_reads_ends_at_the_deadline() {
        let mut ends = [0; 2];
        assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
        let reader = unsafe { std::fs::File::from_raw_fd(ends[0]) };
        let mut writer = unsafe { std::fs::File::from_raw_fd(ends[1]) };
        let flags = unsafe { libc::fcntl(ends[1], libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(ends[1], libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let blob = vec![0_u8; 64 * 1024];
        loop {
            match writer.write(&blob) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(unsafe { libc::fcntl(ends[1], libc::F_SETFL, flags) }, 0);
        let started = Instant::now();
        let error = write_all_until(
            &writer,
            b"more",
            Instant::now() + Duration::from_millis(200),
        )
        .expect_err("a full pipe accepts no more bytes");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        let left = unsafe { libc::fcntl(ends[1], libc::F_GETFL) };
        assert_eq!(left & libc::O_NONBLOCK, flags & libc::O_NONBLOCK);
        drop(reader);
        drop(writer);
    }

    #[test]
    fn fatal_request_error_stops_rpc_loop_without_processing_later_requests() {
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut out = FrameWriter { output: writer };
        let mut server = Server {
            options: Options {
                tmux: Tmux::new(
                    std::path::PathBuf::from("/usr/bin/false"),
                    Duration::from_secs(1),
                ),
                home: String::new(),
                helper_version: "test".to_owned(),
                poll_interval: Duration::from_secs(1),
            },
            tmux_status: Err(HelperError::fatal("test_fatal", "fatal failure")),
            session: None,
            recent: RecentIds::default(),
            exit_code: 0,
        };
        let queue = RequestQueue::new();
        queue.push(Ok(
            r#"{"protocol":"stdio-tmux","version":2,"type":"attach","request_id":"req-1","accept_pane_reset_chunks":true}"#
                .to_owned(),
        ));
        queue.push(Ok(
            r#"{"protocol":"stdio-tmux","version":2,"type":"attach","request_id":"req-2","accept_pane_reset_chunks":true}"#
                .to_owned(),
        ));
        queue.close();

        let outcome = server.run(&queue, &mut out);
        assert!(matches!(outcome, Err(Failure::Fatal)));
        assert_eq!(server.exit_code, 1);
        drop(out);

        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "loop must stop after first fatal frame: {lines:?}"
        );
        let frame: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(frame["type"], "error");
        assert_eq!(frame["request_id"], "req-1");
        assert_eq!(frame["code"], "test_fatal");
        assert_eq!(frame["fatal"], true);
    }

    #[test]
    fn poll_preserves_fatal_flag_and_stops_rpc_loop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "rdx-term-poll-fatal-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_tmux = dir.join("tmux");
        std::fs::write(
            &fake_tmux,
            "#!/bin/sh\necho 'no server running' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut out = FrameWriter { output: writer };
        let mut server = Server {
            options: Options {
                tmux: Tmux::new(fake_tmux, Duration::from_secs(2)),
                home: String::new(),
                helper_version: "test".to_owned(),
                poll_interval: Duration::from_secs(1),
            },
            tmux_status: Ok(()),
            session: Some(Session {
                epoch: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
                revision: MAX_REVISION,
                socket: None,
                workspaces: Vec::new(),
                fingerprint: None,
                request_epoch: None,
            }),
            recent: RecentIds::default(),
            exit_code: 0,
        };

        let outcome = server.poll(&mut out);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(outcome, Err(Failure::Fatal)));
        assert_eq!(server.exit_code, 1);
        drop(out);

        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let frame: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(frame["type"], "error");
        assert_eq!(frame["code"], "revision_exhausted");
        assert_eq!(frame["fatal"], true);
    }
}
