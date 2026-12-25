#[cfg(feature = "host")]
use crate::HostStatus;
use crate::{AvailabilityTiming, Error, HostInstance};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{timeout_at, Instant},
};
const PREFIX: &[u8; 8] = b"RDXTIME3";
const MAX_FRAME: usize = 1024;
/// The longest `query` waits for a host's answer, whatever later deadline its caller names.
/// Public because a caller that shows how long the question can take must name this limit.
pub const QUERY_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnverifiedTiming {
    nonce: [u8; 16],
    pub instance: HostInstance,
    pub availability: AvailabilityTiming,
    pub available: bool,
}
#[cfg(feature = "host")]
pub struct PendingTiming {
    socket: TcpStream,
    nonce: [u8; 16],
    until: Instant,
}
/// What a host says to the timing question, which any device on its network may ask before
/// it has paired: made only by [`UnpairedAvailability::answer`], and so never from a clock
/// that counts sessions.
#[cfg(feature = "host")]
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimingAnswer {
    pub available: bool,
    pub availability: AvailabilityTiming,
}

/// A host's availability as a device that has not paired with it is told: whether the host
/// listens with the permissions and the desktop that `HostStatus::available` asks for, and
/// since when, but never whether a session is open. That stays in the status a paired or
/// Tailscale viewer is given. While a session holds the desktop, what the host says of its
/// permissions and desktop is the session's, so the answer keeps what the host said of them
/// before; the listener is always the host's own of the moment.
#[cfg(feature = "host")]
#[derive(Default)]
pub struct UnpairedAvailability {
    clock: crate::AvailabilityClock,
    /// Whether the permissions and the desktop were ready by what the host last said of them
    /// while no session held the desktop.
    is_desktop_ready: Option<bool>,
}
#[cfg(feature = "host")]
impl UnpairedAvailability {
    /// Notes the host's status as it changes. `is_desktop_held` is true while a session, or
    /// what follows one until the host has measured its desktop again, decides what the status
    /// says of the permissions and the desktop. The status's own `availability` is not read.
    pub fn note(&mut self, status: &HostStatus, is_desktop_held: bool) {
        let available = self.counts(status, is_desktop_held);
        self.clock.sample(available);
    }
    /// The answer to one timing question, for the host's status now, held as in `note`.
    pub fn answer(&mut self, status: &HostStatus, is_desktop_held: bool) -> TimingAnswer {
        let available = self.counts(status, is_desktop_held);
        TimingAnswer {
            available,
            availability: self.clock.sample(available),
        }
    }
    /// Available as `HostStatus::available` says, with the held permissions and desktop and
    /// as if no session were open. Held before the host has said anything of its desktop, it
    /// is not available.
    fn counts(&mut self, status: &HostStatus, is_desktop_held: bool) -> bool {
        // A capture that may not have stopped is a fault of the host, not a session: it admits
        // nobody until it has recovered, however long that takes, and every list reads it as
        // not ready. It is never held.
        if status.occupancy == "cleanup_uncertain" {
            self.is_desktop_ready = Some(false);
            return false;
        }
        if !is_desktop_held {
            let listening_and_vacant = HostStatus {
                availability: AvailabilityTiming::default(),
                listener: "listening".into(),
                occupancy: "vacant".into(),
                ..status.clone()
            };
            self.is_desktop_ready = Some(listening_and_vacant.available());
        }
        status.listener == "listening" && self.is_desktop_ready == Some(true)
    }
}
#[cfg(feature = "host")]
impl PendingTiming {
    pub(super) async fn read(mut socket: TcpStream, until: Instant) -> Result<Self, Error> {
        let until = until.min(Instant::now() + Duration::from_secs(3));
        let mut bytes = [0; 24];
        timeout_at(until, socket.read_exact(&mut bytes))
            .await
            .map_err(|_| Error::HandshakeTimeout)?
            .map_err(|_| Error::Io)?;
        if &bytes[..8] != PREFIX || bytes[8..] == [0; 16] {
            return Err(Error::InvalidProtocol);
        }
        Ok(Self {
            socket,
            nonce: bytes[8..].try_into().unwrap(),
            until,
        })
    }
    pub async fn respond(
        mut self,
        instance: HostInstance,
        answer: TimingAnswer,
    ) -> Result<(), Error> {
        let response = UnverifiedTiming {
            nonce: self.nonce,
            instance,
            available: answer.available,
            availability: answer.availability,
        };
        let bytes = serde_json::to_vec(&response).map_err(|_| Error::InvalidProtocol)?;
        if bytes.len() > MAX_FRAME {
            return Err(Error::LimitExceeded);
        }
        timeout_at(self.until, async {
            self.socket.write_u16(bytes.len() as u16).await?;
            self.socket.write_all(&bytes).await?;
            self.socket.shutdown().await
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)?
        .map_err(|_| Error::Io)
    }
}
pub async fn query(route: SocketAddr, until: Instant) -> Result<UnverifiedTiming, Error> {
    timeout_at(until.min(Instant::now() + QUERY_LIMIT), async {
        let mut socket = TcpStream::connect(route).await.map_err(|_| Error::Io)?;
        let nonce = super::random().map_err(|_| Error::Io)?;
        socket.write_all(PREFIX).await.map_err(|_| Error::Io)?;
        socket.write_all(&nonce).await.map_err(|_| Error::Io)?;
        let size = socket.read_u16().await.map_err(|_| Error::Io)? as usize;
        if size == 0 || size > MAX_FRAME {
            return Err(Error::LimitExceeded);
        }
        let mut bytes = vec![0; size];
        socket.read_exact(&mut bytes).await.map_err(|_| Error::Io)?;
        let response: UnverifiedTiming =
            serde_json::from_slice(&bytes).map_err(|_| Error::InvalidProtocol)?;
        if response.nonce != nonce {
            return Err(Error::InvalidProtocol);
        }
        Ok(response)
    })
    .await
    .map_err(|_| Error::HandshakeTimeout)?
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, server) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        (client.unwrap(), server.unwrap().0)
    }
    /// The terminal interface shows `QUERY_LIMIT` as the longest its question to an address can
    /// take, so the query has to end there by itself.
    #[tokio::test(start_paused = true)]
    async fn a_query_nobody_answers_ends_at_its_own_limit_before_a_later_deadline() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let asked = Instant::now();
        let answer = query(silent.local_addr().unwrap(), asked + QUERY_LIMIT * 2).await;
        assert!(matches!(answer, Err(Error::HandshakeTimeout)));
        let waited = asked.elapsed();
        let slack = Duration::from_millis(50);
        assert!(waited >= QUERY_LIMIT && waited < QUERY_LIMIT + slack);
    }
    #[tokio::test]
    async fn fragmented_prefix_is_bounded_and_preserves_nonce_binding() {
        let (mut client, server) = sockets().await;
        let task = tokio::spawn(PendingTiming::read(
            server,
            Instant::now() + Duration::from_secs(1),
        ));
        for byte in PREFIX {
            client.write_all(&[*byte]).await.unwrap();
        }
        client.write_all(&[7; 16]).await.unwrap();
        let pending = task.await.unwrap().unwrap();
        assert_eq!(pending.nonce, [7; 16]);
    }
    /// A released viewer reads one frame of a host's answer, two length bytes and this
    /// JSON, and refuses a field in it that it does not know. It does not wait for the end
    /// of the connection, so bytes after the frame would pass it unread: that a host of
    /// this build writes the one frame and then closes is held here, not by a viewer. The
    /// answer is compared byte for byte with what a released host writes.
    #[tokio::test]
    async fn a_hosts_answer_is_one_frame_of_exactly_the_bytes_a_released_host_writes() {
        let (mut client, server) = sockets().await;
        let until = Instant::now() + Duration::from_secs(1);
        let asked = tokio::spawn(PendingTiming::read(server, until));
        client.write_all(PREFIX).await.unwrap();
        client.write_all(&[7; 16]).await.unwrap();
        let answer = TimingAnswer {
            available: true,
            availability: AvailabilityTiming {
                generation: 3,
                available_age_ms: Some(1500),
                uncertainty_ms: 250,
                valid: true,
            },
        };
        let instance = "a".repeat(64).parse().unwrap();
        let pending = asked.await.unwrap().unwrap();
        pending.respond(instance, answer).await.unwrap();
        let mut answered = Vec::new();
        client.read_to_end(&mut answered).await.unwrap();
        let json = format!(
            r#"{{"nonce":[7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7],"instance":"{}","availability":{{"generation":3,"available_age_ms":1500,"uncertainty_ms":250,"valid":true}},"available":true}}"#,
            "a".repeat(64)
        );
        let frame = [&(json.len() as u16).to_be_bytes()[..], json.as_bytes()].concat();
        assert_eq!(answered, frame);
    }
    fn status(listener: &str, capability: [&str; 3], occupancy: &str) -> HostStatus {
        HostStatus {
            availability: AvailabilityTiming::default(),
            listener: listener.into(),
            screen_capture: capability[0].into(),
            accessibility: capability[1].into(),
            desktop: capability[2].into(),
            occupancy: occupancy.into(),
        }
    }
    const MEASURED: [&str; 3] = ["verified", "verified", "preflight_verified"];
    const UNMEASURED: [&str; 3] = ["unknown", "unknown", "not_attempted"];
    /// What a device that has not paired is told, of the parts that do not run with time.
    fn told(view: &mut UnpairedAvailability, status: &HostStatus, held: bool) -> (bool, u64) {
        view.note(status, held);
        let answer = view.answer(status, held);
        assert!(answer.availability.valid);
        (answer.available, answer.availability.generation)
    }
    /// Any device on the host's network may ask the timing question without pairing, so what
    /// it is told must not say when the desktop is in use: not by `available`, and not by a
    /// generation that moves as a session begins and ends. A Windows host says nothing of its
    /// desktop during a session and until it has measured it again afterwards, which is held.
    #[test]
    fn an_unpaired_device_is_told_the_same_while_a_session_is_open_as_while_none_is() {
        let mut view = UnpairedAvailability::default();
        let vacant = status("listening", MEASURED, "vacant");
        let before = told(&mut view, &vacant, false);
        assert_eq!(before, (true, 2));
        for (capability, occupancy) in [
            (MEASURED, "admitting"),
            (UNMEASURED, "in_use"),
            (UNMEASURED, "draining"),
            (UNMEASURED, "vacant"),
        ] {
            let during = status("listening", capability, occupancy);
            assert_eq!(told(&mut view, &during, true), before, "{occupancy}");
        }
        assert_eq!(told(&mut view, &vacant, false), before);
    }
    /// What the timing question is for: it still says when the host stops listening, also
    /// while a session is open, when it loses a permission, and when its desktop measures as
    /// not ready once a session has let it go.
    #[test]
    fn a_change_that_is_no_session_still_moves_the_unpaired_answer() {
        let mut view = UnpairedAvailability::default();
        let vacant = status("listening", MEASURED, "vacant");
        assert_eq!(told(&mut view, &vacant, false), (true, 2));
        let in_use = status("listening", UNMEASURED, "in_use");
        assert_eq!(told(&mut view, &in_use, true), (true, 2));
        let stopped = status("starting", UNMEASURED, "in_use");
        assert_eq!(told(&mut view, &stopped, true), (false, 3));
        assert_eq!(told(&mut view, &in_use, true), (true, 4));
        let failed = status("listening", UNMEASURED, "vacant");
        assert_eq!(told(&mut view, &failed, false), (false, 5));
        assert_eq!(told(&mut view, &vacant, false), (true, 6));
        let revoked = [MEASURED[0], "not_granted", MEASURED[2]];
        let revoked = status("listening", revoked, "vacant");
        assert_eq!(told(&mut view, &revoked, false), (false, 7));
    }
    #[tokio::test]
    async fn truncated_and_unknown_prefixes_cannot_become_timing_requests() {
        for bytes in [
            b"RDXTIME2abcdefghijklmnop".as_slice(),
            b"RDXTIME3",
            b"RDXTIME3\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        ] {
            let (mut client, server) = sockets().await;
            client.write_all(bytes).await.unwrap();
            client.shutdown().await.unwrap();
            assert!(
                PendingTiming::read(server, Instant::now() + Duration::from_millis(100))
                    .await
                    .is_err()
            );
        }
        let (_client, server) = sockets().await;
        assert!(matches!(
            PendingTiming::read(server, Instant::now() + Duration::from_millis(20)).await,
            Err(Error::HandshakeTimeout)
        ));
    }
}
