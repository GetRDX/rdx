//! Forgetting a saved LAN pairing through the running host, which owns the pairing store.
//!
//! The request and its answer are the same on every platform. Only the channel differs: the
//! host's control socket on macOS and Linux, its control pipe on Windows. Each admits only a
//! process of the same account at both ends, and on Windows only one in the same session,
//! where the command also refuses a host below medium integrity (or below a lower command).
#[cfg(unix)]
use crate::connect_host as connect_running_host;
#[cfg(windows)]
use crate::windows::connect_running_host;
#[cfg(windows)]
use crate::PipeStream as Stream;
use crate::{invalid, read_socket, write, Message};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::{
    io,
    time::{Duration, Instant},
};

/// Hex digits of the 44-byte public key that identifies a paired device.
const PEER_KEY_HEX: usize = 88;
/// The host answers after one revocation in its own store; the store bounds that write.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long before the command stops waiting the host's answer has to be on its way.
const REPLY_MARGIN: Duration = Duration::from_secs(1);

const CHANGED: &str = "pairing_changed";
/// Also the words of a host's answer to a reset of its pairing starts (`pairing_starts.rs`).
pub(crate) const NOT_OWNED: &str = "pairing_not_owned";
pub(crate) const FAILED: &str = "pairing_failed";

pub(crate) fn valid_peer_key(value: &str) -> bool {
    value.len() == PEER_KEY_HEX
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn encode(key: &[u8]) -> String {
    key.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode(value: &str) -> io::Result<Vec<u8>> {
    if !valid_peer_key(value) {
        return Err(invalid("invalid pairing key"));
    }
    (0..value.len())
        .step_by(2)
        .map(|at| {
            u8::from_str_radix(&value[at..at + 2], 16).map_err(|_| invalid("invalid pairing key"))
        })
        .collect()
}

/// What the running host did with a forget request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgetOutcome {
    /// Revoked in the host's store at this new generation. Sessions from the peer are closed.
    Forgotten(u64),
    /// The pairing changed since it was listed.
    Changed,
    /// The host runs without LAN pairing storage, so the caller may revoke it directly.
    NotOwned,
    Failed,
}
impl ForgetOutcome {
    fn message(self) -> Message {
        let code = match self {
            Self::Forgotten(generation) => return Message::PairingForgotten { generation },
            Self::Changed => CHANGED,
            Self::NotOwned => NOT_OWNED,
            Self::Failed => FAILED,
        };
        Message::Error { code: code.into() }
    }
    fn from_message(message: Message) -> Self {
        match message {
            Message::PairingForgotten { generation } => Self::Forgotten(generation),
            Message::Error { code } if code == CHANGED => Self::Changed,
            Message::Error { code } if code == NOT_OWNED => Self::NotOwned,
            _ => Self::Failed,
        }
    }
}

/// A pending request for the host loop. Dropping it unanswered reports failure.
pub struct ForgetRequest {
    peer_key: Vec<u8>,
    generation: u64,
    stream: Option<Stream>,
    /// When the host took the request in, which is when its command began to wait.
    arrived: Instant,
}
impl ForgetRequest {
    pub(crate) fn new(peer_key: &str, generation: u64, stream: Stream) -> io::Result<Self> {
        Ok(Self {
            peer_key: decode(peer_key)?,
            generation,
            stream: Some(stream),
            arrived: Instant::now(),
        })
    }
    /// When the host's answer has to be on its way. The command that asked waits a little
    /// longer and then tells its user that the device could not be forgotten. A host that
    /// is still opening its pairing store holds a request back no longer than a revoke
    /// could end by this, and then tells it that nothing was forgotten. A host that has
    /// its store revokes however late its loop comes to the request: the owner asked for
    /// the device to be forgotten, and a busy loop must not keep it paired.
    pub fn answer_by(&self) -> Instant {
        self.arrived + (REPLY_TIMEOUT - REPLY_MARGIN)
    }
    pub fn peer_key(&self) -> &[u8] {
        &self.peer_key
    }
    /// The generation the caller listed; a different current generation is [`ForgetOutcome::Changed`].
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn respond(mut self, outcome: ForgetOutcome) -> io::Result<()> {
        match self.stream.take() {
            Some(mut stream) => write(&mut stream, outcome.message()),
            None => Err(invalid("forget request already answered")),
        }
    }
}
impl Drop for ForgetRequest {
    fn drop(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = write(&mut stream, ForgetOutcome::Failed.message());
        }
    }
}

pub(crate) fn reject(stream: &mut Stream, outcome: ForgetOutcome) -> io::Result<()> {
    write(stream, outcome.message())
}

/// How asking the running host to forget a pairing ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostForget {
    Answered(ForgetOutcome),
    /// No host answers on the local control socket or pipe.
    NotRunning,
    /// The host closed the request without an answer: it predates forgetting while running.
    Unsupported,
}

/// Asks the running host for this user to revoke one saved pairing in its own store. A host
/// that is there but kept busy by other commands past the wait has forgotten nothing, and
/// is not taken for no host.
pub fn forget_on_running_host(peer_key: &[u8], generation: u64) -> HostForget {
    match connect_running_host() {
        Ok(mut stream) => forget_over(&mut stream, peer_key, generation),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            HostForget::Answered(ForgetOutcome::Failed)
        }
        Err(_) => HostForget::NotRunning,
    }
}

fn forget_over(stream: &mut Stream, peer_key: &[u8], generation: u64) -> HostForget {
    let request = Message::ForgetPairing {
        peer_key: encode(peer_key),
        generation,
    };
    if write(stream, request).is_err() {
        return HostForget::Unsupported;
    }
    match read_socket(stream, REPLY_TIMEOUT) {
        Ok(message) => HostForget::Answered(ForgetOutcome::from_message(message)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            ) =>
        {
            HostForget::Unsupported
        }
        Err(_) => HostForget::Answered(ForgetOutcome::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read;
    use std::io::Cursor;

    fn key() -> Vec<u8> {
        (0..44).collect()
    }

    #[test]
    fn forget_messages_round_trip_and_reject_malformed_keys() {
        for message in [
            Message::ForgetPairing {
                peer_key: encode(&key()),
                generation: 3,
            },
            Message::PairingForgotten { generation: 4 },
        ] {
            let expected = serde_json::to_value(&message).unwrap();
            let mut bytes = Vec::new();
            write(&mut bytes, message).unwrap();
            let actual = read(&mut Cursor::new(bytes)).unwrap();
            assert_eq!(serde_json::to_value(actual).unwrap(), expected);
        }
        for peer_key in [
            encode(&key()).to_uppercase(),
            encode(&key()[..43]),
            format!("{}0", encode(&key())),
            "g".repeat(PEER_KEY_HEX),
        ] {
            let mut bytes = Vec::new();
            write(
                &mut bytes,
                Message::ForgetPairing {
                    peer_key,
                    generation: 0,
                },
            )
            .unwrap();
            assert!(read(&mut Cursor::new(bytes)).is_err());
        }
        assert_eq!(decode(&encode(&key())).unwrap(), key());
    }

    #[test]
    fn outcomes_map_to_and_from_host_replies() {
        for outcome in [
            ForgetOutcome::Forgotten(7),
            ForgetOutcome::Changed,
            ForgetOutcome::NotOwned,
            ForgetOutcome::Failed,
        ] {
            assert_eq!(ForgetOutcome::from_message(outcome.message()), outcome);
        }
        assert_eq!(
            ForgetOutcome::from_message(Message::Error {
                code: "something_else".into()
            }),
            ForgetOutcome::Failed
        );
    }

    /// Over a socket pair; the Windows pipe has its own test in `windows.rs`, against a host.
    #[cfg(unix)]
    #[test]
    fn host_answer_unanswered_drop_and_legacy_close_are_distinct() {
        use std::{os::unix::net::UnixStream, thread};
        let answered = |respond: fn(ForgetRequest)| {
            let (mut client, mut host) = UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                let Message::ForgetPairing {
                    peer_key,
                    generation,
                } = read_socket(&mut host, Duration::from_secs(2)).unwrap()
                else {
                    panic!("expected a forget request");
                };
                let request = ForgetRequest::new(&peer_key, generation, host).unwrap();
                assert_eq!(request.peer_key(), key());
                assert_eq!(request.generation(), 2);
                respond(request);
            });
            let result = forget_over(&mut client, &key(), 2);
            worker.join().unwrap();
            result
        };
        assert_eq!(
            answered(|request| request.respond(ForgetOutcome::Forgotten(3)).unwrap()),
            HostForget::Answered(ForgetOutcome::Forgotten(3))
        );
        assert_eq!(
            answered(|request| request.respond(ForgetOutcome::Changed).unwrap()),
            HostForget::Answered(ForgetOutcome::Changed)
        );
        assert_eq!(answered(drop), HostForget::Answered(ForgetOutcome::Failed));

        let (mut client, mut legacy) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            // An older host cannot parse the request and closes without replying.
            let _ = read_socket(&mut legacy, Duration::from_secs(2));
        });
        assert_eq!(forget_over(&mut client, &key(), 2), HostForget::Unsupported);
        worker.join().unwrap();
    }
}
