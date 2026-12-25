//! The starts of the running host's pairing code: why its last code takes no more of them,
//! which a surface asks before it would open the next code by itself, and the owner's reset of
//! the host's daily budget of them.
//!
//! Both requests are optional additions to the local control protocol. A reset that a host
//! closes unanswered is one it predates, and the command resets the store itself under its
//! role lock; a question about starts that is closed unanswered is no answer, and nothing is
//! opened on it. They travel only over the host's control socket on macOS and Linux,
//! and its control pipe on Windows, which admit only a process of the same account (and on
//! Windows refuse a host below medium integrity), as `rdx devices forget` does.
#[cfg(unix)]
use crate::connect_host as connect_running_host;
#[cfg(windows)]
use crate::windows::connect_running_host;
#[cfg(windows)]
use crate::PipeStream as Stream;
use crate::{invalid, read_socket, write, HostInstance, Message, PairingLimit};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::{
    io,
    time::{Duration, Instant},
};

/// The host answers what it knows at once; a reset waits for one write of its store.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long before the command stops waiting the host's answer to a reset has to be on its way.
const REPLY_MARGIN: Duration = Duration::from_secs(1);

/// What a host said of the starts of the code it opened last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitAnswer {
    /// Its code still takes starts, it paired, or it has none.
    Unlimited,
    Limited(PairingLimit),
    /// No answer: no host answers, another host answered, the question was closed unanswered
    /// (a host busy with other commands drops a connection so), or no answer came in time.
    Failed,
}

/// Asks the running host `instance` why the code it opened last takes no more starts. A surface
/// that would open the next code by itself asks this first, and opens none while the answer is
/// [`LimitAnswer::Limited`]; whoever used the starts up needed no code to do so.
pub fn pairing_limit_on_running_host(instance: &HostInstance) -> LimitAnswer {
    match connect_running_host() {
        Ok(mut stream) => limit_over(&mut stream, instance),
        Err(_) => LimitAnswer::Failed,
    }
}

fn limit_over(stream: &mut Stream, instance: &HostInstance) -> LimitAnswer {
    let question = Message::InspectPairing {
        instance: instance.clone(),
    };
    if write(stream, question).is_err() {
        return LimitAnswer::Failed;
    }
    match read_socket(stream, REPLY_TIMEOUT) {
        Ok(Message::PairingWindow {
            instance: actual,
            limit,
        }) if actual == *instance => limit.map_or(LimitAnswer::Unlimited, LimitAnswer::Limited),
        Ok(_) | Err(_) => LimitAnswer::Failed,
    }
}

/// What the running host did with a reset of its daily pairing starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetOutcome {
    /// The starts it counted are forgiven.
    Reset,
    /// The host runs without LAN pairing storage, so the caller may reset the store itself.
    NotOwned,
    Failed,
}
impl ResetOutcome {
    fn message(self) -> Message {
        let code = match self {
            Self::Reset => return Message::PairingStartsReset {},
            Self::NotOwned => crate::forget::NOT_OWNED,
            Self::Failed => crate::forget::FAILED,
        };
        Message::Error { code: code.into() }
    }
    fn from_message(message: Message) -> Self {
        match message {
            Message::PairingStartsReset {} => Self::Reset,
            Message::Error { code } if code == crate::forget::NOT_OWNED => Self::NotOwned,
            _ => Self::Failed,
        }
    }
}

/// A pending reset for the host loop. Dropping it unanswered reports failure.
pub struct StartsResetRequest {
    stream: Option<Stream>,
    /// When the host took the request in, which is when its command began to wait.
    arrived: Instant,
}
impl StartsResetRequest {
    pub(crate) fn new(stream: Stream) -> Self {
        Self {
            stream: Some(stream),
            arrived: Instant::now(),
        }
    }
    /// When the host's answer has to be on its way: the command that asked waits a little
    /// longer and then says that nothing was reset.
    pub fn answer_by(&self) -> Instant {
        self.arrived + (REPLY_TIMEOUT - REPLY_MARGIN)
    }
    pub fn respond(mut self, outcome: ResetOutcome) -> io::Result<()> {
        match self.stream.take() {
            Some(mut stream) => write(&mut stream, outcome.message()),
            None => Err(invalid("reset request already answered")),
        }
    }
}
impl Drop for StartsResetRequest {
    fn drop(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = write(&mut stream, ResetOutcome::Failed.message());
        }
    }
}

pub(crate) fn reject(stream: &mut Stream) -> io::Result<()> {
    write(stream, ResetOutcome::Failed.message())
}

/// The answer to a question about the starts of a host that is not this one, which the asker
/// takes for no answer.
pub(crate) fn mismatch(stream: &mut Stream) -> io::Result<()> {
    let code = "instance_mismatch".into();
    write(stream, Message::Error { code })
}

/// How asking the running host to reset its daily pairing starts ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostReset {
    Answered(ResetOutcome),
    /// No host answers on the local control socket or pipe.
    NotRunning,
    /// The host closed the request without an answer: it predates the reset.
    Unsupported,
}

/// Asks the running host for this user to forgive the pairing starts it counted in the last
/// 24 hours of its running, in its own store. A host that is there but kept busy by other
/// commands past the wait has reset nothing, and is not taken for no host.
pub fn reset_starts_on_running_host() -> HostReset {
    match connect_running_host() {
        Ok(mut stream) => reset_over(&mut stream),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            HostReset::Answered(ResetOutcome::Failed)
        }
        Err(_) => HostReset::NotRunning,
    }
}

fn reset_over(stream: &mut Stream) -> HostReset {
    if write(stream, Message::ResetPairingStarts {}).is_err() {
        return HostReset::Unsupported;
    }
    match read_socket(stream, REPLY_TIMEOUT) {
        Ok(message) => HostReset::Answered(ResetOutcome::from_message(message)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            ) =>
        {
            HostReset::Unsupported
        }
        Err(_) => HostReset::Answered(ResetOutcome::Failed),
    }
}

/// Over a socket pair; the host's side is tested against a running host's control socket in
/// `local.rs`.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, thread};

    fn instance() -> HostInstance {
        "a".repeat(64).parse().unwrap()
    }

    /// A host that answers, one that answers for another host, and one that closes the question
    /// unanswered, as a host whose control socket is busy drops a connection: only the first
    /// is believed. A question closed unanswered is no answer, so no code is opened on it.
    #[test]
    fn a_limit_is_believed_only_from_the_host_asked_and_a_closed_question_is_no_answer() {
        let asked = |reply: Option<Message>| {
            let (mut client, mut host) = UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                let question = read_socket(&mut host, Duration::from_secs(2));
                if let Some(reply) = reply {
                    assert!(matches!(question, Ok(Message::InspectPairing { .. })));
                    write(&mut host, reply).unwrap();
                }
            });
            let answer = limit_over(&mut client, &instance());
            worker.join().unwrap();
            answer
        };
        let window = |instance, limit| Message::PairingWindow { instance, limit };
        assert_eq!(
            asked(Some(window(instance(), Some(PairingLimit::Daily)))),
            LimitAnswer::Limited(PairingLimit::Daily)
        );
        assert_eq!(
            asked(Some(window(instance(), None))),
            LimitAnswer::Unlimited
        );
        let other = "b".repeat(64).parse().unwrap();
        assert_eq!(
            asked(Some(window(other, Some(PairingLimit::Code)))),
            LimitAnswer::Failed
        );
        // What a host answers when asked about another host.
        let refused = Message::Error {
            code: "instance_mismatch".into(),
        };
        assert_eq!(asked(Some(refused)), LimitAnswer::Failed);
        assert_eq!(asked(None), LimitAnswer::Failed);
    }

    #[test]
    fn a_reset_answer_an_unanswered_drop_and_an_older_host_are_distinct() {
        let answered = |respond: fn(StartsResetRequest)| {
            let (mut client, mut host) = UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                let question = read_socket(&mut host, Duration::from_secs(2)).unwrap();
                assert!(matches!(question, Message::ResetPairingStarts {}));
                respond(StartsResetRequest::new(host));
            });
            let result = reset_over(&mut client);
            worker.join().unwrap();
            result
        };
        assert_eq!(
            answered(|request| request.respond(ResetOutcome::Reset).unwrap()),
            HostReset::Answered(ResetOutcome::Reset)
        );
        assert_eq!(
            answered(|request| request.respond(ResetOutcome::NotOwned).unwrap()),
            HostReset::Answered(ResetOutcome::NotOwned)
        );
        assert_eq!(answered(drop), HostReset::Answered(ResetOutcome::Failed));

        let (mut client, mut older) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            // An older host cannot parse the request and closes without replying.
            let _ = read_socket(&mut older, Duration::from_secs(2));
        });
        assert_eq!(reset_over(&mut client), HostReset::Unsupported);
        worker.join().unwrap();
    }
}
