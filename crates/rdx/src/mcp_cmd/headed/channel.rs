//! One terminal connection to the app's owner, and the keep-alive of an attached one.
//!
//! The owner answers an agent's requests one at a time, in order, and keeps its terminal for
//! [`AGENT_LEASE`] after each request and each answer. So a request is sent and its answer
//! read under one lock, which the keep-alive takes too: nothing the keep-alive sends can come
//! between a request and its answer. A connection whose answer did not come, or came wrong,
//! is closed and never used again, since a late answer would be taken for the next request's.
//! A screenshot's answer is its header and then the chunks of its planes, all read under the
//! same lock.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rdx_agent::{DriverError, DriverErrorKind};
use rdx_control::client_owner::wire::{
    AgentReply, AgentRequest, AgentScreenshot, ErrorCode, TerminalCommand, TerminalEvent,
};
use rdx_control::client_owner::AGENT_LEASE;
use rdx_words::agent::headed as words;

use super::OpenOwner;
use crate::owner_client::Connection;

/// How long an answer may take. The app gives up a clipboard action after 10 s and answers
/// then, so this leaves it room; the owner's lease of 15 s covers the wait.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(14);
/// An attached terminal that sent nothing for this long asks how its window is, which keeps
/// it well inside the lease.
const KEEP_ALIVE: Duration = Duration::from_secs(AGENT_LEASE.as_secs() / 3);
/// How often the keep-alive looks whether the terminal was idle that long.
const KEEP_ALIVE_LOOK: Duration = Duration::from_secs(1);
/// A round trip older than this is asked for again before input is paced by it.
const RTT_FRESH: Duration = Duration::from_secs(1);

/// A terminal connection, while it can still be used.
pub(super) struct Channel {
    connection: Option<Connection>,
    /// The owner answered on it: an end after that is the connection's, not a refusal of
    /// the agent's words by an owner that does not know them.
    has_answered: bool,
    last_sent: Instant,
    /// The window's round trip, from the last answer that gave one.
    rtt: Option<Duration>,
    rtt_at: Option<Instant>,
}

impl Channel {
    pub(super) fn open(open: &OpenOwner) -> Result<Self, DriverError> {
        let connection = open().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                DriverError::new(DriverErrorKind::Unavailable, words::APP_NOT_RUNNING)
            }
            _ => DriverError::new(
                DriverErrorKind::Failed,
                words::app_unreachable(&error.to_string()),
            ),
        })?;
        Ok(Self {
            connection: Some(connection),
            has_answered: false,
            last_sent: Instant::now(),
            rtt: None,
            rtt_at: None,
        })
    }

    /// What the owner answers `request`.
    pub(super) fn ask(&mut self, request: AgentRequest) -> Result<AgentReply, DriverError> {
        self.carry(request, |_, reply| Ok(reply))
    }

    /// The window's picture: its header and its planes, or the answer the app gave instead,
    /// such as a refusal.
    pub(super) fn screenshot(&mut self) -> Result<Result<Shot, AgentReply>, DriverError> {
        self.carry(
            AgentRequest::Screenshot {},
            |connection, reply| match reply {
                AgentReply::Screenshot { screenshot } => {
                    let planes = planes(connection, &screenshot)?;
                    Ok(Ok(Shot { screenshot, planes }))
                }
                other => Ok(Err(other)),
            },
        )
    }

    /// Sends `request` and reads its answer, and what `read` reads after it, before the
    /// next request can go.
    fn carry<T>(
        &mut self,
        request: AgentRequest,
        read: impl FnOnce(&mut Connection, AgentReply) -> Result<T, Failure>,
    ) -> Result<T, DriverError> {
        let Some(connection) = self.connection.as_mut() else {
            return Err(closed());
        };
        self.last_sent = Instant::now();
        let answer = exchange(connection, request).and_then(|reply| {
            let rtt = rtt_of(&reply);
            read(connection, reply).map(|carried| (rtt, carried))
        });
        match answer {
            Ok((rtt, carried)) => {
                self.has_answered = true;
                if let Some(rtt) = rtt {
                    self.rtt = rtt;
                    self.rtt_at = Some(Instant::now());
                }
                Ok(carried)
            }
            Err(Failure::Refused(code)) => Err(owner_error(code)),
            Err(Failure::Broken(error)) => {
                let told = self.broken(&error);
                self.close();
                Err(told)
            }
            Err(Failure::BrokenScreenshot) => {
                self.close();
                Err(DriverError::new(
                    DriverErrorKind::Failed,
                    words::SCREENSHOT_BROKEN,
                ))
            }
        }
    }

    /// The round trip input is paced by, asked for again once it is old.
    pub(super) fn rtt(&mut self) -> Option<Duration> {
        let is_fresh = self.rtt_at.is_some_and(|at| at.elapsed() < RTT_FRESH);
        if !is_fresh {
            let _ = self.ask(AgentRequest::Info {});
        }
        self.rtt
    }

    pub(super) fn is_open(&self) -> bool {
        self.connection.is_some()
    }

    pub(super) fn close(&mut self) {
        if let Some(connection) = self.connection.as_mut() {
            connection.close();
        }
        self.connection = None;
    }

    fn broken(&self, error: &io::Error) -> DriverError {
        let message = match error.kind() {
            io::ErrorKind::TimedOut => words::APP_NOT_ANSWERING.to_owned(),
            // An owner without the agent's words closes a terminal that sends them.
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe if !self.has_answered => {
                words::APP_SERVES_NO_AGENT.to_owned()
            }
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::WriteZero => words::APP_CONNECTION_CLOSED.to_owned(),
            _ => words::app_unreachable(&error.to_string()),
        };
        DriverError::new(DriverErrorKind::Failed, message)
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.close();
    }
}

/// A screenshot as the app's owner sent it: its header, and its planes as the header says.
pub(super) struct Shot {
    pub(super) screenshot: AgentScreenshot,
    pub(super) planes: Vec<u8>,
}

enum Failure {
    /// The owner refused the request and keeps the terminal.
    Refused(ErrorCode),
    /// The connection can no longer be trusted to pair answers with requests.
    Broken(io::Error),
    /// A screenshot's chunks did not follow its header as it said, so what comes next on the
    /// connection cannot be told apart from them.
    BrokenScreenshot,
}

/// The round trip an answer says, where it is one that says it.
fn rtt_of(reply: &AgentReply) -> Option<Option<Duration>> {
    let AgentReply::Info { info } = reply else {
        return None;
    };
    let rtt = info.stats.rtt_us;
    Some(rtt.map(|us| Duration::from_micros(u64::from(us))))
}

/// The planes of `screenshot`, from the chunks that follow its header: as many as it said,
/// each numbered in turn, and together exactly as long as its planes. Anything else on the
/// connection meanwhile breaks it.
fn planes(connection: &mut Connection, screenshot: &AgentScreenshot) -> Result<Vec<u8>, Failure> {
    let length = screenshot.planes_len();
    let mut planes = Vec::new();
    let mut go_on = || Ok(());
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    for expected in 0..screenshot.chunks {
        let event = connection
            .wait(deadline, &mut go_on)
            .map_err(Failure::Broken)?;
        match event {
            TerminalEvent::AgentChunk { index, bytes }
                if index == expected && planes.len() + bytes.len() <= length =>
            {
                planes.extend_from_slice(&bytes);
            }
            _ => return Err(Failure::BrokenScreenshot),
        }
    }
    if planes.len() == length {
        Ok(planes)
    } else {
        Err(Failure::BrokenScreenshot)
    }
}

fn exchange(connection: &mut Connection, request: AgentRequest) -> Result<AgentReply, Failure> {
    let mut go_on = || Ok(());
    let command = TerminalCommand::Agent { request };
    connection
        .send(&command, &mut go_on)
        .map_err(Failure::Broken)?;
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    match connection.wait(deadline, &mut go_on) {
        Ok(TerminalEvent::Agent { reply }) => Ok(reply),
        Ok(TerminalEvent::Error { code }) => Err(Failure::Refused(code)),
        Ok(_) => Err(Failure::Broken(io::Error::new(
            io::ErrorKind::InvalidData,
            "the app answered with something other than an agent's answer",
        ))),
        Err(error) => Err(Failure::Broken(error)),
    }
}

fn owner_error(code: ErrorCode) -> DriverError {
    match code {
        // Refused outside a development app: the WebRTC viewer's owner, or an app without
        // agent support, or a release build.
        ErrorCode::InvalidRequest => {
            DriverError::new(DriverErrorKind::Unavailable, words::APP_SERVES_NO_AGENT)
        }
        ErrorCode::Busy => DriverError::new(DriverErrorKind::Failed, words::APP_BUSY),
        ErrorCode::Unavailable => {
            DriverError::new(DriverErrorKind::Unavailable, words::APP_NOT_ANSWERING)
        }
        ErrorCode::Expired => {
            DriverError::new(DriverErrorKind::NotConnected, words::APP_CONNECTION_CLOSED)
        }
        other => DriverError::new(
            DriverErrorKind::Failed,
            words::app_unreachable(&format!("{other:?}")),
        ),
    }
}

fn closed() -> DriverError {
    DriverError::new(DriverErrorKind::NotConnected, words::APP_CONNECTION_CLOSED)
}

/// An attached window's terminal, kept alive while it lasts. Dropping it detaches the window
/// and closes the terminal.
pub(super) struct Link {
    shared: Arc<Shared>,
    keeper: Option<JoinHandle<()>>,
}

struct Shared {
    channel: Mutex<Channel>,
    is_stopping: Mutex<bool>,
    wake: Condvar,
}

impl Link {
    /// Keeps `channel`, whose agent attached a window, alive until the link is dropped.
    pub(super) fn keep(channel: Channel) -> Result<Self, DriverError> {
        let shared = Arc::new(Shared {
            channel: Mutex::new(channel),
            is_stopping: Mutex::new(false),
            wake: Condvar::new(),
        });
        let kept = Arc::clone(&shared);
        let keeper = std::thread::Builder::new()
            .name("rdx-mcp-keep-alive".into())
            .spawn(move || keep_alive(&kept))
            .map_err(|error| {
                DriverError::new(
                    DriverErrorKind::Failed,
                    words::app_unreachable(&error.to_string()),
                )
            })?;
        Ok(Self {
            shared,
            keeper: Some(keeper),
        })
    }

    pub(super) fn channel(&self) -> MutexGuard<'_, Channel> {
        self.shared.channel()
    }
}

impl Shared {
    fn channel(&self) -> MutexGuard<'_, Channel> {
        self.channel.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopping(&self) -> MutexGuard<'_, bool> {
        self.is_stopping
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        {
            let mut channel = self.shared.channel();
            if channel.is_open() {
                // The window is let go of by the owner when the terminal closes anyway; the
                // detach says so at once.
                let _ = channel.ask(AgentRequest::Detach {});
            }
            channel.close();
        }
        *self.shared.stopping() = true;
        self.shared.wake.notify_all();
        // Joined with no lock held: the keeper may be waiting for the channel.
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
    }
}

/// Asks how the window is whenever the terminal was idle for [`KEEP_ALIVE`], until the link
/// stops or the connection is gone.
fn keep_alive(shared: &Shared) {
    loop {
        let stopping = shared.stopping();
        let (stopping, _) = shared
            .wake
            .wait_timeout_while(stopping, KEEP_ALIVE_LOOK, |is_stopping| !*is_stopping)
            .unwrap_or_else(PoisonError::into_inner);
        if *stopping {
            return;
        }
        drop(stopping);
        let mut channel = shared.channel();
        if !channel.is_open() {
            return;
        }
        if channel.last_sent.elapsed() >= KEEP_ALIVE {
            let _ = channel.ask(AgentRequest::Info {});
        }
    }
}
