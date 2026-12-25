//! Asking a running macOS host to show its own permission setup window.
//!
//! macOS gives Screen Recording and Accessibility to the program that asks for them. A host
//! started in the background (`rdx host --detach`, sign-in startup, and the RDX app's Start
//! hosting) keeps that window hidden, so it never asks, and System Settings then lists no
//! RDX Host to switch on. This request makes the running host show the window, whose Allow
//! buttons ask macOS as RDX Host. It opens no permission itself and changes no setting.
//!
//! The request is optional: a host from before it closes the connection unanswered. It
//! travels only over the host's control socket, which admits only a process of the same
//! account, as `rdx devices forget` does. A host that does not serve it (a Linux host) is
//! refused before it is held, and the host loop answers a held one on the main thread once
//! the window was shown, so the answer is the host's own word.
use crate::connect_host as connect_running_host;
use crate::{invalid, read_socket, write, Message};
use std::os::unix::net::UnixStream as Stream;
use std::{io, time::Duration};

/// The host answers on its next tick, every 20 ms, unless its main thread is busy.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The host's word for a request it does not serve, or cannot take now.
pub(crate) const UNAVAILABLE: &str = "permission_setup_unavailable";

/// What the running host did with the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionSetupOutcome {
    /// Its setup window is in front.
    Shown,
    /// Screen Recording and Accessibility both work, so there is nothing to set up and no
    /// window was shown.
    AlreadyAllowed,
    /// It took no request now: it is stopping, another one is waiting, or it does not serve
    /// the request.
    Unavailable,
    /// No answer, or another answer than these.
    Failed,
}

impl PermissionSetupOutcome {
    fn message(self) -> Message {
        let code = match self {
            Self::Shown => return Message::PermissionSetupShown { shown: true },
            Self::AlreadyAllowed => return Message::PermissionSetupShown { shown: false },
            Self::Unavailable => UNAVAILABLE,
            Self::Failed => crate::forget::FAILED,
        };
        Message::Error { code: code.into() }
    }

    fn from_message(message: Message) -> Self {
        match message {
            Message::PermissionSetupShown { shown: true } => Self::Shown,
            Message::PermissionSetupShown { shown: false } => Self::AlreadyAllowed,
            Message::Error { code } if code == UNAVAILABLE => Self::Unavailable,
            _ => Self::Failed,
        }
    }
}

/// A held request for the host loop. Dropping it unanswered reports failure.
pub struct PermissionSetupRequest {
    stream: Option<Stream>,
}

impl PermissionSetupRequest {
    pub(crate) fn new(stream: Stream) -> Self {
        Self {
            stream: Some(stream),
        }
    }

    /// Says whether the window was shown (`true`) or both permissions already work.
    pub fn respond(mut self, shown: bool) -> io::Result<()> {
        let outcome = if shown {
            PermissionSetupOutcome::Shown
        } else {
            PermissionSetupOutcome::AlreadyAllowed
        };
        match self.stream.take() {
            Some(mut stream) => write(&mut stream, outcome.message()),
            None => Err(invalid("permission setup request already answered")),
        }
    }
}

impl Drop for PermissionSetupRequest {
    fn drop(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = write(&mut stream, PermissionSetupOutcome::Failed.message());
        }
    }
}

/// The answer to a request the host does not hold.
pub(crate) fn reject(stream: &mut Stream) -> io::Result<()> {
    write(stream, PermissionSetupOutcome::Unavailable.message())
}

/// How asking the running host to show its permission setup ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPermissionSetup {
    Answered(PermissionSetupOutcome),
    /// No host answers on the local control socket.
    NotRunning,
    /// The host closed the request without an answer: it predates the request.
    Unsupported,
}

/// Asks the running host of this account to show its permission setup window.
pub fn show_permission_setup_on_running_host() -> HostPermissionSetup {
    match connect_running_host() {
        Ok(mut stream) => show_over(&mut stream),
        // A host that is there but did not take the connection in time.
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            HostPermissionSetup::Answered(PermissionSetupOutcome::Failed)
        }
        Err(_) => HostPermissionSetup::NotRunning,
    }
}

fn show_over(stream: &mut Stream) -> HostPermissionSetup {
    if write(stream, Message::ShowPermissionSetup {}).is_err() {
        return HostPermissionSetup::Unsupported;
    }
    match read_socket(stream, REPLY_TIMEOUT) {
        Ok(message) => HostPermissionSetup::Answered(PermissionSetupOutcome::from_message(message)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            HostPermissionSetup::Unsupported
        }
        Err(_) => HostPermissionSetup::Answered(PermissionSetupOutcome::Failed),
    }
}

/// Over a socket pair; the host's side is tested against a running host's control socket in
/// `local.rs`.
#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn asked(reply: Option<Message>) -> HostPermissionSetup {
        let (mut client, mut host) = Stream::pair().unwrap();
        let worker = thread::spawn(move || {
            let question = read_socket(&mut host, Duration::from_secs(2));
            assert!(matches!(question, Ok(Message::ShowPermissionSetup {})));
            if let Some(reply) = reply {
                write(&mut host, reply).unwrap();
            }
        });
        let answer = show_over(&mut client);
        worker.join().unwrap();
        answer
    }

    /// Only the host's own word that it showed the window is taken for shown; a closed
    /// question is a host from before the request, and any other answer is a failure.
    #[test]
    fn only_the_hosts_own_answer_says_the_window_was_shown() {
        assert_eq!(
            asked(Some(Message::PermissionSetupShown { shown: true })),
            HostPermissionSetup::Answered(PermissionSetupOutcome::Shown)
        );
        assert_eq!(
            asked(Some(Message::PermissionSetupShown { shown: false })),
            HostPermissionSetup::Answered(PermissionSetupOutcome::AlreadyAllowed)
        );
        assert_eq!(
            asked(Some(Message::Error {
                code: UNAVAILABLE.into()
            })),
            HostPermissionSetup::Answered(PermissionSetupOutcome::Unavailable)
        );
        assert_eq!(
            asked(Some(Message::Error {
                code: "instance_mismatch".into()
            })),
            HostPermissionSetup::Answered(PermissionSetupOutcome::Failed)
        );
        assert_eq!(
            asked(Some(Message::PairingStartsReset {})),
            HostPermissionSetup::Answered(PermissionSetupOutcome::Failed)
        );
        assert_eq!(asked(None), HostPermissionSetup::Unsupported);
    }

    /// A request the host loop drops unanswered says it failed, and one answered says what
    /// the loop said.
    #[test]
    fn a_held_request_answers_once_and_a_dropped_one_says_it_failed() {
        let (mut client, host) = Stream::pair().unwrap();
        drop(PermissionSetupRequest::new(host));
        let dropped = read_socket(&mut client, Duration::from_secs(2)).unwrap();
        assert_eq!(
            PermissionSetupOutcome::from_message(dropped),
            PermissionSetupOutcome::Failed
        );

        let (mut client, host) = Stream::pair().unwrap();
        PermissionSetupRequest::new(host).respond(true).unwrap();
        let shown = read_socket(&mut client, Duration::from_secs(2)).unwrap();
        assert_eq!(
            PermissionSetupOutcome::from_message(shown),
            PermissionSetupOutcome::Shown
        );
        // Nothing more is written: the next read finds the end of the stream.
        assert_eq!(
            read_socket(&mut client, Duration::from_secs(2))
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );
    }
}
