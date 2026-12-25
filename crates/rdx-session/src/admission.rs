#[cfg(feature = "experimental-lan")]
use crate::lan::host_identity::Acceptance;
#[cfg(all(feature = "host", feature = "experimental-lan"))]
use crate::peer_name::{self, Report};
#[cfg(any(test, feature = "experimental-lan"))]
use crate::thumbnail::ThumbnailAnswer;
#[cfg(feature = "host")]
use crate::{
    access,
    apps::MAX_APPS,
    connection::{RefusedConnection, Verdict},
};
use crate::{
    apps::{AppsAnswer, HostApp},
    connection::{AdmissionProtocol, AuthorizedConnection, ConnectionIdentity, PeerIdentity},
    dial,
    maintenance::{self, Ask, BuildAnswer, Greeting, Heard, UpdateAnswer},
    mode::{DesktopRequest, Features, HostKey, Transport},
    tailscale::Authority,
    transport::Negotiated,
    Error, HostInstance, PublicAddress, PublicTarget, Role, Session,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
#[cfg(feature = "host")]
use std::collections::{HashMap, VecDeque};
#[cfg(any(feature = "host", feature = "experimental-lan"))]
use std::net::IpAddr;
use std::{future::Future, net::SocketAddr, task::Poll, time::Duration};
use tokio::{
    io::AsyncReadExt,
    net::TcpStream,
    time::{timeout_at, Instant},
};
#[cfg(feature = "host")]
use tokio::{
    io::AsyncWriteExt,
    task::{Id, JoinSet},
    time::sleep_until,
};

pub use rdx_protocol::PUBLIC_PORT;
const VERSION: u8 = rdx_protocol::SESSION_PROTOCOL;

/// What a host signs its Tailscale acceptances with: its long-term identity. A build without
/// the LAN store has none, and its acceptances carry no key.
#[cfg(all(feature = "host", feature = "experimental-lan"))]
pub(crate) type Signer = crate::lan::HostIdentity;
#[cfg(all(feature = "host", not(feature = "experimental-lan")))]
#[derive(Clone)]
pub(crate) enum Signer {}

/// What a viewer knows a Tailscale host by besides its own check: the keys it pinned, and the
/// key pinned for the host this connection reached. Nothing over LAN, where TLS proved the
/// key, nor on a connection that pins a scanned key of its own
/// ([`AuthorizedConnection::pinned`]).
#[derive(Clone, Default)]
struct Known {
    #[cfg(feature = "experimental-lan")]
    pins: Option<std::sync::Arc<dyn crate::pins::Pins>>,
    #[cfg(feature = "experimental-lan")]
    pinned: Option<HostKey>,
}

impl Known {
    /// Knows the host by the key pinned for it in `pins`, once that is looked up.
    #[cfg(feature = "experimental-lan")]
    fn pinning(pins: std::sync::Arc<dyn crate::pins::Pins>) -> Self {
        Self {
            pins: Some(pins),
            pinned: None,
        }
    }

    /// Reads the key pinned for the host `stream` reached, where this side has pins.
    async fn look_up(&mut self, stream: &AuthorizedConnection) -> Result<(), Error> {
        #[cfg(feature = "experimental-lan")]
        if let Some(pins) = &self.pins {
            let node = stream.identity().remote_node.node()?;
            self.pinned = pins.pinned(node).await?;
        }
        #[cfg(not(feature = "experimental-lan"))]
        let _ = stream;
        Ok(())
    }

    /// The key pinned for the host this connection reached.
    fn pinned(&self) -> Option<HostKey> {
        #[cfg(feature = "experimental-lan")]
        return self.pinned;
        #[cfg(not(feature = "experimental-lan"))]
        None
    }

    /// Pins `believed`, a key whose signature over an answer of the host at `stream` verified,
    /// where this side pins keys and had none for that host. A pin that cannot be saved by
    /// `until` is left, and the answer stands: its signature verified.
    async fn pin(&self, stream: &AuthorizedConnection, believed: Option<HostKey>, until: Instant) {
        #[cfg(feature = "experimental-lan")]
        if let (Some(pins), None, Some(key)) = (&self.pins, self.pinned, believed) {
            if let Ok(node) = stream.identity().remote_node.node() {
                pins.pin(node, key, until).await;
            }
        }
        #[cfg(not(feature = "experimental-lan"))]
        let _ = (stream, believed, until);
    }
}
#[cfg(feature = "host")]
const CAPACITY: usize = 4;
/// Connections a host holds from one source while a check of that source runs, which it
/// judges one at a time, the oldest first, as each check of the source ends. Several programs
/// on one computer often check a host at the same moment (the RDX app's home list, `rdx tui`,
/// an agent's `rdx mcp`, `rdx list`, a join's own check): one running check and three held.
#[cfg(feature = "host")]
const HELD_PER_SOURCE: usize = 3;
/// Connections a host holds in all. A device has at most two tailnet addresses, so one device
/// holds at most six and leaves room for others, and a source that opens many connections
/// costs the host no more sockets or memory than these and its running checks. A connection
/// beyond either bound is closed as it comes, as one from a source being checked was before.
#[cfg(feature = "host")]
const HELD: usize = CAPACITY * 2;
const DEADLINE: Duration = Duration::from_secs(15);
const STATUS_DEADLINE: Duration = Duration::from_secs(4);
const MAX_PACKET: usize = 4096;
/// The longest frame of an apps answer, the one admission frame longer than [`MAX_PACKET`]. A
/// host that has more apps than fit sends those that do and says it has more.
const MAX_APPS_PACKET: usize = 64 * 1024;
/// How long an apps request may take: the host reads its installed apps to answer.
const APPS_DEADLINE: Duration = Duration::from_secs(10);
/// The longest frame of a thumbnail answer: the base64 of the largest picture, a third longer
/// than its bytes, and the rest of the frame beside it. Only a thumbnail answer is read with it.
const MAX_THUMBNAIL_PACKET: usize = 136 * 1024;
/// How long a pinned thumbnail request may take, from its dial to its answer: a phone asks
/// for one picture of each computer it lists, and one that does not answer by then shows none.
#[cfg(feature = "experimental-lan")]
const PINNED_THUMBNAIL_DEADLINE: Duration = Duration::from_secs(6);
/// How long a build request may take: the host reads its last update's receipt to answer.
const BUILD_DEADLINE: Duration = Duration::from_secs(10);
/// How long an update request may take: the host starts its updater and waits for its first
/// word before it answers.
const UPDATE_DEADLINE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostStatus {
    pub availability: crate::AvailabilityTiming,
    pub listener: String,
    pub screen_capture: String,
    pub accessibility: String,
    pub desktop: String,
    pub occupancy: String,
}

impl HostStatus {
    pub fn available(&self) -> bool {
        self.listener == "listening"
            && matches!(
                (
                    self.screen_capture.as_str(),
                    self.accessibility.as_str(),
                    self.desktop.as_str()
                ),
                ("granted", "granted", "verification_pending")
                    | ("verified", "verified", "preflight_verified")
            )
            && self.occupancy == "vacant"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostIdentity {
    pub node: String,
    pub instance: HostInstance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostObservation {
    pub host: HostIdentity,
    pub status: HostStatus,
    pub address: SocketAddr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopTarget {
    Direct(PublicTarget),
    Observed {
        address: SocketAddr,
        host: HostIdentity,
    },
}

/// What a host does for the desktop session it is asked for. These are the host's own facts,
/// which whoever runs the host states. Admission asks nobody else about them, and reads them
/// only for a peer it already let in: they change what a session is, never who gets one.
///
/// A host runs only `direct` sessions (issue 402 removed the hosts' WebRTC sessions), so a
/// `webrtc` request is never honoured, and the default is a host that runs none.
#[cfg(feature = "host")]
#[derive(Clone, Default)]
pub struct DesktopService {
    /// Whether this host can run a `direct` session now.
    serves_direct: bool,
    /// The feature names this host honours when a request asks for them.
    features: Features,
    #[cfg(feature = "experimental-lan")]
    identity: Option<crate::lan::HostIdentity>,
}

impl AdmissionMessage {
    /// The key and signature an answer carries, and the answer without them.
    fn without_key(mut self) -> (Option<String>, Option<String>, Self) {
        let (key, signature) = match &mut self {
            Self::Accepted {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Status {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Apps {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Thumbnail {
                host_key,
                host_key_signature,
                ..
            } => (host_key.take(), host_key_signature.take()),
            _ => (None, None),
        };
        (key, signature, self)
    }

    /// The key and signature an answer carries, whatever it answers.
    fn key(&self) -> (Option<String>, Option<String>) {
        match self {
            Self::Accepted {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Status {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Apps {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Thumbnail {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Busy {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Unavailable {
                host_key,
                host_key_signature,
                ..
            } => (host_key.clone(), host_key_signature.clone()),
            _ => (None, None),
        }
    }
}

#[cfg(feature = "host")]
impl DesktopService {
    /// A host that cannot run a session now: every peer it let in that asks for one, of either
    /// transport, is answered `Unavailable`.
    pub fn unavailable() -> Self {
        Self::default()
    }

    /// A host that runs `direct` sessions, and that honours `features` when a request asks for
    /// them. One that shares its desktop for viewing only leaves `input` out. A `webrtc`
    /// request is answered `Unavailable` all the same.
    pub fn with_direct(features: Features) -> Self {
        Self {
            serves_direct: true,
            features,
            #[cfg(feature = "experimental-lan")]
            identity: None,
        }
    }

    /// The host's identity. Its key then goes out, signed, in the acceptance of a session
    /// over Tailscale, where no TLS proves it. A service without one signs with the identity
    /// the host's listener was given ([`crate::TailnetListener::admit_next_signed`]), and a
    /// host with neither sends no key.
    #[cfg(feature = "experimental-lan")]
    pub fn signed_by(mut self, identity: crate::lan::HostIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Whether this host runs a `direct` session now, the only session any host runs: what a
    /// host's status goes by, since it is available to no viewer while it runs none.
    pub fn serves_direct(&self) -> bool {
        self.serves_direct
    }

    /// What this service signs its acceptances with, where it was given that.
    fn identity(&self) -> Option<&Signer> {
        #[cfg(feature = "experimental-lan")]
        return self.identity.as_ref();
        #[cfg(not(feature = "experimental-lan"))]
        None
    }

    /// The features this host honours of what `asked` asks for, or None when it cannot run
    /// the session at all: a `webrtc` session, which no host runs, or a `direct` one on a
    /// host that cannot run that now.
    fn honoured(&self, asked: &DesktopRequest) -> Option<Features> {
        let can_run = asked.transport == Transport::Direct && self.serves_direct;
        can_run.then(|| asked.features.kept_by(&self.features))
    }
}

/// What a peer that a host let in asks of it. Only a host is asked anything.
#[cfg(feature = "host")]
pub enum AuthenticatedIntent {
    Status(PendingRequest),
    Desktop(PendingRequest),
}

#[cfg(feature = "host")]
pub struct PendingRequest {
    #[cfg(feature = "experimental-lan")]
    _expiry: Option<crate::connection::ConnectionExpiry>,
    stream: AuthorizedConnection,
    session: [u8; 32],
    operation: Operation,
    /// What a desktop request asked of the session. None for a status request.
    asked: Option<DesktopRequest>,
    /// The nonce a `direct` desktop request named, which the host's key signs over.
    viewer_nonce: Option<[u8; 32]>,
    /// What a maintenance request asks. Its operation is then [`Operation::Status`], so that
    /// a host that does not answer maintenance answers it as a status request
    /// ([`PendingRequest::status`]).
    maintenance: Option<Ask>,
    instance: HostInstance,
    deadline: Instant,
    /// What the host signs its answer with over Tailscale, where it holds its identity.
    identity: Option<Signer>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    Status,
    Desktop,
    /// The apps the host can open for an `app-window` session. A host from before it reads
    /// no such request and closes.
    Apps,
    /// A small picture of the host's main display. A host from before it reads no such
    /// request and closes.
    Thumbnail,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum AdmissionMessage {
    Hello {
        version: u8,
        session: [u8; 32],
        host_node: PeerIdentity,
        host_instance: HostInstance,
        client_node: PeerIdentity,
    },
    Request {
        version: u8,
        session: [u8; 32],
        operation: Operation,
        host_node: PeerIdentity,
        host_instance: HostInstance,
        /// What carries the session's media. Every desktop request names it, and a status
        /// request does not.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<Transport>,
        /// The features a desktop request would use, which may be none. A status request has
        /// no list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        features: Option<Features>,
        /// 32 fresh bytes of the viewer's own, which a host that sends its key signs over
        /// with it. Only a request over Tailscale names it, where no TLS proves the key. A
        /// host signs for no request without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer_nonce: Option<[u8; 32]>,
    },
    Accepted {
        version: u8,
        session: [u8; 32],
        /// The request's transport, echoed.
        transport: Transport,
        /// The requested features this host will honour.
        features: Features,
        /// The host's long-term key, base64 of its 44-byte SPKI, and the key's signature over
        /// this acceptance, base64 of 64 bytes. Both or neither, and only over Tailscale in
        /// answer to a request with a nonce. The key admits nobody.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    #[cfg(feature = "experimental-lan")]
    LanAccepted {
        version: u8,
        session: [u8; 32],
        challenge: [u8; 32],
        /// The request's transport, echoed.
        transport: Transport,
        /// The requested features this host will honour.
        features: Features,
        /// Sent only on connections that negotiated the platform report, since older
        /// helpers reject unknown fields. It selects keyboard defaults, never authorization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_platform: Option<crate::PeerPlatform>,
    },
    #[cfg(feature = "experimental-lan")]
    LanAcknowledged {
        version: u8,
        session: [u8; 32],
        challenge: [u8; 32],
        /// The helper's own name. Sent only on connections that negotiated it, since older
        /// hosts reject unknown fields. It labels the pairing in the host's lists, never
        /// authorization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer_name: Option<String>,
    },
    Busy {
        version: u8,
        session: [u8; 32],
        /// The host's key and its signature, as in [`Self::Accepted`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    Status {
        version: u8,
        session: [u8; 32],
        host_instance: HostInstance,
        snapshot: HostStatus,
        /// The host's key and its signature, as in [`Self::Accepted`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    /// A Tailscale host's answer, in place of its hello, to a device it knows for one of its
    /// owner's and does not let in. It names the two ends and gives no reason. A peer from
    /// before it reads it as a frame it does not know and ends the attempt.
    Refused {
        version: u8,
        host_node: PeerIdentity,
        client_node: PeerIdentity,
        /// The host's key and its signature over the refusal ([`refusal`]), where it holds a
        /// key. A peer from before them reads a signed refusal as a frame it does not know.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    /// A host's answer to a peer it let in that asked for its apps.
    Apps {
        version: u8,
        session: [u8; 32],
        host_instance: HostInstance,
        apps: Vec<HostApp>,
        /// Whether the host has more apps than it sent.
        has_more: bool,
        /// The host's key and its signature, as in [`Self::Accepted`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    /// A host's answer to a peer it let in that asked for a picture of its main display.
    Thumbnail {
        version: u8,
        session: [u8; 32],
        host_instance: HostInstance,
        /// The picture's JPEG bytes, in standard base64.
        jpeg: String,
        /// The host's key and its signature, as in [`Self::Accepted`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    /// A host's answer, in place of an acceptance, to a peer it let in that asked for a
    /// session this host cannot run: a `direct` one it cannot run now, or a `webrtc` one,
    /// which no host runs. It says nothing about access: only a peer that passed the trust
    /// check is ever sent it, and the connection then closes.
    Unavailable {
        version: u8,
        session: [u8; 32],
        /// The host's key and its signature, as in [`Self::Accepted`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
}

#[cfg(feature = "host")]
#[derive(Default)]
pub(crate) struct Admissions {
    tasks: JoinSet<Result<AuthenticatedIntent, Error>>,
    sources: HashMap<Id, IpAddr>,
    /// Connections accepted while their source was being checked, oldest first, which wait
    /// for that check to end. Nothing is read from one or written to it before it is judged,
    /// and they are closed with these admissions.
    held: VecDeque<Held>,
}

/// A connection the host accepted and has not judged yet, with the time it has from its
/// accept: holding it gives it no more.
#[cfg(feature = "host")]
struct Held {
    stream: TcpStream,
    peer: IpAddr,
    deadline: Instant,
}

#[cfg(feature = "host")]
impl Admissions {
    /// Starts a check of a connection from `peer`, unless every check is taken or one of
    /// `peer` runs: whoever calls it, those bounds hold.
    fn spawn(
        &mut self,
        peer: IpAddr,
        authentication: impl std::future::Future<Output = Result<AuthenticatedIntent, Error>>
            + Send
            + 'static,
    ) {
        if self.tasks.len() >= CAPACITY || self.sources.values().any(|ip| *ip == peer) {
            return;
        }
        let task = self.tasks.spawn(authentication);
        self.sources.insert(task.id(), peer);
    }

    fn is_checking(&self, peer: IpAddr) -> bool {
        self.sources.values().any(|ip| *ip == peer)
    }

    /// The next request of a peer this host let in over Tailscale. `identity` is what the
    /// host signs its answers with, as it holds it now: a check takes it as it starts.
    pub(crate) async fn next(
        &mut self,
        socket: &crate::listeners::Listeners,
        authority: &Authority,
        instance: &HostInstance,
        identity: Option<&Signer>,
    ) -> Result<AuthenticatedIntent, Error> {
        let check = Check {
            authority,
            instance,
            identity,
        };
        loop {
            self.start_held(&check);
            let held_until = self.held.iter().map(|held| held.deadline).min();
            tokio::select! {
                biased;
                result = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => {
                    match result {
                        Some(Ok((id, result))) => {
                            self.sources.remove(&id);
                            if let Ok(intent) = result {
                                self.start_held(&check);
                                return Ok(intent);
                            }
                        }
                        Some(Err(error)) => { self.sources.remove(&error.id()); }
                        None => {}
                    }
                }
                // A held connection whose time is up is closed as the loop goes round, whatever
                // else happens meanwhile.
                _ = sleep_until(held_until.unwrap_or_else(Instant::now)), if held_until.is_some() => {}
                // While every check is taken a connection waits in the listener's queue, and is
                // not closed unanswered. One from a source that is being checked is held
                // (`take`).
                accepted = socket.accept(), if self.tasks.len() < CAPACITY => {
                    let (stream, peer) = accepted.map_err(|_| Error::Io)?;
                    self.take(stream, peer.ip(), Instant::now() + DEADLINE, &check);
                }
            }
        }
    }

    /// What the host does with a connection it accepted from `peer`, which has until
    /// `deadline` to be judged.
    fn take(&mut self, stream: TcpStream, peer: IpAddr, deadline: Instant, check: &Check<'_>) {
        // No device of the tailnet comes from outside its ranges, so none is asked about.
        if crate::PublicAddress::from_ip(peer).is_err() {
            return;
        }
        let is_waiting = self.tasks.len() >= CAPACITY
            || self.is_checking(peer)
            || self.held.iter().any(|held| held.peer == peer);
        if !is_waiting {
            self.spawn(peer, check.of(stream, deadline));
            return;
        }
        let held_from_peer = self.held.iter().filter(|held| held.peer == peer).count();
        if self.held.len() < HELD && held_from_peer < HELD_PER_SOURCE {
            let held = Held {
                stream,
                peer,
                deadline,
            };
            self.held.push_back(held);
        }
    }

    /// Closes the held connections whose time is up and starts the checks of the others
    /// that may start now: the oldest of each source that is not being checked, while there
    /// is room.
    fn start_held(&mut self, check: &Check<'_>) {
        let now = Instant::now();
        self.held.retain(|held| held.deadline > now);
        while self.tasks.len() < CAPACITY {
            let next = self
                .held
                .iter()
                .position(|held| !self.is_checking(held.peer));
            let Some(held) = next.and_then(|index| self.held.remove(index)) else {
                return;
            };
            self.spawn(held.peer, check.of(held.stream, held.deadline));
        }
    }
}

/// What a check of a connection is made with: the host's Tailscale, the instance it answers
/// with and what it signs its answers with, as it holds them when the check starts.
#[cfg(feature = "host")]
struct Check<'a> {
    authority: &'a Authority,
    instance: &'a HostInstance,
    identity: Option<&'a Signer>,
}

#[cfg(feature = "host")]
impl Check<'_> {
    /// The check of `stream`, which ends by `deadline`.
    fn of(
        &self,
        stream: TcpStream,
        deadline: Instant,
    ) -> impl Future<Output = Result<AuthenticatedIntent, Error>> + Send + 'static {
        let authority = self.authority.clone();
        let instance = self.instance.clone();
        let identity = self.identity.cloned();
        async move {
            let checked = authenticate(stream, &authority, instance, identity, deadline);
            timeout_at(deadline, checked)
                .await
                .map_err(|_| Error::HandshakeTimeout)?
        }
    }
}

#[cfg(feature = "host")]
async fn authenticate(
    stream: TcpStream,
    authority: &Authority,
    instance: HostInstance,
    identity: Option<Signer>,
    deadline: Instant,
) -> Result<AuthenticatedIntent, Error> {
    stream.set_nodelay(true).map_err(|_| Error::Io)?;
    dial::enable_keepalive(&stream);
    let verdict = AuthorizedConnection::tailscale(stream, authority, deadline, Role::Host).await?;
    note(&verdict);
    answer(verdict, instance, identity, deadline).await
}

/// What a host does with a connection once it is judged. A peer that was let in is greeted
/// and only then asked what it wants. One that was refused is told so and closed without
/// anything of it being read. The verdict is settled before this, so nothing a request names,
/// its transport and features included, can change who is let in.
#[cfg(feature = "host")]
async fn answer(
    verdict: Verdict,
    instance: HostInstance,
    identity: Option<Signer>,
    deadline: Instant,
) -> Result<AuthenticatedIntent, Error> {
    match verdict {
        Verdict::Admitted(stream) => {
            authenticate_verified_as(stream, instance, identity, deadline).await
        }
        Verdict::Refused(refused) => Err(refuse(refused, identity.as_ref(), deadline).await),
    }
}

/// Keeps the host's list of refused devices in step with a verdict: a device that is refused
/// is listed, and one that is let in is no longer. The verdict comes before the device says
/// what it wants, so one that only asks for the host's status is listed too. The host's own
/// computer is refused without being listed (`RefusedConnection::listed`).
#[cfg(feature = "host")]
fn note(verdict: &Verdict) {
    match verdict {
        Verdict::Admitted(stream) => {
            if let Some(peer) = &stream.identity().tailscale {
                access::note_admitted(&peer.node);
            }
        }
        Verdict::Refused(refused) => {
            if let Some((peer, refusal)) = refused.listed() {
                access::note_refused(peer, refusal);
            }
        }
    }
}

/// Tells a device that passed every identity check that this host does not let it in, in
/// place of the hello, and closes the connection. The host's own computer is told so with
/// the same frame, which then names one node at both ends. A peer that fails an identity
/// check never comes here: it is told nothing, as before. The frame is signed with `signer`
/// where the host holds it, so that a viewer that pinned this host's key believes it. Gives
/// back what admission answers its caller with, which is the same whether or not the frame
/// arrived.
#[cfg(feature = "host")]
async fn refuse(
    mut refused: RefusedConnection,
    signer: Option<&Signer>,
    deadline: Instant,
) -> Error {
    let identity = refused.identity().clone();
    let viewer_address = refused.peer_addr().ok().map(|address| address.ip());
    let signed = refusal_signature(signer, &identity, viewer_address);
    let (host_key, host_key_signature) = encoded(signed);
    let frame = AdmissionMessage::Refused {
        version: VERSION,
        host_node: identity.local_node,
        client_node: identity.remote_node,
        host_key,
        host_key_signature,
    };
    let stream = refused.stream();
    let told = async {
        write_packet(&mut *stream, &frame).await?;
        stream.shutdown().await.map_err(|_| Error::Io)
    };
    let _ = timeout_at(deadline, told).await;
    Error::NotPermitted
}

/// The host's key and its signature by `signer` over its refusal of the device at
/// `viewer_address`. None where the host holds no key, or either end is no Tailscale node.
#[cfg(feature = "host")]
fn refusal_signature(
    signer: Option<&Signer>,
    identity: &ConnectionIdentity,
    viewer_address: Option<IpAddr>,
) -> Option<(HostKey, [u8; 64])> {
    #[cfg(feature = "experimental-lan")]
    {
        let signer = signer?;
        let host_node = identity.local_node.node().ok()?;
        let viewer_node = identity.remote_node.node().ok()?;
        let signed = refusal(host_node, viewer_node, viewer_address?);
        Some((*signer.public_key(), signer.sign(&signed)?))
    }
    #[cfg(not(feature = "experimental-lan"))]
    {
        let _ = (signer, identity, viewer_address);
        None
    }
}

/// What a refusal is signed as: an acceptance of no session, no hosting instance and no nonce,
/// between the two nodes and to the viewer's address. No answer to a request is that, as a
/// viewer checks an answer over the session of a hello, which is never all zero, and a nonce
/// of its own, never all zero either; nor is a refusal any such answer. The refusal comes
/// before the viewer has said anything, so nothing of the viewer's makes it fresh: only the
/// host that holds the key can make it, and only the device at that address is sent it.
#[cfg(feature = "experimental-lan")]
fn refusal<'a>(host_node: &'a str, viewer_node: &'a str, viewer_address: IpAddr) -> Acceptance<'a> {
    Acceptance {
        session: &[0; 32],
        host_instance: "",
        host_node,
        viewer_node,
        viewer_nonce: &[0; 32],
        viewer_address,
    }
}

/// [`authenticate_verified_as`] for a host that signs nothing, as over LAN, where TLS proved
/// its key.
#[cfg(all(feature = "host", any(test, feature = "experimental-lan")))]
pub(crate) async fn authenticate_verified(
    stream: AuthorizedConnection,
    instance: HostInstance,
    deadline: Instant,
) -> Result<AuthenticatedIntent, Error> {
    authenticate_verified_as(stream, instance, None, deadline).await
}

/// Greets a peer this host let in and reads what it asks. Over Tailscale the answer is signed
/// with `signer`, where the request names a nonce.
#[cfg(feature = "host")]
pub(crate) async fn authenticate_verified_as(
    mut stream: AuthorizedConnection,
    instance: HostInstance,
    signer: Option<Signer>,
    deadline: Instant,
) -> Result<AuthenticatedIntent, Error> {
    let guard = stream.guard();
    guard
        .run(deadline, async move {
            stream.check()?;
            let identity = stream.identity().clone();
            let mut session = [0; 32];
            getrandom::getrandom(&mut session).map_err(|_| Error::Io)?;
            write_packet(
                &mut stream,
                &AdmissionMessage::Hello {
                    version: VERSION,
                    session,
                    host_node: identity.local_node.clone(),
                    host_instance: instance.clone(),
                    client_node: identity.remote_node.clone(),
                },
            )
            .await?;
            let frame = read_frame(&mut stream, MAX_PACKET).await?;
            let (operation, asked, viewer_nonce, maintenance) =
                match asked_of(&frame, stream.is_maintenance_only())? {
                    Asked::Maintenance(maintenance::Request::Maintenance {
                        version: _,
                        session: received,
                        host_node,
                        host_instance,
                        ask,
                        viewer_nonce,
                    }) if received == session
                        && host_node == identity.local_node
                        && host_instance == instance =>
                    {
                        (Operation::Status, None, viewer_nonce, Some(ask))
                    }
                    Asked::Admission(AdmissionMessage::Request {
                        version: VERSION,
                        session: received,
                        operation,
                        host_node,
                        host_instance,
                        transport,
                        features,
                        viewer_nonce,
                    }) if received == session
                        && host_node == identity.local_node
                        && host_instance == instance =>
                    {
                        let asked = desktop_request(operation, transport, features)?;
                        (operation, asked, viewer_nonce, None)
                    }
                    _ => return Err(Error::InvalidProtocol),
                };
            // A nonce asks for the host's signature over its answer, which only an answer
            // over Tailscale carries: over LAN the TLS connection proved the host's key.
            let is_tailscale = matches!(stream.admission_protocol(), AdmissionProtocol::Tailscale);
            if viewer_nonce.is_some() && !is_tailscale {
                return Err(Error::InvalidProtocol);
            }
            // A host that can sign answers over Tailscale only what it can sign for: every
            // viewer of this protocol names a nonce there. The frozen maintenance frame comes
            // without one from a viewer that holds no key for this host, as it reaches hosts
            // of every build, and is answered unsigned.
            #[cfg(feature = "experimental-lan")]
            if is_tailscale && viewer_nonce.is_none() && maintenance.is_none() {
                return Err(Error::InvalidProtocol);
            }
            let request = PendingRequest {
                #[cfg(feature = "experimental-lan")]
                _expiry: stream.expire_at(deadline),
                stream,
                session,
                operation,
                asked,
                viewer_nonce,
                maintenance,
                instance,
                deadline,
                identity: signer,
            };
            Ok(match operation {
                Operation::Status => AuthenticatedIntent::Status(request),
                Operation::Desktop => AuthenticatedIntent::Desktop(request),
                Operation::Apps | Operation::Thumbnail => AuthenticatedIntent::Status(request),
            })
        })
        .await
}

/// What a peer that was let in asked, in the one frame after the host's hello.
#[cfg(feature = "host")]
enum Asked {
    Admission(AdmissionMessage),
    Maintenance(maintenance::Request),
}

/// What `frame` asks. A maintenance request is read whatever protocol the peer has, and a
/// connection made for maintenance alone (the LAN maintenance ALPN) carries nothing else.
#[cfg(feature = "host")]
fn asked_of(frame: &[u8], is_maintenance_only: bool) -> Result<Asked, Error> {
    if let Ok(request) = serde_json::from_slice(frame) {
        return Ok(Asked::Maintenance(request));
    }
    if is_maintenance_only {
        return Err(Error::InvalidProtocol);
    }
    serde_json::from_slice(frame)
        .map(Asked::Admission)
        .map_err(|_| Error::InvalidProtocol)
}

/// What a request asks of a desktop session. A desktop request names its transport and its
/// features, and a status, apps or thumbnail request names neither. Anything else is no
/// request of this protocol, and it is refused whole and never read as a smaller one.
#[cfg(feature = "host")]
fn desktop_request(
    operation: Operation,
    transport: Option<Transport>,
    features: Option<Features>,
) -> Result<Option<DesktopRequest>, Error> {
    match (operation, transport, features) {
        (Operation::Desktop, Some(transport), Some(features)) => Ok(Some(DesktopRequest {
            transport,
            features,
        })),
        (Operation::Status | Operation::Apps | Operation::Thumbnail, None, None) => Ok(None),
        _ => Err(Error::InvalidProtocol),
    }
}

#[cfg(feature = "host")]
impl PendingRequest {
    /// The verified identity of the peer that made this request (proven by Tailscale identity and
    /// grant, or by LAN mTLS and pairing receipt, before this request was constructed).
    pub fn peer_identity(&self) -> &PeerIdentity {
        &self.stream.identity().remote_node
    }

    /// Answers a status request with `snapshot`. An apps request comes to a host as a status
    /// request does, and a host that answers it this way says it lists no apps. So does a
    /// thumbnail request, and a host that answers it this way says it sends no picture.
    ///
    /// A maintenance request comes to a host as a status request does too, and a host that
    /// answers it this way says it does not answer maintenance.
    pub async fn status(mut self, snapshot: HostStatus) -> Result<(), Error> {
        if self.maintenance.is_some() {
            return self.answer_maintenance(UpdateAnswer::Unsupported).await;
        }
        match self.operation {
            Operation::Status => {}
            Operation::Apps | Operation::Thumbnail => {
                let (host_key, host_key_signature) =
                    encoded(self.signature(self.identity.as_ref()));
                return self
                    .respond(AdmissionMessage::Unavailable {
                        version: VERSION,
                        session: self.session,
                        host_key,
                        host_key_signature,
                    })
                    .await;
            }
            Operation::Desktop => return Err(Error::InvalidProtocol),
        }
        let (host_key, host_key_signature) = encoded(self.signature(self.identity.as_ref()));
        self.respond(AdmissionMessage::Status {
            version: VERSION,
            session: self.session,
            host_instance: self.instance.clone(),
            snapshot,
            host_key,
            host_key_signature,
        })
        .await?;
        Ok(())
    }

    /// Accepts the desktop session the peer asked for, as `service` says this host runs it:
    /// the transport is the peer's, and the features are those of its request that the host
    /// honours. A host that cannot run the session (every `webrtc` one, and a `direct` one
    /// where `service` serves none) says so in place of accepting, and this ends with
    /// [`Error::DirectUnavailable`].
    ///
    /// The peer was let in before it was asked anything, and `service` is read only here, so
    /// neither the request nor these facts decide who is let in.
    pub async fn desktop(mut self, service: &DesktopService) -> Result<Session, Error> {
        if self.operation != Operation::Desktop {
            return Err(Error::InvalidProtocol);
        }
        let Some(asked) = self.asked.take() else {
            return Err(Error::InvalidProtocol);
        };
        if Instant::now() >= self.deadline {
            return Err(Error::HandshakeTimeout);
        }
        let Some(features) = service.honoured(&asked) else {
            let signed = encoded(self.signature(service.identity().or(self.identity.as_ref())));
            return Err(self.unavailable(signed).await);
        };
        let mut negotiated = Negotiated {
            transport: asked.transport,
            features,
            host_key: None,
            end: Role::Host,
            instance: self.instance.clone(),
        };
        match self.stream.admission_protocol() {
            AdmissionProtocol::Tailscale => {
                let signed = self.signature(service.identity().or(self.identity.as_ref()));
                // Only a `direct` session holds the key: its binding reads it.
                if negotiated.transport == Transport::Direct {
                    negotiated.host_key = signed.map(|(key, _)| key);
                }
                let (host_key, host_key_signature) = encoded(signed);
                self.respond(AdmissionMessage::Accepted {
                    version: VERSION,
                    session: self.session,
                    transport: negotiated.transport,
                    features: negotiated.features.clone(),
                    host_key,
                    host_key_signature,
                })
                .await?;
            }
            #[cfg(feature = "experimental-lan")]
            AdmissionProtocol::Lan => {
                let report = self.accept_lan(&negotiated).await?;
                self.stream.report_viewer_name(report);
            }
        }
        if Instant::now() >= self.deadline {
            return Err(Error::HandshakeTimeout);
        }
        self.stream.check()?;
        Ok(Session::admitted(self.stream, self.session, negotiated))
    }

    /// Tells the peer, in place of an acceptance, that this host cannot run the session it
    /// asked for, and gives what admission then ends with. The connection closes
    /// when this request is dropped. Only a peer that was let in has a request to be told so.
    /// `signed` is the host's key and its signature over the answer, where it signs.
    async fn unavailable(&mut self, signed: (Option<String>, Option<String>)) -> Error {
        let (host_key, host_key_signature) = signed;
        let told = self.respond(AdmissionMessage::Unavailable {
            version: VERSION,
            session: self.session,
            host_key,
            host_key_signature,
        });
        told.await.err().unwrap_or(Error::DirectUnavailable)
    }

    /// The host's key and its signature by `identity` over this answer and the viewer's
    /// nonce, for an answer over Tailscale from a host that holds its identity, asked for with
    /// a nonce. None otherwise, and the answer then carries neither: over LAN the TLS
    /// connection already proved the key, and a request without a nonce is not signed for.
    ///
    /// Every answer that says what the host is or does is signed the same way, over the
    /// session, hosting instance, both nodes, the nonce and the viewer's address: none of
    /// them is the answer to another request, so one signature cannot stand for another's.
    fn signature(&self, identity: Option<&Signer>) -> Option<(HostKey, [u8; 64])> {
        if !matches!(
            self.stream.admission_protocol(),
            AdmissionProtocol::Tailscale
        ) {
            return None;
        }
        #[cfg(feature = "experimental-lan")]
        {
            let identity = identity?;
            let nodes = self.stream.identity();
            let acceptance = Acceptance {
                session: &self.session,
                host_instance: self.instance.as_str(),
                host_node: nodes.local_node.node().ok()?,
                viewer_node: nodes.remote_node.node().ok()?,
                viewer_nonce: self.viewer_nonce.as_ref()?,
                viewer_address: self.stream.peer_addr().ok()?.ip(),
            };
            Some((*identity.public_key(), identity.sign(&acceptance)?))
        }
        #[cfg(not(feature = "experimental-lan"))]
        {
            let _ = (identity, self.viewer_nonce);
            None
        }
    }

    /// Accepts over LAN with a fresh challenge, which the helper must echo on this connection.
    /// Returns what the helper's acknowledgement said of its own name.
    #[cfg(feature = "experimental-lan")]
    async fn accept_lan(&mut self, negotiated: &Negotiated) -> Result<Report, Error> {
        let mut challenge = [0; 32];
        getrandom::getrandom(&mut challenge).map_err(|_| Error::Io)?;
        if challenge == [0; 32] {
            return Err(Error::Io);
        }
        let accepted = AdmissionMessage::LanAccepted {
            version: VERSION,
            session: self.session,
            challenge,
            transport: negotiated.transport,
            features: negotiated.features.clone(),
            host_platform: crate::PeerPlatform::BUILD.filter(|_| self.stream.exchanges_platform()),
        };
        let has_name = self.stream.exchanges_viewer_name();
        let (guard, expected) = (self.stream.guard(), self.session);
        let stream = &mut self.stream;
        let exchange = async {
            write_packet(stream, &accepted).await?;
            match read_packet(stream).await? {
                // A name on a connection that did not negotiate one is a frame an honest
                // helper never sends.
                AdmissionMessage::LanAcknowledged {
                    version: VERSION,
                    session,
                    challenge: received,
                    viewer_name,
                } if session == expected
                    && received == challenge
                    && (viewer_name.is_none() || has_name) =>
                {
                    Ok(viewer_name)
                }
                _ => Err(Error::InvalidProtocol),
            }
        };
        let viewer_name = guard.run(self.deadline, exchange).await?;
        Ok(viewer_name_report(has_name, viewer_name))
    }

    /// Whether the peer asked for the apps this host can open, which [`Self::apps`] answers.
    pub fn is_apps(&self) -> bool {
        self.operation == Operation::Apps
    }

    /// Answers an apps request with `apps`, in their order: an entry that breaks the list's
    /// rules is left out, and no more are sent than [`MAX_APPS`] or than fit one frame, the
    /// answer then saying the host has more. `has_more` says the host knows of more than
    /// `apps`. The peer was let in before it asked, so the list is never shown to one that
    /// was not.
    pub async fn apps(mut self, apps: Vec<HostApp>, has_more: bool) -> Result<(), Error> {
        if self.operation != Operation::Apps {
            return Err(Error::InvalidProtocol);
        }
        let (apps, is_cut) = fitting(apps);
        let has_more = has_more || is_cut;
        let (host_key, host_key_signature) = encoded(self.signature(self.identity.as_ref()));
        let message = AdmissionMessage::Apps {
            version: VERSION,
            session: self.session,
            host_instance: self.instance.clone(),
            apps,
            has_more,
            host_key,
            host_key_signature,
        };
        self.respond_within(&message, MAX_APPS_PACKET).await
    }

    /// Whether the peer asked for a picture of this host's main display, which
    /// [`Self::thumbnail`] answers.
    pub fn is_thumbnail(&self) -> bool {
        self.operation == Operation::Thumbnail
    }

    /// Answers a thumbnail request with `jpeg`, the JPEG bytes of a small picture of this
    /// host's main display. A picture that breaks the picture's rules (none, more than
    /// [`crate::MAX_THUMBNAIL_BYTES`], or no JPEG) is not sent, and the connection
    /// closes. The peer was let in before it asked, so the picture is never shown to one that
    /// was not, and answering takes no session.
    pub async fn thumbnail(mut self, jpeg: Vec<u8>) -> Result<(), Error> {
        if self.operation != Operation::Thumbnail || !crate::thumbnail::is_carried(&jpeg) {
            return Err(Error::InvalidProtocol);
        }
        let (host_key, host_key_signature) = encoded(self.signature(self.identity.as_ref()));
        let message = AdmissionMessage::Thumbnail {
            version: VERSION,
            session: self.session,
            host_instance: self.instance.clone(),
            jpeg: STANDARD.encode(jpeg),
            host_key,
            host_key_signature,
        };
        self.respond_within(&message, MAX_THUMBNAIL_PACKET).await
    }

    /// What a maintenance request asks, which [`Self::build`] or [`Self::update`] answers.
    /// None for every other request.
    pub fn maintenance(&self) -> Option<Ask> {
        self.maintenance
    }

    /// How long is left to answer this request: an answer after that is not sent.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Answers a build request with `report`, this host's own report of itself. A report
    /// that breaks the report's rules is not sent, and the connection closes.
    pub async fn build(mut self, report: maintenance::BuildReport) -> Result<(), Error> {
        if self.maintenance != Some(Ask::Build) || !report.is_carried() {
            return Err(Error::InvalidProtocol);
        }
        let message = maintenance::Answer::Build {
            version: u32::from(VERSION),
            session: self.session,
            host_instance: self.instance.clone(),
            build: report,
            host_key: None,
            host_key_signature: None,
        }
        .signed(encoded(self.signature(self.identity.as_ref())));
        self.respond_within(&message, MAX_PACKET).await
    }

    /// Answers an update request with `answer`. [`UpdateAnswer::Unsupported`] says this host
    /// does not answer maintenance.
    pub async fn update(mut self, answer: UpdateAnswer) -> Result<(), Error> {
        if self.maintenance != Some(Ask::Update) {
            return Err(Error::InvalidProtocol);
        }
        self.answer_maintenance(answer).await
    }

    async fn answer_maintenance(&mut self, answer: UpdateAnswer) -> Result<(), Error> {
        let message = maintenance::update_frame(self.session, self.instance.clone(), answer)
            .signed(encoded(self.signature(self.identity.as_ref())));
        self.respond_within(&message, MAX_PACKET).await
    }

    pub async fn busy(mut self) -> Result<(), Error> {
        if self.operation != Operation::Desktop {
            return Err(Error::InvalidProtocol);
        }
        let (host_key, host_key_signature) = encoded(self.signature(self.identity.as_ref()));
        self.respond(AdmissionMessage::Busy {
            version: VERSION,
            session: self.session,
            host_key,
            host_key_signature,
        })
        .await?;
        Ok(())
    }

    async fn respond(&mut self, message: AdmissionMessage) -> Result<(), Error> {
        self.respond_within(&message, MAX_PACKET).await
    }

    async fn respond_within(
        &mut self,
        message: &impl Serialize,
        limit: usize,
    ) -> Result<(), Error> {
        if Instant::now() >= self.deadline {
            return Err(Error::HandshakeTimeout);
        }
        let guard = self.stream.guard();
        let written = write_packet_within(&mut self.stream, message, limit);
        guard.run(self.deadline, written).await
    }
}

/// The room an apps frame keeps for everything but its entries.
#[cfg(feature = "host")]
const APPS_FRAME_ROOM: usize = 1024;

/// The entries of `apps` that keep the list's rules, as many as one apps frame carries, and
/// whether any was left out: an application whose entry breaks a rule may still be opened by
/// its bundle identifier.
#[cfg(feature = "host")]
fn fitting(apps: Vec<HostApp>) -> (Vec<HostApp>, bool) {
    let mut room = MAX_APPS_PACKET - APPS_FRAME_ROOM;
    let mut kept = Vec::new();
    let offered = apps.len();
    for app in apps.into_iter().filter(HostApp::is_carried) {
        // An entry and the comma before it.
        let size = serde_json::to_vec(&app).map_or(usize::MAX, |bytes| bytes.len() + 1);
        if kept.len() == MAX_APPS || size > room {
            return (kept, true);
        }
        room -= size;
        kept.push(app);
    }
    let is_cut = kept.len() < offered;
    (kept, is_cut)
}

/// What a host keeps of the name in a helper's acknowledgement. A name that fails the shared
/// rule counts as none: it is never repaired, and it is never a reason to refuse a computer
/// that proved its pairing.
#[cfg(all(feature = "host", feature = "experimental-lan"))]
fn viewer_name_report(is_negotiated: bool, name: Option<String>) -> Report {
    if !is_negotiated {
        return Report::NotNegotiated;
    }
    match name {
        Some(name) if peer_name::accept(&name).is_some() => Report::Named(name),
        _ => Report::Withheld,
    }
}

/// Echoes the host's challenge, which completes LAN admission, and reports this computer's
/// own name with it where the connection negotiated that.
#[cfg(feature = "experimental-lan")]
async fn acknowledge_lan(
    stream: &mut AuthorizedConnection,
    deadline: Instant,
    (session, challenge): ([u8; 32], [u8; 32]),
    viewer_name: Option<String>,
) -> Result<(), Error> {
    let acknowledged = AdmissionMessage::LanAcknowledged {
        version: VERSION,
        session,
        challenge,
        // An older host's strict frames reject the field, so it goes only where negotiated.
        viewer_name: viewer_name.filter(|_| stream.exchanges_viewer_name()),
    };
    let guard = stream.guard();
    guard
        .run(deadline, write_packet(stream, &acknowledged))
        .await
}

async fn write_packet(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    packet: &impl Serialize,
) -> Result<(), Error> {
    write_packet_within(stream, packet, MAX_PACKET).await
}

async fn write_packet_within(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    packet: &impl Serialize,
    limit: usize,
) -> Result<(), Error> {
    if serde_json::to_vec(packet)
        .map_err(|_| Error::InvalidProtocol)?
        .len()
        > limit
    {
        return Err(Error::LimitExceeded);
    }
    crate::transport::write_packet(stream, packet).await
}

/// Only the LAN admission reads a whole frame of this protocol in one step now.
#[cfg(any(test, feature = "experimental-lan"))]
async fn read_packet<T: DeserializeOwned>(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<T, Error> {
    read_packet_within(stream, MAX_PACKET).await
}

async fn read_packet_within<T: DeserializeOwned>(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
) -> Result<T, Error> {
    let bytes = read_frame(stream, limit).await?;
    serde_json::from_slice(&bytes).map_err(|_| Error::InvalidProtocol)
}

/// The bytes of one frame of at most `limit` bytes, unread.
async fn read_frame(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let size = stream.read_u32().await.map_err(|_| Error::Io)? as usize;
    read_body(stream, size, limit).await
}

async fn read_body(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    size: usize,
    limit: usize,
) -> Result<Vec<u8>, Error> {
    if size == 0 || size > limit {
        return Err(Error::LimitExceeded);
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await.map_err(|_| Error::Io)?;
    Ok(bytes)
}

/// The answer to a maintenance request, or [`Heard::Closed`] where the host ended the
/// connection cleanly before its first byte, as a host from before the exchange does. A
/// connection that fails in any other way, or ends inside the answer, is [`Error::Io`].
async fn read_maintenance_answer(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<Heard, Error> {
    let mut size = [0; 4];
    match stream.read(&mut size[..1]).await {
        Ok(1) => {}
        Ok(_) => return Ok(Heard::Closed),
        Err(_) => return Err(Error::Io),
    }
    let rest = stream.read_exact(&mut size[1..]).await;
    rest.map_err(|_| Error::Io)?;
    let bytes = read_body(stream, u32::from_be_bytes(size) as usize, MAX_PACKET).await?;
    let answer = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidProtocol)?;
    Ok(Heard::Answer(Box::new(answer)))
}

pub(crate) struct PreparedAdmission {
    stream: AuthorizedConnection,
    instance: HostInstance,
    session: [u8; 32],
    /// What a desktop request will ask of the session.
    asked: DesktopRequest,
    /// What this side knows the host by besides its own check.
    known: Known,
}

pub(crate) struct AdmissionResponse {
    stream: AuthorizedConnection,
    #[cfg(test)]
    identity: ConnectionIdentity,
    instance: HostInstance,
    session: [u8; 32],
    message: AdmissionMessage,
    operation: Operation,
    /// What a desktop request asked of the session, which the acceptance must answer.
    asked: DesktopRequest,
    /// The nonce the request named, which a key in the acceptance must be signed over.
    viewer_nonce: Option<[u8; 32]>,
    deadline: Instant,
    /// This computer's own name, for a LAN host that negotiated it.
    #[cfg(feature = "experimental-lan")]
    viewer_name: Option<String>,
    /// What this side knows the host by besides its own check, the key pinned for it included.
    known: Known,
}

impl PreparedAdmission {
    /// What a desktop request asks of the session, in place of a `webrtc` session with no
    /// features. A status request asks for neither.
    pub(crate) fn asking(mut self, asked: DesktopRequest) -> Self {
        self.asked = asked;
        self
    }

    /// Whether this computer pinned a key for the host this connection reached.
    fn is_pinned(&self) -> bool {
        self.known.pinned().is_some() || self.stream.pinned_key().is_some()
    }

    /// Whether a request of this connection asks the host to sign its answer: every request
    /// over Tailscale from a build that can check a signature.
    fn asks_for_signature(&self) -> bool {
        cfg!(feature = "experimental-lan")
            && matches!(
                self.stream.admission_protocol(),
                AdmissionProtocol::Tailscale
            )
    }

    pub(crate) async fn request(
        mut self,
        operation: Operation,
        deadline: Instant,
    ) -> Result<AdmissionResponse, Error> {
        let host_node = self.stream.identity().remote_node.clone();
        let is_desktop = operation == Operation::Desktop;
        // Over Tailscale only a signature proves the host's key, and it is made fresh for
        // this viewer by a nonce of its own.
        let viewer_nonce = self.asks_for_signature().then(fresh_nonce).transpose()?;
        let is_pinned = self.is_pinned();
        self.stream
            .guard()
            .run(deadline, async {
                write_packet(
                    &mut self.stream,
                    &AdmissionMessage::Request {
                        version: VERSION,
                        session: self.session,
                        operation,
                        host_node,
                        host_instance: self.instance.clone(),
                        transport: is_desktop.then_some(self.asked.transport),
                        features: is_desktop.then(|| self.asked.features.clone()),
                        viewer_nonce,
                    },
                )
                .await?;
                // Only an apps or a thumbnail answer may be longer than any other admission
                // frame.
                let limit = match operation {
                    Operation::Apps => MAX_APPS_PACKET,
                    Operation::Thumbnail => MAX_THUMBNAIL_PACKET,
                    Operation::Status | Operation::Desktop => MAX_PACKET,
                };
                let response: AdmissionMessage =
                    match read_packet_within(&mut self.stream, limit).await {
                        // Only the pinned key's signature stands for a host this computer
                        // pinned, so a frame that cannot be read is not that host's either.
                        Err(Error::InvalidProtocol | Error::LimitExceeded) if is_pinned => {
                            return Err(Error::TargetMismatch)
                        }
                        response => response?,
                    };
                // Whatever such a host answers, a "no" included, is believed by that key alone:
                // another program holding the host's port on that computer could say it too.
                if is_pinned {
                    let (key, signature) = response.key();
                    match self
                        .claim(viewer_nonce.as_ref(), deadline)
                        .verified(key, signature)
                    {
                        Ok(_) => {}
                        // For a scanned-pin mobile viewer, an unsigned or malformed "no" answer
                        // (`Busy` / `Unavailable`) is not from the pinned host (`TargetMismatch`),
                        // matching unsigned `Refused` and unreadable frames; an unsigned
                        // `Accepted` or `Thumbnail` stays `InvalidProtocol`.
                        Err(Error::InvalidProtocol)
                            if self.stream.pinned_key().is_some()
                                && matches!(
                                    response,
                                    AdmissionMessage::Busy { .. }
                                        | AdmissionMessage::Unavailable { .. }
                                ) =>
                        {
                            return Err(Error::TargetMismatch);
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(AdmissionResponse {
                    #[cfg(test)]
                    identity: self.stream.identity().clone(),
                    stream: self.stream,
                    instance: self.instance,
                    session: self.session,
                    message: response,
                    operation,
                    asked: self.asked,
                    viewer_nonce,
                    deadline,
                    #[cfg(feature = "experimental-lan")]
                    viewer_name: None,
                    known: self.known,
                })
            })
            .await
    }
}

impl PreparedAdmission {
    /// Asks the host that greeted this side `ask`, in the frozen maintenance frame, and
    /// reads its answer whatever protocol it has. Gives the instance and session the answer
    /// must name with what was heard.
    pub(crate) async fn maintenance(
        mut self,
        ask: Ask,
        deadline: Instant,
    ) -> Result<(HostInstance, [u8; 32], Heard), Error> {
        let guard = self.stream.guard();
        // A host from before the nonce reads this frame strictly and closes, so only a host that
        // signed for this computer before is asked to sign.
        let is_signed = self.asks_for_signature() && self.is_pinned();
        let asked = guard
            .run(deadline, async {
                let viewer_nonce = is_signed.then(fresh_nonce).transpose()?;
                let request = maintenance::Request::Maintenance {
                    version: u32::from(VERSION),
                    session: self.session,
                    host_node: self.stream.identity().remote_node.clone(),
                    host_instance: self.instance.clone(),
                    ask,
                    viewer_nonce,
                };
                write_packet(&mut self.stream, &request).await?;
                let heard = read_maintenance_answer(&mut self.stream).await?;
                Ok((viewer_nonce, heard))
            })
            .await;
        let (viewer_nonce, mut heard) = match asked {
            // As for any request: what cannot be read is not the pinned host's.
            Err(Error::InvalidProtocol | Error::LimitExceeded) if is_signed => {
                return Err(Error::TargetMismatch)
            }
            asked => asked?,
        };
        self.stream.check()?;
        // Everything a host whose key this computer pinned answers comes signed by that key,
        // that it has no maintenance included. A connection closed before any answer, as a
        // host from before the exchange closes it, is not that host's answer, and nothing in it
        // says which computer closed it: a host that stops, or a connection that is cut, ends
        // the same way.
        if is_signed {
            let Heard::Answer(answer) = &mut heard else {
                return Err(Error::Closed);
            };
            let (key, signature) = answer.take_key();
            self.claim(viewer_nonce.as_ref(), deadline)
                .believed(key, signature)
                .await?;
        }
        Ok((self.instance, self.session, heard))
    }

    /// What this side checks a key in the host's answer against.
    fn claim<'a>(&'a self, viewer_nonce: Option<&'a [u8; 32]>, deadline: Instant) -> KeyClaim<'a> {
        KeyClaim {
            stream: &self.stream,
            instance: &self.instance,
            session: &self.session,
            viewer_nonce,
            known: &self.known,
            deadline,
        }
    }
}

/// A key and its signature as an answer carries them: base64 of each, or neither.
#[cfg(feature = "host")]
fn encoded(signed: Option<(HostKey, [u8; 64])>) -> (Option<String>, Option<String>) {
    match signed {
        Some((key, signature)) => (Some(STANDARD.encode(key)), Some(STANDARD.encode(signature))),
        None => (None, None),
    }
}

/// 32 random bytes from the system's generator, for one request, and never all zero.
fn fresh_nonce() -> Result<[u8; 32], Error> {
    let mut nonce = [0; 32];
    getrandom::getrandom(&mut nonce).map_err(|_| Error::Io)?;
    if nonce == [0; 32] {
        return Err(Error::Io);
    }
    Ok(nonce)
}

async fn prepare_candidates<F, Fut>(
    addresses: &[SocketAddr],
    deadline: Instant,
    mut prepare: F,
) -> Result<PreparedAdmission, Error>
where
    F: FnMut(SocketAddr, Instant) -> Fut,
    Fut: std::future::Future<Output = Result<PreparedAdmission, Error>>,
{
    let mut last_error = Error::ConnectionTimeout;
    for (index, address) in addresses.iter().enumerate() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let candidate_deadline = now + (deadline - now) / (addresses.len() - index) as u32;
        match prepare(*address, candidate_deadline).await {
            Ok(prepared) => return Ok(prepared),
            // On the Tailscale that was tried, a host's whois said the same of a device at both
            // of its addresses, so the next address is expected to refuse too. It is still
            // asked, because other Tailscale versions were not tried. An address where the host
            // did not prove to be the one this computer pinned may be another program's: the
            // host may still listen at the next.
            Err(
                error @ (Error::NotPermitted
                | Error::TargetMismatch
                | Error::Io
                | Error::ConnectionTimeout
                | Error::HandshakeTimeout),
            ) => _ = kept(&mut last_error, error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error)
}

/// Why an address gave no admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missed {
    /// Nothing listens there: its TCP connect was refused.
    NothingListening,
    Failed(Error),
}

impl From<Error> for Missed {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<Missed> for Error {
    fn from(missed: Missed) -> Self {
        match missed {
            Missed::NothingListening => Error::Io,
            Missed::Failed(error) => error,
        }
    }
}

/// What a status check makes of an address where nothing listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusCheck {
    /// For a list of machines, which shows each machine's answer and joins none at the address
    /// it observed: nothing listening at a machine's IPv4 address ends its check.
    Listing,
    /// Before a join at the address the check observes: every address is waited for, so a host
    /// that serves only at its IPv6 address is found there, and a refusal it sends late is
    /// heard.
    BeforeJoin,
}

/// What is asked of a host, and how its addresses are tried for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// Its status: every address at once, each with the whole deadline.
    Status(StatusCheck),
    /// A desktop session: one address after another, IPv4 first, sharing the deadline, so
    /// that a request is never sent to two addresses at once. It is sent to a second one only
    /// where the first did not prove to be the pinned host ([`past_others`]).
    Desktop,
    /// The apps the host can open: its addresses tried as a status check before a join tries
    /// them.
    Apps,
    /// A maintenance request: its addresses tried as for apps. Only the admission is raced,
    /// so the request itself goes to one address.
    Maintenance(Ask),
}

impl Request {
    /// The operation of an admission request. A maintenance request has none.
    fn operation(self) -> Option<Operation> {
        match self {
            Self::Status(_) => Some(Operation::Status),
            Self::Desktop => Some(Operation::Desktop),
            Self::Apps => Some(Operation::Apps),
            Self::Maintenance(_) => None,
        }
    }

    fn deadline(self) -> Duration {
        match self {
            Self::Status(_) => STATUS_DEADLINE,
            Self::Desktop => DEADLINE,
            Self::Apps => APPS_DEADLINE,
            Self::Maintenance(Ask::Build) => BUILD_DEADLINE,
            Self::Maintenance(Ask::Update) => UPDATE_DEADLINE,
        }
    }

    /// Whether the request goes to one address only once it was sent, whatever the answer
    /// proved: an update starts as the host reads it, and the host that answered may be the
    /// pinned host whose key changed, which a second address would only ask again.
    fn is_sent_once(self) -> bool {
        self == Self::Maintenance(Ask::Update)
    }

    /// How the host's greeting is read: a maintenance request reads that of any protocol.
    fn greeted(self) -> Greeted {
        match self {
            Self::Maintenance(_) => Greeted::ForMaintenance,
            Self::Status(_) | Self::Desktop | Self::Apps => Greeted::Strictly,
        }
    }
}

/// The TCP connect of one address of a request, by `deadline` and within three seconds. Only a
/// list's check sends one SYN and hears a refusal at once; before a join and for a desktop the
/// system's own retransmission is kept, so one lost SYN does not fail the join.
async fn connect_candidate(
    address: SocketAddr,
    deadline: Instant,
    request: Request,
) -> Result<TcpStream, Missed> {
    let syn = match request {
        Request::Status(StatusCheck::Listing) => dial::Syn::Once,
        Request::Status(StatusCheck::BeforeJoin)
        | Request::Desktop
        | Request::Apps
        | Request::Maintenance(_) => dial::Syn::AsTheSystemSends,
    };
    let connected = deadline.min(Instant::now() + Duration::from_secs(3));
    dial::connect(address, connected, syn)
        .await
        .map_err(|unconnected| match unconnected {
            dial::Unconnected::Refused => Missed::NothingListening,
            dial::Unconnected::Silent => Missed::Failed(Error::ConnectionTimeout),
            dial::Unconnected::Failed => Missed::Failed(Error::Io),
        })
}

/// Tries the addresses of a host as `request` tries them.
async fn prepare_for<F, Fut>(
    request: Request,
    addresses: &[SocketAddr],
    deadline: Instant,
    mut prepare: F,
) -> Result<PreparedAdmission, Error>
where
    F: FnMut(SocketAddr, Instant) -> Fut,
    Fut: std::future::Future<Output = Result<PreparedAdmission, Missed>>,
{
    match request {
        Request::Status(check) => race_candidates(addresses, deadline, check, prepare).await,
        Request::Apps | Request::Maintenance(_) => {
            race_candidates(addresses, deadline, StatusCheck::BeforeJoin, prepare).await
        }
        Request::Desktop => {
            prepare_candidates(addresses, deadline, |address, deadline| {
                let prepared = prepare(address, deadline);
                async move { prepared.await.map_err(Error::from) }
            })
            .await
        }
    }
}

/// How long an admission waits for an address before it in the target's order that is still
/// being asked, so that a status check two addresses answer observes the first (IPv4), and a
/// join from it tries that address first.
const EARLIER_ADDRESS_GRACE: Duration = Duration::from_millis(250);

/// A status check asks every address of a device at once, each with the whole deadline, and
/// takes the admission at the first address in the target's order that admits, waiting
/// [`EARLIER_ADDRESS_GRACE`] for an earlier one. For [`StatusCheck::Listing`] nothing listening
/// at an IPv4 address ends the check: a host listens at each of its addresses, and only an
/// IPv6 one can be late to bind (it may still be in duplicate address detection), so a refused
/// IPv6 address waits for the others. [`StatusCheck::BeforeJoin`] waits for every address.
/// The answers otherwise count as [`prepare_candidates`] counts them.
async fn race_candidates<F, Fut>(
    addresses: &[SocketAddr],
    deadline: Instant,
    check: StatusCheck,
    mut prepare: F,
) -> Result<PreparedAdmission, Error>
where
    F: FnMut(SocketAddr, Instant) -> Fut,
    Fut: std::future::Future<Output = Result<PreparedAdmission, Missed>>,
{
    let mut asked: Vec<_> = addresses
        .iter()
        .enumerate()
        .map(|(order, address)| {
            (
                order,
                address.is_ipv4(),
                Box::pin(prepare(*address, deadline)),
            )
        })
        .collect();
    let expired = tokio::time::sleep_until(deadline);
    tokio::pin!(expired);
    let grace = tokio::time::sleep_until(deadline);
    tokio::pin!(grace);
    let mut admitted: Option<(usize, PreparedAdmission)> = None;
    let mut last_error = Error::ConnectionTimeout;
    loop {
        let is_waiting = match &admitted {
            Some((held, _)) => asked.iter().any(|(order, ..)| order < held),
            None => !asked.is_empty(),
        };
        if !is_waiting {
            break;
        }
        // A candidate that ends at the deadline is heard before the deadline itself.
        let Some((index, answer)) = std::future::poll_fn(|context| {
            let answered =
                asked.iter_mut().enumerate().find_map(
                    |(index, (.., prepared))| match Future::poll(prepared.as_mut(), context) {
                        Poll::Ready(answer) => Some((index, answer)),
                        Poll::Pending => None,
                    },
                );
            let is_over = (admitted.is_some() && Future::poll(grace.as_mut(), context).is_ready())
                || Future::poll(expired.as_mut(), context).is_ready();
            match answered {
                Some(answered) => Poll::Ready(Some(answered)),
                None if is_over => Poll::Ready(None),
                None => Poll::Pending,
            }
        })
        .await
        else {
            break;
        };
        let (order, is_ipv4, _) = asked.swap_remove(index);
        match answer {
            Ok(prepared) => {
                let is_earlier = match &admitted {
                    Some((held, _)) => order < *held,
                    None => {
                        grace.as_mut().reset(Instant::now() + EARLIER_ADDRESS_GRACE);
                        true
                    }
                };
                if is_earlier {
                    admitted = Some((order, prepared));
                }
            }
            Err(Missed::NothingListening)
                if is_ipv4 && check == StatusCheck::Listing && admitted.is_none() =>
            {
                return Err(kept(&mut last_error, Error::Io));
            }
            Err(Missed::NothingListening) => _ = kept(&mut last_error, Error::Io),
            Err(Missed::Failed(
                error @ (Error::NotPermitted
                | Error::TargetMismatch
                | Error::Io
                | Error::ConnectionTimeout
                | Error::HandshakeTimeout),
            )) => _ = kept(&mut last_error, error),
            Err(Missed::Failed(error)) => return Err(error),
        }
    }
    admitted.map(|(_, prepared)| prepared).ok_or(last_error)
}

/// Keeps `error` as the one to report and returns what is kept: a refusal is the host's
/// answer, and an address that gave none must not hide it, nor hide that one that answered
/// did not prove to be the pinned host.
fn kept(last_error: &mut Error, error: Error) -> Error {
    if weight(error) >= weight(*last_error) {
        *last_error = error;
    }
    *last_error
}

/// How much an address's failure says of the host, for [`kept`]: the host's refusal most,
/// then a host that did not prove to be the pinned one, then an address that took the
/// connection and did not answer in time, which says more than one that refused it or where
/// nothing answered.
fn weight(error: Error) -> u8 {
    match error {
        Error::NotPermitted => 3,
        Error::TargetMismatch => 2,
        Error::HandshakeTimeout => 1,
        _ => 0,
    }
}

/// Whether an attempt at an address ended with nothing the host answered.
fn is_unanswered(error: Error) -> bool {
    matches!(
        error,
        Error::Io
            | Error::Closed
            | Error::ConnectionTimeout
            | Error::HandshakeTimeout
            | Error::InvalidProtocol
            | Error::LimitExceeded
    )
}

/// One request to a host at `target`, judged with the local Tailscale handed in.
async fn request_asking(
    authority: Authority,
    target: &PublicTarget,
    request: Request,
    expected_instance: Option<&HostInstance>,
    asked: DesktopRequest,
) -> Result<AdmissionResponse, Error> {
    let operation = request.operation().ok_or(Error::InvalidProtocol)?;
    asked_of_each(
        authority,
        target,
        request,
        expected_instance,
        |prepared, deadline| prepared.asking(asked.clone()).request(operation, deadline),
    )
    .await
}

/// `ask` of the host at `target` once it greeted this side, judged with the local Tailscale
/// handed in, by the request's deadline, past every address where the host did not prove to
/// be the one this computer pinned ([`past_others`]).
async fn asked_of_each<T, A, Asked>(
    authority: Authority,
    target: &PublicTarget,
    request: Request,
    expected_instance: Option<&HostInstance>,
    ask: A,
) -> Result<T, Error>
where
    A: FnMut(PreparedAdmission, Instant) -> Asked,
    Asked: Future<Output = Result<T, Error>>,
{
    let deadline = Instant::now() + request.deadline();
    let addresses = target
        .endpoints()
        .iter()
        .map(|address| address.socket_addr())
        .collect();
    let prepare = |addresses, deadline| {
        prepare_asking(
            authority.clone(),
            target,
            addresses,
            request,
            expected_instance,
            deadline,
        )
    };
    past_others(request, addresses, deadline, prepare, ask).await
}

/// `ask` of the host at the address of `addresses` that `prepare` admits at, and, where its
/// answer did not prove to be the host whose key this computer pinned
/// ([`Error::TargetMismatch`]), of the next address it admits at, by the same deadline: another
/// program may hold one of the host's addresses on that computer while the host listens at
/// another. An address that gave no answer after one that was not the host does not hide that.
/// A `request` that is sent once ([`Request::is_sent_once`]) goes to no other address once one
/// was asked.
async fn past_others<T, P, Prepared, A, Asked>(
    request: Request,
    mut addresses: Vec<SocketAddr>,
    deadline: Instant,
    mut prepare: P,
    mut ask: A,
) -> Result<T, Error>
where
    P: FnMut(Vec<SocketAddr>, Instant) -> Prepared,
    Prepared: Future<Output = Result<PreparedAdmission, Error>>,
    A: FnMut(PreparedAdmission, Instant) -> Asked,
    Asked: Future<Output = Result<T, Error>>,
{
    let canonical =
        |address: SocketAddr| SocketAddr::new(address.ip().to_canonical(), address.port());
    let mut is_past_another = false;
    loop {
        let answered = match prepare(addresses.clone(), deadline).await {
            Ok(prepared) => {
                let at = prepared.stream.peer_addr().ok().map(canonical);
                match ask(prepared, deadline).await {
                    Err(Error::TargetMismatch) => {
                        let tried = addresses.len();
                        addresses.retain(|address| Some(canonical(*address)) != at);
                        let is_left = addresses.len() < tried && !addresses.is_empty();
                        if is_left && !request.is_sent_once() && Instant::now() < deadline {
                            is_past_another = true;
                            continue;
                        }
                        Err(Error::TargetMismatch)
                    }
                    answered => answered,
                }
            }
            Err(error) => Err(error),
        };
        return match answered {
            Err(error) if is_past_another && is_unanswered(error) => Err(Error::TargetMismatch),
            answered => answered,
        };
    }
}

/// The admission of one request to a host at `addresses` up to its hello, judged with the local
/// Tailscale handed in, by `deadline`.
async fn prepare_asking(
    authority: Authority,
    target: &PublicTarget,
    addresses: Vec<SocketAddr>,
    request: Request,
    expected_instance: Option<&HostInstance>,
    deadline: Instant,
) -> Result<PreparedAdmission, Error> {
    // A host this computer reaches over Tailscale is believed only by the key pinned for it.
    #[cfg(feature = "experimental-lan")]
    let pins = crate::pins::installed();
    let prepare = |address, deadline: Instant| {
        let authority = authority.clone();
        #[cfg(feature = "experimental-lan")]
        let known = Known::pinning(pins.clone());
        #[cfg(not(feature = "experimental-lan"))]
        let known = Known::default();
        async move {
            let stream = connect_candidate(address, deadline, request).await?;
            stream.set_nodelay(true).map_err(|_| Error::Io)?;
            dial::enable_keepalive(&stream);
            let stream =
                AuthorizedConnection::tailscale(stream, &authority, deadline, Role::Viewer)
                    .await?
                    .admitted()?;
            let prepared = prepare_known(
                stream,
                target
                    .expected_node()
                    .map(|n| crate::NodeId::try_from(n.to_owned()).map(PeerIdentity::Tailscale))
                    .transpose()
                    .map_err(|_| Error::Unauthorized)?
                    .as_ref(),
                expected_instance,
                deadline.min(Instant::now() + Duration::from_secs(3)),
                request.greeted(),
                known,
            )
            .await?;
            Ok::<_, Missed>(prepared)
        }
    };
    prepare_for(request, &addresses, deadline, prepare).await
}

/// How a host's greeting is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Greeted {
    /// As a frame of this session protocol, as every admission request reads it.
    Strictly,
    /// As a greeting of any protocol, which a maintenance request reads ([`Greeting`]).
    ForMaintenance,
}

/// The session and instance in the host's hello. A host that refuses this device says so in
/// place of its hello, which is believed only when it names both ends as this side verified
/// them, and from a host whose key this computer pinned only where that key signed it
/// ([`refusal_believed`]). Only a Tailscale host refuses this way: over LAN a pairing admits,
/// so the same frame there is one the protocol does not have.
async fn read_hello(
    stream: &mut AuthorizedConnection,
    deadline: Instant,
    greeted: Greeted,
    known: &Known,
) -> Result<([u8; 32], HostInstance), Error> {
    let identity = stream.identity().clone();
    let is_tailscale = matches!(stream.admission_protocol(), AdmissionProtocol::Tailscale);
    let names_both_ends = |host: &PeerIdentity, client: &PeerIdentity| {
        *host == identity.remote_node && *client == identity.local_node
    };
    let frame = timeout_at(deadline, read_frame(stream, MAX_PACKET))
        .await
        .map_err(|_| Error::HandshakeTimeout)??;
    match greeting(&frame, greeted)? {
        Greeting::Hello {
            session,
            host_node,
            host_instance,
            client_node,
        } if names_both_ends(&host_node, &client_node) && session != [0; 32] => {
            Ok((session, host_instance))
        }
        Greeting::Refused {
            host_node,
            client_node,
            host_key,
            host_key_signature,
        } if is_tailscale && names_both_ends(&host_node, &client_node) => Err(refusal_believed(
            stream,
            known,
            host_key,
            host_key_signature,
        )),
        _ => Err(Error::InvalidProtocol),
    }
}

/// What a refusal in place of the hello comes to: that the host does not let this device in.
/// From a node whose key this computer pinned, only where that key signed the refusal
/// ([`refusal`]), since another program holding the host's port on that computer could say it
/// as well: anything else from that node is not that host.
fn refusal_believed(
    stream: &AuthorizedConnection,
    known: &Known,
    key: Option<String>,
    signature: Option<String>,
) -> Error {
    let Some(pinned) = known.pinned() else {
        return Error::NotPermitted;
    };
    #[cfg(feature = "experimental-lan")]
    {
        let is_signed = || -> Option<bool> {
            let key = decoded::<44>(&key?).ok()?;
            let signature = decoded::<64>(&signature?).ok()?;
            let nodes = stream.identity();
            let host_node = nodes.remote_node.node().ok()?;
            let viewer_node = nodes.local_node.node().ok()?;
            let viewer_address = stream.local_addr().ok()?.ip();
            let signed = refusal(host_node, viewer_node, viewer_address);
            Some(key == pinned && signed.is_signed_by(&key, &signature))
        };
        if is_signed() == Some(true) {
            Error::NotPermitted
        } else {
            Error::TargetMismatch
        }
    }
    #[cfg(not(feature = "experimental-lan"))]
    {
        let _ = (stream, pinned, key, signature);
        Error::TargetMismatch
    }
}

/// The greeting in `frame`: a hello or a refusal of this protocol, read strictly, or, for a
/// maintenance request, of any protocol.
fn greeting(frame: &[u8], greeted: Greeted) -> Result<Greeting, Error> {
    if greeted == Greeted::ForMaintenance {
        return serde_json::from_slice(frame).map_err(|_| Error::InvalidProtocol);
    }
    match serde_json::from_slice(frame).map_err(|_| Error::InvalidProtocol)? {
        AdmissionMessage::Hello {
            version: VERSION,
            session,
            host_node,
            host_instance,
            client_node,
        } => Ok(Greeting::Hello {
            session,
            host_node,
            host_instance,
            client_node,
        }),
        AdmissionMessage::Refused {
            version: VERSION,
            host_node,
            client_node,
            host_key,
            host_key_signature,
        } => Ok(Greeting::Refused {
            host_node,
            client_node,
            host_key,
            host_key_signature,
        }),
        _ => Err(Error::InvalidProtocol),
    }
}

/// [`prepare_verified_as`] for an admission request, which reads the host's greeting strictly.
#[cfg(any(test, feature = "experimental-lan"))]
pub(crate) async fn prepare_verified(
    stream: AuthorizedConnection,
    expected_node: Option<&PeerIdentity>,
    expected_instance: Option<&HostInstance>,
    deadline: Instant,
) -> Result<PreparedAdmission, Error> {
    let greeted = Greeted::Strictly;
    prepare_verified_as(stream, expected_node, expected_instance, deadline, greeted).await
}

/// [`prepare_verified`], reading the host's greeting as `greeted` says.
#[cfg(any(test, feature = "experimental-lan"))]
pub(crate) async fn prepare_verified_as(
    stream: AuthorizedConnection,
    expected_node: Option<&PeerIdentity>,
    expected_instance: Option<&HostInstance>,
    deadline: Instant,
    greeted: Greeted,
) -> Result<PreparedAdmission, Error> {
    let known = Known::default();
    prepare_known(
        stream,
        expected_node,
        expected_instance,
        deadline,
        greeted,
        known,
    )
    .await
}

/// [`prepare_verified_as`] for a side that knows the host by `known` besides its own check.
/// The key pinned for the host the connection reached is read before its greeting, so that a
/// refusal in its place stands by that key alone, and a greeting that cannot be read from a
/// pinned host is not that host's.
async fn prepare_known(
    mut stream: AuthorizedConnection,
    expected_node: Option<&PeerIdentity>,
    expected_instance: Option<&HostInstance>,
    deadline: Instant,
    greeted: Greeted,
    mut known: Known,
) -> Result<PreparedAdmission, Error> {
    let guard = stream.guard();
    guard
        .run(deadline, async move {
            stream.check()?;
            if expected_node.is_some_and(|node| *node != stream.identity().remote_node) {
                return Err(Error::TargetMismatch);
            }
            known.look_up(&stream).await?;
            let (session, instance) = match read_hello(&mut stream, deadline, greeted, &known).await
            {
                Err(Error::InvalidProtocol) if known.pinned().is_some() => {
                    return Err(Error::TargetMismatch)
                }
                hello => hello?,
            };
            if expected_instance.is_some_and(|expected| *expected != instance) {
                return Err(Error::TargetMismatch);
            }
            Ok(PreparedAdmission {
                stream,
                instance,
                session,
                asked: DesktopRequest::default(),
                known,
            })
        })
        .await
}

#[cfg(test)]
async fn request_verified(
    stream: TcpStream,
    identity: crate::tailscale::VerifiedConnection,
    operation: Operation,
    expected_node: Option<&str>,
    expected_instance: Option<&HostInstance>,
    deadline: Instant,
) -> Result<AdmissionResponse, Error> {
    prepare_verified(
        AuthorizedConnection::fixture(stream, identity),
        expected_node
            .map(|n| PeerIdentity::Tailscale(crate::NodeId::try_from(n.to_owned()).unwrap()))
            .as_ref(),
        expected_instance,
        deadline,
    )
    .await?
    .asking(DesktopRequest {
        transport: Transport::Direct,
        features: Features::default(),
    })
    .request(operation, deadline)
    .await
}

pub(crate) async fn connect_desktop(
    target: DesktopTarget,
    asked: DesktopRequest,
) -> Result<Session, Error> {
    // The target is judged before anything is looked up, so a target that may not be joined
    // is refused as that on every computer, also on one with no Tailscale to ask.
    let joined = Joined::try_from(target)?;
    let authority = Authority::discover().await?;
    joined.connect(authority, asked).await
}

/// [`connect_desktop`] with the local Tailscale to ask handed in. It is asked what the one
/// lookup's would be asked, and its answers are judged the same way.
pub(crate) async fn connect_desktop_asking(
    authority: Authority,
    target: DesktopTarget,
    asked: DesktopRequest,
) -> Result<Session, Error> {
    Joined::try_from(target)?.connect(authority, asked).await
}

/// A desktop target that may be joined: the host's addresses, and the hosting instance the
/// host has to answer with where the target was observed.
struct Joined {
    target: PublicTarget,
    instance: Option<HostInstance>,
}

impl TryFrom<DesktopTarget> for Joined {
    type Error = Error;

    /// An observed address that is no tailnet address on the RDX port is refused here,
    /// before any connection is made.
    fn try_from(target: DesktopTarget) -> Result<Self, Error> {
        let (target, instance) = match target {
            DesktopTarget::Direct(target) => (target, None),
            DesktopTarget::Observed { address, host } => (
                PublicTarget::selected(
                    vec![PublicAddress::try_from(address).map_err(|_| Error::Unauthorized)?],
                    host.node,
                )
                .map_err(|_| Error::Unauthorized)?,
                Some(host.instance),
            ),
        };
        Ok(Self { target, instance })
    }
}

impl Joined {
    async fn connect(self, authority: Authority, asked: DesktopRequest) -> Result<Session, Error> {
        request_asking(
            authority,
            &self.target,
            Request::Desktop,
            self.instance.as_ref(),
            asked,
        )
        .await?
        .desktop()
        .await
    }
}

/// A `direct` desktop session with the host at `route` over Tailscale, for a viewer that has no
/// local Tailscale to ask and knows the host by `host_key` alone. See
/// [`Session::connect_desktop_pinned`].
#[cfg(feature = "experimental-lan")]
pub(crate) async fn connect_pinned(
    route: SocketAddr,
    host_key: HostKey,
    tunnel_addresses: &[IpAddr],
    features: Features,
) -> Result<Session, Error> {
    let deadline = Instant::now() + DEADLINE;
    let stream = dial_pinned(route, tunnel_addresses, deadline).await?;
    pinned_over(stream, host_key, features, deadline).await
}

/// The connection a pinned viewer makes to the host at `route`, by `deadline`, under the rules
/// of a pinned join that hold before the host is heard: [`connect_pinned`] and
/// [`thumbnail_pinned`] both dial through here, so the two cannot come to differ.
#[cfg(feature = "experimental-lan")]
async fn dial_pinned(
    route: SocketAddr,
    tunnel_addresses: &[IpAddr],
    deadline: Instant,
) -> Result<TcpStream, Error> {
    // The same rule as for a join at an observed address, before anything is dialed.
    let route = PublicAddress::try_from(route).map_err(|_| Error::Unauthorized)?;
    let stream = connect_candidate(route.socket_addr(), deadline, Request::Desktop).await?;
    // The host signs the address it sees the request come from, and this side verifies the
    // signature with its own, which must be one of this device's tunnel addresses in
    // Tailscale's ranges. That is no proof that the connection goes through Tailscale (see
    // `is_tunnel_address`): the pinned key's signature over this address is what stands for
    // the host, and a path that relays or translates the connection fails it.
    let local = stream.local_addr().map_err(|_| Error::Io)?.ip();
    if !is_tunnel_address(local, tunnel_addresses) {
        return Err(Error::Unauthorized);
    }
    Ok(stream)
}

/// Whether `local` may be the address a pinned join leaves from: an address in Tailscale's
/// ranges that is one of `tunnel_addresses`, the addresses the caller lists for this
/// device's up tunnel interfaces. That leaves out an address on the local network, loopback
/// and another VPN's address outside those ranges. It does not tell this device's Tailscale
/// address from another address in them: a phone's cellular interface is point-to-point, so
/// a caller may list it as a tunnel, and its carrier's address may lie in the shared range
/// that Tailscale's IPv4 addresses come from. Such an address passes, and only the pinned
/// key's signature over it tells the host from another computer.
#[cfg(feature = "experimental-lan")]
fn is_tunnel_address(local: IpAddr, tunnel_addresses: &[IpAddr]) -> bool {
    let local = local.to_canonical();
    PublicAddress::from_ip(local).is_ok()
        && tunnel_addresses
            .iter()
            .any(|address| address.to_canonical() == local)
}

/// The admission of a pinned join over the connection `stream` made to the host.
#[cfg(feature = "experimental-lan")]
async fn pinned_over(
    mut stream: TcpStream,
    host_key: HostKey,
    features: Features,
    deadline: Instant,
) -> Result<Session, Error> {
    stream.set_nodelay(true).map_err(|_| Error::Io)?;
    dial::enable_keepalive(&stream);
    let greeted = deadline.min(Instant::now() + Duration::from_secs(3));
    let (session, instance, identity) = read_pinned_hello(&mut stream, host_key, greeted).await?;
    let asked = DesktopRequest {
        transport: Transport::Direct,
        features,
    };
    PreparedAdmission {
        stream: AuthorizedConnection::pinned(stream, identity, host_key),
        instance,
        session,
        asked,
        // The connection pins the scanned key itself, and this computer's pins are not asked.
        known: Known::default(),
    }
    .request(Operation::Desktop, deadline)
    .await?
    .desktop()
    .await
}

/// The session and instance of a pinned host's hello, and the two nodes it names, which
/// nothing verifies here: only the signature of the acceptance can stand for them. A
/// `Refused` frame in its place is believed only when signed by `host_key` ([`refusal`]);
/// an unsigned or wrong-key refusal returns [`Error::TargetMismatch`]. A connection the host
/// ends before any byte of its hello is [`Error::Closed`], and a connection cut once the
/// hello began is [`Error::Io`], as everywhere.
#[cfg(feature = "experimental-lan")]
async fn read_pinned_hello(
    stream: &mut TcpStream,
    host_key: HostKey,
    deadline: Instant,
) -> Result<([u8; 32], HostInstance, ConnectionIdentity), Error> {
    let opening = async {
        let mut first = [0; 1];
        if stream.read(&mut first).await.map_err(|_| Error::Io)? == 0 {
            return Err(Error::Closed);
        }
        read_packet(&mut (&first[..]).chain(&mut *stream)).await
    };
    match timeout_at(deadline, opening)
        .await
        .map_err(|_| Error::HandshakeTimeout)??
    {
        AdmissionMessage::Hello {
            version: VERSION,
            session,
            host_node: host @ PeerIdentity::Tailscale(_),
            host_instance,
            client_node: viewer @ PeerIdentity::Tailscale(_),
        } if session != [0; 32] => {
            let identity = ConnectionIdentity {
                local_node: viewer,
                remote_node: host,
                tailscale: None,
            };
            Ok((session, host_instance, identity))
        }
        AdmissionMessage::Refused {
            version: VERSION,
            host_node: PeerIdentity::Tailscale(host_node),
            client_node: PeerIdentity::Tailscale(viewer_node),
            host_key: key,
            host_key_signature: signature,
        } => {
            let is_signed = || -> Option<bool> {
                let key = decoded::<44>(&key?).ok()?;
                let signature = decoded::<64>(&signature?).ok()?;
                let viewer_address = stream.local_addr().ok()?.ip();
                let signed = refusal(host_node.as_str(), viewer_node.as_str(), viewer_address);
                Some(key == host_key && signed.is_signed_by(&key, &signature))
            };
            if is_signed() == Some(true) {
                Err(Error::NotPermitted)
            } else {
                Err(Error::TargetMismatch)
            }
        }
        _ => Err(Error::InvalidProtocol),
    }
}

/// Whether an acceptance answers what was asked: the very transport, and no feature that was
/// not asked for. A host that answers anything else is not believed in part.
fn answers(asked: &DesktopRequest, transport: Transport, features: &Features) -> bool {
    transport == asked.transport && features.is_within(&asked.features)
}

/// `encoded` as the N bytes it is the base64 of, and nothing else.
fn decoded<const N: usize>(encoded: &str) -> Result<[u8; N], Error> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| Error::InvalidProtocol)?;
    bytes.try_into().map_err(|_| Error::InvalidProtocol)
}

/// What an answer's key is checked against, held apart from the answer it came with.
struct Claimed {
    stream: AuthorizedConnection,
    instance: HostInstance,
    session: [u8; 32],
    viewer_nonce: Option<[u8; 32]>,
    known: Known,
    deadline: Instant,
}

impl Claimed {
    fn claim(&self) -> KeyClaim<'_> {
        KeyClaim {
            stream: &self.stream,
            instance: &self.instance,
            session: &self.session,
            viewer_nonce: self.viewer_nonce.as_ref(),
            known: &self.known,
            deadline: self.deadline,
        }
    }
}

/// What an answer over Tailscale says of the host's key.
struct KeyClaim<'a> {
    stream: &'a AuthorizedConnection,
    instance: &'a HostInstance,
    session: &'a [u8; 32],
    /// The nonce this side's request named.
    viewer_nonce: Option<&'a [u8; 32]>,
    /// The key pinned for the host, and the pins a key it had none for is saved in.
    known: &'a Known,
    /// When the answer is due, which also ends the wait for a pin to be saved.
    deadline: Instant,
}

impl KeyClaim<'_> {
    /// [`Self::verified`], and the key that verified pinned for the host's node where this
    /// side pins keys and had none for it.
    async fn believed(
        &self,
        key: Option<String>,
        signature: Option<String>,
    ) -> Result<Option<HostKey>, Error> {
        let believed = self.verified(key, signature)?;
        self.known.pin(self.stream, believed, self.deadline).await;
        Ok(believed)
    }

    /// The host's key, once its signature is found to be over this very answer: this side's
    /// session, hosting instance and nonce, the two nodes as its own check verified them, and
    /// this side's own address on the connection, which is the one the host saw.
    ///
    /// Where nothing is pinned for the host, an answer without a key is fine here, as from a
    /// host from before the keys; only a development viewer takes a `direct` session on one
    /// ([`AdmissionResponse::desktop`]). One field without the other, a key in answer to a request
    /// without a nonce, a wrong length or encoding and a signature that does not verify are
    /// each a protocol error, and no session is made of the connection.
    ///
    /// Where this computer pinned a key for the host's node, only that key's own signature
    /// over all of the above stands for the host: another key, no key or anything else is
    /// [`Error::TargetMismatch`]. The node is the one this side's own check verified, which
    /// names the host's computer whoever holds its address there, so a program other than
    /// the host could have answered.
    ///
    /// A connection that pins the host's key itself ([`AuthorizedConnection::pinned`]) had no
    /// such check: its nodes are the ones the hello claimed. There the key must come, and be
    /// the pinned one with its own signature over all of the above. An acceptance without a
    /// key is a protocol error, and another key or a signature that does not verify is
    /// [`Error::TargetMismatch`].
    fn verified(
        &self,
        key: Option<String>,
        signature: Option<String>,
    ) -> Result<Option<HostKey>, Error> {
        let scanned = self.stream.pinned_key();
        let pinned = scanned.copied().or_else(|| self.known.pinned());
        // Whatever else comes from a node whose key this computer pinned is not that host.
        let refused = match (scanned, pinned) {
            (None, Some(_)) => Error::TargetMismatch,
            _ => Error::InvalidProtocol,
        };
        let (key, signature) = match (key, signature) {
            (None, None) if pinned.is_none() => return Ok(None),
            (Some(key), Some(signature)) => (
                decoded::<44>(&key).map_err(|_| refused)?,
                decoded::<64>(&signature).map_err(|_| refused)?,
            ),
            _ => return Err(refused),
        };
        #[cfg(feature = "experimental-lan")]
        {
            let nodes = self.stream.identity();
            let viewer_address = self.stream.local_addr().map_err(|_| Error::Io)?.ip();
            let acceptance = Acceptance {
                session: self.session,
                host_instance: self.instance.as_str(),
                host_node: nodes.remote_node.node()?,
                viewer_node: nodes.local_node.node()?,
                viewer_nonce: self.viewer_nonce.ok_or(refused)?,
                viewer_address,
            };
            let is_signed = acceptance.is_signed_by(&key, &signature);
            match pinned {
                None if is_signed => Ok(Some(key)),
                None => Err(Error::InvalidProtocol),
                // Only the pinned key's own signature over this very answer stands for the
                // host: another key names another program, and a signature over another
                // nonce or address was made for another request.
                Some(pinned) if key == pinned && is_signed => Ok(Some(key)),
                Some(_) => Err(Error::TargetMismatch),
            }
        }
        // A build that cannot check a signature takes no key on trust.
        #[cfg(not(feature = "experimental-lan"))]
        {
            let _ = (
                self.instance,
                self.session,
                self.viewer_nonce,
                key,
                signature,
            );
            Err(Error::InvalidProtocol)
        }
    }
}

impl AdmissionResponse {
    /// The name to report with the acknowledgement of a LAN desktop acceptance. It is left
    /// out on a connection that did not negotiate it.
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn with_viewer_name(mut self, name: Option<String>) -> Self {
        self.viewer_name = name;
        self
    }

    #[cfg_attr(not(feature = "experimental-lan"), allow(unused_mut))]
    pub(crate) async fn desktop(mut self) -> Result<Session, Error> {
        if self.operation != Operation::Desktop {
            return Err(Error::InvalidProtocol);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::HandshakeTimeout);
        }
        self.stream.check()?;
        let negotiated = match (self.stream.admission_protocol(), self.message) {
            (
                AdmissionProtocol::Tailscale,
                AdmissionMessage::Accepted {
                    version: VERSION,
                    session,
                    transport,
                    features,
                    host_key,
                    host_key_signature,
                },
            ) if session == self.session && answers(&self.asked, transport, &features) => {
                let claim = KeyClaim {
                    stream: &self.stream,
                    instance: &self.instance,
                    session: &self.session,
                    viewer_nonce: self.viewer_nonce.as_ref(),
                    known: &self.known,
                    deadline: self.deadline,
                };
                let believed = claim.believed(host_key, host_key_signature).await?;
                // A viewer of any channel but development takes a `direct` session only from a
                // host that signed its acceptance (docs/direct.md §22.1), so a key it pinned
                // stands for the host from then on. That is trust on first use: where a key is
                // pinned, a program that holds the host's node and signs with another is refused
                // (`verified`); on first contact a signed answer is trusted and pinned.
                let is_unsigned_direct = transport == Transport::Direct && believed.is_none();
                if is_unsigned_direct && rdx_protocol::CHANNEL != "development" {
                    return Err(Error::InvalidProtocol);
                }
                Negotiated {
                    transport,
                    features,
                    // Only a `direct` session holds the key: its binding reads it.
                    host_key: believed.filter(|_| transport == Transport::Direct),
                    end: Role::Viewer,
                    instance: self.instance.clone(),
                }
            }
            #[cfg(feature = "experimental-lan")]
            (
                AdmissionProtocol::Lan,
                AdmissionMessage::LanAccepted {
                    version: VERSION,
                    session,
                    challenge,
                    transport,
                    features,
                    host_platform,
                },
            ) if session == self.session
                && challenge != [0; 32]
                && (host_platform.is_none() || self.stream.exchanges_platform())
                && answers(&self.asked, transport, &features) =>
            {
                if let Some(platform) = host_platform {
                    self.stream.report_peer_platform(platform);
                }
                let viewer_name = self.viewer_name.take();
                let echoed = (session, challenge);
                acknowledge_lan(&mut self.stream, self.deadline, echoed, viewer_name).await?;
                Negotiated {
                    transport,
                    features,
                    // The TLS connection proved the host's key, so no acceptance carries it.
                    host_key: None,
                    end: Role::Viewer,
                    instance: self.instance.clone(),
                }
            }
            (
                _,
                AdmissionMessage::Busy {
                    version: VERSION,
                    session,
                    ..
                },
            ) if session == self.session => return Err(Error::Busy),
            // A host that let this device in and cannot run the `direct` session it asked
            // for. A viewer believes it only for a `direct` request, the only kind this
            // build's viewers ask; hosts now say it to a `webrtc` request too, which ends here
            // as a protocol error.
            (
                _,
                AdmissionMessage::Unavailable {
                    version: VERSION,
                    session,
                    ..
                },
            ) if session == self.session && self.asked.transport == Transport::Direct => {
                return Err(Error::DirectUnavailable)
            }
            _ => return Err(Error::InvalidProtocol),
        };
        if Instant::now() >= self.deadline {
            return Err(Error::HandshakeTimeout);
        }
        self.stream.check()?;
        Ok(Session::admitted(self.stream, self.session, negotiated))
    }
    /// What the host said of itself in answer to a status request over Tailscale, once the
    /// key it signed with is believed.
    pub(crate) async fn observed(self) -> Result<HostObservation, Error> {
        let address = self.stream.peer_addr().map_err(|_| Error::Io)?;
        let identity = self.stream.identity().clone();
        let (claimed, message) = self.claimed();
        let (key, signature, message) = message.without_key();
        let instance = claimed.instance.clone();
        let observed = status_response(address, identity, instance, claimed.session, message)?;
        claimed.claim().believed(key, signature).await?;
        Ok(observed)
    }

    /// What a key in the host's answer is checked against, and the answer.
    fn claimed(self) -> (Claimed, AdmissionMessage) {
        let claimed = Claimed {
            stream: self.stream,
            instance: self.instance,
            session: self.session,
            viewer_nonce: self.viewer_nonce,
            known: self.known,
            deadline: self.deadline,
        };
        (claimed, self.message)
    }

    #[cfg(feature = "experimental-lan")]
    pub(crate) fn status(self) -> Result<(HostInstance, HostStatus), Error> {
        if self.operation != Operation::Status {
            return Err(Error::InvalidProtocol);
        }
        self.stream.check()?;
        match self.message {
            AdmissionMessage::Status {
                version: VERSION,
                session,
                host_instance,
                snapshot,
                ..
            } if session == self.session && host_instance == self.instance => {
                Ok((host_instance, snapshot))
            }
            _ => Err(Error::InvalidProtocol),
        }
    }
}

pub(crate) async fn query_status(target: &PublicTarget) -> Result<HostObservation, Error> {
    query_status_asking(
        Authority::discover().await?,
        target,
        StatusCheck::BeforeJoin,
    )
    .await
}

/// [`query_status`] with the local Tailscale to ask handed in, checking as `check` says. It is
/// asked what the one lookup's would be asked, and its answers are judged the same way.
pub(crate) async fn query_status_asking(
    authority: Authority,
    target: &PublicTarget,
    check: StatusCheck,
) -> Result<HostObservation, Error> {
    let asked = DesktopRequest::default();
    request_asking(authority, target, Request::Status(check), None, asked)
        .await?
        .observed()
        .await
}

pub(crate) async fn query_apps(target: &PublicTarget) -> Result<AppsAnswer, Error> {
    let authority = Authority::discover().await?;
    asked_of_each(
        authority,
        target,
        Request::Apps,
        None,
        |prepared, deadline| async move {
            let is_pinned = prepared.is_pinned();
            apps_answer(prepared.request(Operation::Apps, deadline).await, is_pinned).await
        },
    )
    .await
}

/// Which build the host at `target` runs, asked of a host that lets this device in.
pub(crate) async fn query_build(target: &PublicTarget) -> Result<BuildAnswer, Error> {
    let authority = Authority::discover().await?;
    let (instance, session, heard) = maintain(authority, target, Ask::Build).await?;
    maintenance::build_answer(&instance, session, heard)
}

/// Asks the host at `target`, which lets this device in, to update itself.
pub(crate) async fn request_update(target: &PublicTarget) -> Result<UpdateAnswer, Error> {
    let authority = Authority::discover().await?;
    let (instance, session, heard) = maintain(authority, target, Ask::Update).await?;
    maintenance::update_answer(&instance, session, heard)
}

async fn maintain(
    authority: Authority,
    target: &PublicTarget,
    ask: Ask,
) -> Result<(HostInstance, [u8; 32], Heard), Error> {
    let request = Request::Maintenance(ask);
    asked_of_each(authority, target, request, None, |prepared, deadline| {
        prepared.maintenance(ask, deadline)
    })
    .await
}

/// What the client makes of the host's answer to its apps request, once the host greeted it.
/// `is_pinned` says that this computer pinned the host's key.
async fn apps_answer(
    response: Result<AdmissionResponse, Error>,
    is_pinned: bool,
) -> Result<AppsAnswer, Error> {
    match response {
        Ok(response) => {
            response.stream.check()?;
            let (claimed, message) = response.claimed();
            let (key, signature, message) = message.without_key();
            let answer = apps_response(&claimed.instance, claimed.session, message)?;
            // A host that lists nothing says nothing a key must stand for.
            if let AppsAnswer::Listed { .. } = answer {
                claimed.claim().believed(key, signature).await?;
            }
            Ok(answer)
        }
        // A host from before the list reads no such request, and closes once it is asked. A
        // host whose key this computer pinned is not from before it, and nothing says which
        // computer closed: a host that stops, or a connection that is cut, ends the same way.
        Err(Error::Io) if is_pinned => Err(Error::Closed),
        Err(Error::Io) => Ok(AppsAnswer::Unsupported),
        Err(error) => Err(error),
    }
}

/// The apps in `message`, the answer to the apps request of `session` at `instance`. A list
/// that breaks the list's rules is refused whole, so none of it is ever shown.
fn apps_response(
    instance: &HostInstance,
    session: [u8; 32],
    message: AdmissionMessage,
) -> Result<AppsAnswer, Error> {
    match message {
        AdmissionMessage::Apps {
            version: VERSION,
            session: received,
            host_instance,
            apps,
            has_more,
            ..
        } if received == session
            && host_instance == *instance
            && apps.len() <= crate::apps::MAX_APPS
            && apps.iter().all(HostApp::is_carried) =>
        {
            Ok(AppsAnswer::Listed { apps, has_more })
        }
        AdmissionMessage::Unavailable {
            version: VERSION,
            session: received,
            ..
        } if received == session => Ok(AppsAnswer::Unsupported),
        _ => Err(Error::InvalidProtocol),
    }
}

#[cfg(any(test, feature = "experimental-lan"))]
impl PreparedAdmission {
    /// Asks the host that greeted this side for a picture of its main display, and reads its
    /// answer.
    pub(crate) async fn thumbnail(self, deadline: Instant) -> Result<ThumbnailAnswer, Error> {
        let is_pinned = self.is_pinned();
        let response = self.request(Operation::Thumbnail, deadline).await;
        thumbnail_answer(response, is_pinned).await
    }
}

/// What the client makes of the host's answer to its thumbnail request, once the host greeted
/// it. `is_pinned` says that this computer pinned the host's key.
#[cfg(any(test, feature = "experimental-lan"))]
async fn thumbnail_answer(
    response: Result<AdmissionResponse, Error>,
    is_pinned: bool,
) -> Result<ThumbnailAnswer, Error> {
    match response {
        Ok(response) => {
            response.stream.check()?;
            let (claimed, message) = response.claimed();
            let (key, signature, message) = message.without_key();
            let answer = thumbnail_response(&claimed.instance, claimed.session, message)?;
            // A host that sends no picture shows nothing a key must stand for.
            if let ThumbnailAnswer::Picture(_) = answer {
                claimed.claim().believed(key, signature).await?;
            }
            Ok(answer)
        }
        // A host from before the picture reads no such request, and closes once it is asked.
        // A host whose key this computer pinned is no host from before it, as for an apps
        // request, and nothing says which computer closed.
        Err(Error::Io) if is_pinned => Err(Error::Closed),
        Err(Error::Io) => Ok(ThumbnailAnswer::Unsupported),
        Err(error) => Err(error),
    }
}

/// The picture in `message`, the answer to the thumbnail request of `session` at `instance`.
/// A picture that breaks the picture's rules is refused with the whole answer, so none of it
/// is ever shown.
#[cfg(any(test, feature = "experimental-lan"))]
fn thumbnail_response(
    instance: &HostInstance,
    session: [u8; 32],
    message: AdmissionMessage,
) -> Result<ThumbnailAnswer, Error> {
    match message {
        AdmissionMessage::Thumbnail {
            version: VERSION,
            session: received,
            host_instance,
            jpeg,
            ..
        } if received == session && host_instance == *instance => {
            let jpeg = STANDARD.decode(jpeg).map_err(|_| Error::InvalidProtocol)?;
            if !crate::thumbnail::is_carried(&jpeg) {
                return Err(Error::InvalidProtocol);
            }
            Ok(ThumbnailAnswer::Picture(jpeg))
        }
        AdmissionMessage::Unavailable {
            version: VERSION,
            session: received,
            ..
        } if received == session => Ok(ThumbnailAnswer::Unsupported),
        _ => Err(Error::InvalidProtocol),
    }
}

/// A picture of the main display of the host at `route` over Tailscale, for a viewer that has
/// no local Tailscale to ask and knows the host by `host_key` alone. See
/// [`Session::query_thumbnail_pinned`].
#[cfg(feature = "experimental-lan")]
pub(crate) async fn thumbnail_pinned(
    route: SocketAddr,
    host_key: HostKey,
    tunnel_addresses: &[IpAddr],
) -> Result<ThumbnailAnswer, Error> {
    // Dialed as a pinned join dials: the pinned key's signature over this side's address is
    // what stands for the host.
    let deadline = Instant::now() + PINNED_THUMBNAIL_DEADLINE;
    let stream = dial_pinned(route, tunnel_addresses, deadline).await?;
    thumbnail_pinned_over(stream, host_key, deadline).await
}

/// The thumbnail request of a pinned viewer over the connection `stream` made to the host.
#[cfg(feature = "experimental-lan")]
async fn thumbnail_pinned_over(
    stream: TcpStream,
    host_key: HostKey,
    deadline: Instant,
) -> Result<ThumbnailAnswer, Error> {
    let asked = async {
        let mut stream = stream;
        stream.set_nodelay(true).map_err(|_| Error::Io)?;
        let greeted = deadline.min(Instant::now() + Duration::from_secs(3));
        let (session, instance, identity) =
            read_pinned_hello(&mut stream, host_key, greeted).await?;
        PreparedAdmission {
            stream: AuthorizedConnection::pinned(stream, identity, host_key),
            instance,
            session,
            asked: DesktopRequest::default(),
            // The connection pins the scanned key itself, and this computer's pins are not
            // asked.
            known: Known::default(),
        }
        .thumbnail(deadline)
        .await
    };
    timeout_at(deadline, asked)
        .await
        .map_err(|_| Error::HandshakeTimeout)?
}

fn status_response(
    address: SocketAddr,
    identity: ConnectionIdentity,
    instance: HostInstance,
    session: [u8; 32],
    response: AdmissionMessage,
) -> Result<HostObservation, Error> {
    match response {
        AdmissionMessage::Status {
            version: VERSION,
            session: received,
            host_instance,
            snapshot,
            ..
        } if received == session && host_instance == instance => Ok(HostObservation {
            host: HostIdentity {
                node: identity.remote_node.node()?.to_owned(),
                instance,
            },
            status: snapshot,
            address,
        }),
        _ => Err(Error::InvalidProtocol),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tailscale::VerifiedConnection;
    async fn authenticate_verified_fixture(
        stream: TcpStream,
        identity: VerifiedConnection,
        instance: HostInstance,
        deadline: Instant,
    ) -> Result<AuthenticatedIntent, Error> {
        super::authenticate_verified(
            AuthorizedConnection::fixture(stream, identity),
            instance,
            deadline,
        )
        .await
    }
    async fn prepare_verified_fixture(
        stream: TcpStream,
        identity: VerifiedConnection,
        node: Option<&str>,
        instance: Option<&HostInstance>,
        deadline: Instant,
    ) -> Result<PreparedAdmission, Error> {
        super::prepare_verified(
            AuthorizedConnection::fixture(stream, identity),
            node.map(|n| PeerIdentity::Tailscale(crate::NodeId::try_from(n.to_owned()).unwrap()))
                .as_ref(),
            instance,
            deadline,
        )
        .await
    }

    use tokio::{io::AsyncWriteExt, net::TcpListener};

    async fn pending(operation: Operation) -> (PendingRequest, TcpStream) {
        pending_with(operation, None).await
    }

    /// As [`pending`], for a request that asks `maintenance` where it is one.
    async fn pending_with(
        operation: Operation,
        maintenance: Option<Ask>,
    ) -> (PendingRequest, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, host) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let request = PendingRequest {
            #[cfg(feature = "experimental-lan")]
            _expiry: None,
            stream: AuthorizedConnection::fixture(
                host.unwrap().0,
                VerifiedConnection {
                    local_node: "host-fixture".into(),
                    remote_node: "client-fixture".into(),
                },
            ),
            session: [7; 32],
            operation,
            asked: (operation == Operation::Desktop).then(|| asking(Transport::Direct, &[])),
            viewer_nonce: None,
            maintenance,
            instance: instance('a'),
            deadline: Instant::now() + DEADLINE,
            identity: None,
        };
        (request, client.unwrap())
    }

    /// What every host of these tests does unless a test says otherwise: it accepts as one
    /// that runs `direct` sessions and honours no feature.
    async fn accept(request: PendingRequest) -> Result<Session, Error> {
        request.desktop(&direct_service(&[])).await
    }

    fn snapshot() -> HostStatus {
        HostStatus {
            availability: Default::default(),
            listener: "listening".into(),
            screen_capture: "granted".into(),
            accessibility: "denied".into(),
            desktop: "unverified".into(),
            occupancy: "active".into(),
        }
    }

    #[test]
    fn preflight_requires_all_readiness_fields() {
        let mut status = snapshot();
        status.screen_capture = "verified".into();
        status.accessibility = "verified".into();
        status.desktop = "preflight_verified".into();
        status.occupancy = "vacant".into();
        assert!(status.available());
        status.desktop = "verification_pending".into();
        assert!(!status.available());
        status.desktop = "preflight_verified".into();
        for (field, value) in [
            ("listener", "starting"),
            ("screen_capture", "unknown"),
            ("screen_capture", "granted"),
            ("accessibility", "unknown"),
            ("desktop", "not_attempted"),
            ("occupancy", "in_use"),
        ] {
            let mut changed = status.clone();
            match field {
                "listener" => changed.listener = value.into(),
                "screen_capture" => changed.screen_capture = value.into(),
                "accessibility" => changed.accessibility = value.into(),
                "desktop" => changed.desktop = value.into(),
                "occupancy" => changed.occupancy = value.into(),
                _ => unreachable!(),
            }
            assert!(!changed.available(), "{field}");
        }
    }

    fn instance(digit: char) -> HostInstance {
        digit.to_string().repeat(64).parse().unwrap()
    }

    fn features(names: &[&str]) -> Features {
        Features::new(names.iter().map(|name| (*name).to_owned()).collect()).unwrap()
    }

    #[test]
    fn status_is_bound_to_hello_instance_and_challenge() {
        for (reported, challenge, version, accepted) in [
            (instance('a'), [7; 32], VERSION, true),
            (instance('b'), [7; 32], VERSION, false),
            (instance('a'), [8; 32], VERSION, false),
            (instance('a'), [7; 32], VERSION + 1, false),
        ] {
            let result = status_response(
                "127.0.0.1:49379".parse().unwrap(),
                VerifiedConnection {
                    local_node: "client-fixture".into(),
                    remote_node: "host-fixture".into(),
                }
                .try_into()
                .unwrap(),
                instance('a'),
                [7; 32],
                AdmissionMessage::Status {
                    version,
                    session: challenge,
                    host_instance: reported,
                    snapshot: snapshot(),
                    host_key: None,
                    host_key_signature: None,
                },
            );
            assert_eq!(result.is_ok(), accepted);
            if let Ok(observation) = result {
                assert_eq!(observation.host.node, "host-fixture");
                assert_eq!(observation.host.instance, instance('a'));
                assert_eq!(observation.status, snapshot());
            }
        }
    }

    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, host) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        (client.unwrap(), host.unwrap().0)
    }

    /// A connected pair whose two ends have addresses of their own, as the viewer and the
    /// host of a Tailscale connection do: what is signed of the viewer's address can then
    /// not be the host's address by mistake. Linux and Windows give a loopback the whole of
    /// 127.0.0.0/8, and a Mac's lo0 holds 127.0.0.1 alone, and a link-local address of its
    /// own beside `::1`.
    async fn apart() -> (TcpStream, TcpStream) {
        #[cfg(target_os = "macos")]
        let (viewer, host): (SocketAddr, SocketAddr) = {
            // SAFETY: a call that reads the C string it is given and keeps nothing of it.
            let lo0 = unsafe { libc::if_nametoindex(c"lo0".as_ptr()) };
            let link_local = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
            let viewer = std::net::SocketAddrV6::new(link_local, 0, 0, lo0);
            (viewer.into(), "[::1]:0".parse().unwrap())
        };
        #[cfg(not(target_os = "macos"))]
        let (viewer, host): (SocketAddr, SocketAddr) = (
            "127.0.0.2:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        );
        let listener = TcpListener::bind(host).await.unwrap();
        let socket = match viewer {
            SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
            SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
        }
        .unwrap();
        socket.bind(viewer).unwrap();
        let (client, host) = tokio::join!(
            socket.connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (client, host) = (client.unwrap(), host.unwrap().0);
        assert_ne!(
            client.local_addr().unwrap().ip(),
            host.local_addr().unwrap().ip()
        );
        (client, host)
    }

    fn client_identity() -> VerifiedConnection {
        VerifiedConnection {
            local_node: "client-fixture".into(),
            remote_node: "host-fixture".into(),
        }
    }

    fn host_identity() -> VerifiedConnection {
        VerifiedConnection {
            local_node: "host-fixture".into(),
            remote_node: "client-fixture".into(),
        }
    }

    fn hello() -> serde_json::Value {
        serde_json::json!({
            "kind": "hello", "version": VERSION, "session": vec![7; 32],
            "host_node": "host-fixture", "host_instance": "a".repeat(64),
            "client_node": "client-fixture",
        })
    }

    fn refused() -> serde_json::Value {
        serde_json::json!({
            "kind": "refused", "version": VERSION,
            "host_node": "host-fixture", "client_node": "client-fixture",
        })
    }

    /// An installed peer of the same session protocol reads these frames strictly, so what
    /// this build writes must not change. The refusal is the one frame an older peer does not
    /// know: it fails to read it and ends the attempt.
    #[test]
    fn admission_frames_keep_their_exact_bytes() {
        let node =
            |name: &str| PeerIdentity::Tailscale(crate::NodeId::try_from(name.to_owned()).unwrap());
        let (host, client) = (node("host-fixture"), node("client-fixture"));
        let session = [7; 32];
        let sevens = format!("[7{}]", ",7".repeat(31));
        let a = "a".repeat(64);
        let status = r#"{"availability":{"generation":0,"available_age_ms":null,"uncertainty_ms":0,"valid":false},"listener":"listening","screen_capture":"granted","accessibility":"denied","desktop":"unverified","occupancy":"active"}"#;
        let frames = [
            (
                AdmissionMessage::Hello {
                    version: VERSION,
                    session,
                    host_node: host.clone(),
                    host_instance: instance('a'),
                    client_node: client.clone(),
                },
                format!(
                    r#"{{"kind":"hello","version":4,"session":{sevens},"host_node":"host-fixture","host_instance":"{a}","client_node":"client-fixture"}}"#
                ),
            ),
            (
                AdmissionMessage::Request {
                    version: VERSION,
                    session,
                    operation: Operation::Desktop,
                    host_node: host.clone(),
                    host_instance: instance('a'),
                    transport: Some(Transport::Webrtc),
                    features: Some(Features::default()),
                    viewer_nonce: None,
                },
                format!(
                    r#"{{"kind":"request","version":4,"session":{sevens},"operation":"desktop","host_node":"host-fixture","host_instance":"{a}","transport":"webrtc","features":[]}}"#
                ),
            ),
            (
                AdmissionMessage::Request {
                    version: VERSION,
                    session,
                    operation: Operation::Desktop,
                    host_node: host.clone(),
                    host_instance: instance('a'),
                    transport: Some(Transport::Direct),
                    features: Some(features(&["input", "viewport"])),
                    viewer_nonce: None,
                },
                format!(
                    r#"{{"kind":"request","version":4,"session":{sevens},"operation":"desktop","host_node":"host-fixture","host_instance":"{a}","transport":"direct","features":["input","viewport"]}}"#
                ),
            ),
            // A viewer's own nonce, which the host signs over with its key.
            (
                AdmissionMessage::Request {
                    version: VERSION,
                    session,
                    operation: Operation::Desktop,
                    host_node: host.clone(),
                    host_instance: instance('a'),
                    transport: Some(Transport::Direct),
                    features: Some(Features::default()),
                    viewer_nonce: Some([9; 32]),
                },
                format!(
                    r#"{{"kind":"request","version":4,"session":{sevens},"operation":"desktop","host_node":"host-fixture","host_instance":"{a}","transport":"direct","features":[],"viewer_nonce":[9{}]}}"#,
                    ",9".repeat(31)
                ),
            ),
            // A status request names no transport and has no list.
            (
                AdmissionMessage::Request {
                    version: VERSION,
                    session,
                    operation: Operation::Status,
                    host_node: host.clone(),
                    host_instance: instance('a'),
                    transport: None,
                    features: None,
                    viewer_nonce: None,
                },
                format!(
                    r#"{{"kind":"request","version":4,"session":{sevens},"operation":"status","host_node":"host-fixture","host_instance":"{a}"}}"#
                ),
            ),
            (
                AdmissionMessage::Accepted {
                    version: VERSION,
                    session,
                    transport: Transport::Webrtc,
                    features: Features::default(),
                    host_key: None,
                    host_key_signature: None,
                },
                format!(
                    r#"{{"kind":"accepted","version":4,"session":{sevens},"transport":"webrtc","features":[]}}"#
                ),
            ),
            (
                AdmissionMessage::Accepted {
                    version: VERSION,
                    session,
                    transport: Transport::Direct,
                    features: features(&["input"]),
                    host_key: Some("a2V5".into()),
                    host_key_signature: Some("c2lnbmVk".into()),
                },
                format!(
                    r#"{{"kind":"accepted","version":4,"session":{sevens},"transport":"direct","features":["input"],"host_key":"a2V5","host_key_signature":"c2lnbmVk"}}"#
                ),
            ),
            (
                AdmissionMessage::Unavailable {
                    version: VERSION,
                    session,
                    host_key: None,
                    host_key_signature: None,
                },
                format!(r#"{{"kind":"unavailable","version":4,"session":{sevens}}}"#),
            ),
            (
                AdmissionMessage::Busy {
                    version: VERSION,
                    session,
                    host_key: None,
                    host_key_signature: None,
                },
                format!(r#"{{"kind":"busy","version":4,"session":{sevens}}}"#),
            ),
            (
                AdmissionMessage::Status {
                    version: VERSION,
                    session,
                    host_instance: instance('a'),
                    snapshot: snapshot(),
                    host_key: None,
                    host_key_signature: None,
                },
                format!(
                    r#"{{"kind":"status","version":4,"session":{sevens},"host_instance":"{a}","snapshot":{status}}}"#
                ),
            ),
            (
                AdmissionMessage::Refused {
                    version: VERSION,
                    host_node: host,
                    client_node: client,
                    host_key: None,
                    host_key_signature: None,
                },
                r#"{"kind":"refused","version":4,"host_node":"host-fixture","client_node":"client-fixture"}"#.to_owned(),
            ),
        ];
        for (frame, bytes) in frames {
            assert_eq!(serde_json::to_string(&frame).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn a_refusal_is_believed_only_when_it_names_both_ends_as_verified() {
        for (field, value, expected) in [
            ("version", serde_json::json!(VERSION), Error::NotPermitted),
            (
                "version",
                serde_json::json!(VERSION + 1),
                Error::InvalidProtocol,
            ),
            ("host_node", "other-fixture".into(), Error::InvalidProtocol),
            (
                "client_node",
                "other-fixture".into(),
                Error::InvalidProtocol,
            ),
            ("reason", "none".into(), Error::InvalidProtocol),
        ] {
            let (client, mut host) = sockets().await;
            let mut frame = refused();
            frame[field] = value;
            write_packet(&mut host, &frame).await.unwrap();
            let result = request_verified(
                client,
                client_identity(),
                Operation::Desktop,
                Some("host-fixture"),
                None,
                Instant::now() + DEADLINE,
            )
            .await;
            assert!(
                matches!(result, Err(actual) if actual == expected),
                "{field}"
            );
            assert_eq!(host.read(&mut [0]).await.unwrap(), 0, "{field}");
        }
    }

    /// Whoever the host refuses is told so with the one frame, and no session is made of the
    /// connection. Another of the owner's devices, here one without the capability, is listed
    /// for the owner to see. The host's own computer is not, and it is refused although it
    /// holds the capability.
    #[tokio::test]
    async fn whoever_the_host_refuses_is_told_so_and_only_another_device_is_listed() {
        let ungranted: fn(TcpStream, VerifiedConnection) -> _ = AuthorizedConnection::fixture;
        let granted: fn(TcpStream, VerifiedConnection) -> _ = AuthorizedConnection::granted_fixture;
        let ends = |local: &str, remote: &str| VerifiedConnection {
            local_node: local.into(),
            remote_node: remote.into(),
        };
        for (peer, verified, is_listed) in [
            ("client-fixture", ungranted, true),
            ("host-fixture", granted, false),
        ] {
            let (client, host) = sockets().await;
            let host = verified(host, ends("host-fixture", peer));
            let Verdict::Refused(refused) = Verdict::for_role(host, Role::Host) else {
                panic!("{peer} was let in");
            };
            assert_eq!(refused.listed().is_some(), is_listed, "{peer}");
            let deadline = Instant::now() + DEADLINE;
            let viewer = request_verified(
                client,
                ends(peer, "host-fixture"),
                Operation::Desktop,
                Some("host-fixture"),
                None,
                deadline,
            );
            let (host_end, viewer_end) = tokio::join!(refuse(refused, None, deadline), viewer);
            assert_eq!(host_end, Error::NotPermitted, "{peer}");
            assert!(matches!(viewer_end, Err(Error::NotPermitted)), "{peer}");
        }
    }

    /// With no Tailscale to ask, nobody's identity can be verified.
    #[tokio::test]
    async fn a_peer_whose_identity_cannot_be_verified_is_told_nothing() {
        let (mut client, host) = sockets().await;
        let authority = Authority::unavailable_fixture();
        let deadline = Instant::now() + DEADLINE;
        let result = authenticate(host, &authority, instance('a'), None, deadline).await;
        assert!(matches!(result, Err(Error::DaemonUnavailable)));
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn client_rejects_mismatches_before_writing_desktop_request() {
        for (expected_node, expected_instance) in [
            ("other-fixture", instance('a')),
            ("host-fixture", instance('b')),
        ] {
            let (client, mut host) = sockets().await;
            write_packet(&mut host, &hello()).await.unwrap();
            let result = request_verified(
                client,
                client_identity(),
                Operation::Desktop,
                Some(expected_node),
                Some(&expected_instance),
                Instant::now() + DEADLINE,
            )
            .await;
            assert!(matches!(result, Err(Error::TargetMismatch)));
            match host.read(&mut [0]).await {
                Ok(0) => (),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => (),
                result => panic!("rejected client wrote desktop intent: {result:?}"),
            }
        }
    }

    #[tokio::test]
    async fn incompatible_or_incomplete_hello_never_writes_desktop_intent() {
        let mut invalid = Vec::new();
        for (field, value) in [
            ("version", serde_json::json!(1)),
            // A host of the session protocol before this one.
            ("version", serde_json::json!(3)),
            ("version", serde_json::json!(VERSION + 1)),
            ("host_instance", serde_json::json!("invalid")),
            ("host_node", serde_json::json!("other-fixture")),
            ("client_node", serde_json::json!("other-fixture")),
            ("session", serde_json::json!(vec![0; 32])),
        ] {
            let mut value_hello = hello();
            value_hello[field] = value;
            invalid.push(value_hello);
        }
        let mut missing = hello();
        missing.as_object_mut().unwrap().remove("host_instance");
        invalid.push(missing);
        for invalid_hello in invalid {
            let (client, mut host) = sockets().await;
            write_packet(&mut host, &invalid_hello).await.unwrap();
            let result = request_verified(
                client,
                client_identity(),
                Operation::Desktop,
                None,
                None,
                Instant::now() + DEADLINE,
            )
            .await;
            assert!(matches!(result, Err(Error::InvalidProtocol)));
            assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn host_rejects_mismatched_or_incomplete_requests_before_desktop_intent() {
        for (field, value) in [
            ("host_node", Some(serde_json::json!("other-fixture"))),
            ("host_instance", Some(serde_json::json!("b".repeat(64)))),
            ("host_instance", Some(serde_json::json!("invalid"))),
            ("host_instance", None),
            ("host_node", None),
            ("version", Some(serde_json::json!(1))),
            // A viewer of the session protocol before this one.
            ("version", Some(serde_json::json!(3))),
            ("version", Some(serde_json::json!(VERSION + 1))),
            ("session", Some(serde_json::json!(vec![0; 32]))),
            // A desktop request says what it asks of the session, in full or not at all.
            ("transport", None),
            ("features", None),
            ("transport", Some("udp".into())),
            ("transport", Some(serde_json::Value::Null)),
            ("features", Some("input".into())),
            ("features", Some(serde_json::json!(["Input"]))),
            ("features", Some(serde_json::json!(["input", ""]))),
            ("features", Some(serde_json::json!(["input", "input"]))),
            ("features", Some(serde_json::json!(["a".repeat(25)]))),
            (
                "features",
                Some((0..17).map(|name| format!("f-{name}")).collect()),
            ),
            // A status request that names a transport is no status request.
            ("operation", Some("status".into())),
            ("viewer_nonce", Some(serde_json::json!(vec![9; 31]))),
            ("viewer_nonce", Some("nonce".into())),
            // Over Tailscale a host that signs answers only a request it can sign for; only a
            // host with the LAN feature holds a key to sign with.
            #[cfg(feature = "experimental-lan")]
            ("viewer_nonce", None),
            ("unknown", Some(true.into())),
        ] {
            let (mut client, host) = sockets().await;
            let server = authenticate_verified_fixture(
                host,
                host_identity(),
                instance('a'),
                Instant::now() + DEADLINE,
            );
            let exchange = async {
                let AdmissionMessage::Hello { session, .. } =
                    read_packet(&mut client).await.unwrap()
                else {
                    panic!("expected hello");
                };
                let mut request = serde_json::json!({
                    "kind": "request", "version": VERSION, "session": session,
                    "operation": "desktop", "host_node": "host-fixture", "host_instance": "a".repeat(64),
                    "transport": "webrtc", "features": [], "viewer_nonce": vec![9; 32],
                });
                if let Some(value) = value.clone() {
                    request[field] = value;
                } else {
                    request.as_object_mut().unwrap().remove(field);
                }
                write_packet(&mut client, &request).await.unwrap();
                assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
            };
            let row = format!("{field}: {value:?}");
            let both = async { tokio::join!(server, exchange) };
            let (intent, ()) = tokio::time::timeout(Duration::from_secs(5), both)
                .await
                .unwrap_or_else(|_| panic!("the host went on after a request with {row}"));
            assert!(matches!(intent, Err(Error::InvalidProtocol)), "{row}");
        }
    }

    async fn observe_instance(live: HostInstance) -> HostObservation {
        let (client, host) = sockets().await;
        let server = async {
            let intent = authenticate_verified_fixture(
                host,
                host_identity(),
                live,
                Instant::now() + DEADLINE,
            )
            .await
            .unwrap();
            let AuthenticatedIntent::Status(request) = intent else {
                panic!("expected status intent");
            };
            request.status(snapshot()).await.unwrap();
        };
        let observer = async {
            let AdmissionResponse {
                identity,
                instance,
                session,
                message,
                ..
            } = request_verified(
                client,
                client_identity(),
                Operation::Status,
                Some("host-fixture"),
                None,
                Instant::now() + DEADLINE,
            )
            .await
            .unwrap();
            status_response(
                "127.0.0.1:49379".parse().unwrap(),
                identity,
                instance,
                session,
                message,
            )
            .unwrap()
        };
        let ((), observation) = tokio::join!(server, observer);
        observation
    }

    #[tokio::test]
    async fn repeated_status_keeps_host_instance_and_restart_rejects_stale_selection() {
        let first = observe_instance(instance('a')).await;
        let repeated = observe_instance(instance('a')).await;
        assert_eq!(first, repeated);
        let restarted = observe_instance(instance('b')).await;
        assert_eq!(first.host.node, restarted.host.node);
        assert_ne!(first.host.instance, restarted.host.instance);
        let (client, host) = sockets().await;
        let server = authenticate_verified_fixture(
            host,
            host_identity(),
            restarted.host.instance,
            Instant::now() + DEADLINE,
        );
        let selected = request_verified(
            client,
            client_identity(),
            Operation::Desktop,
            Some(&first.host.node),
            Some(&first.host.instance),
            Instant::now() + DEADLINE,
        );
        let (intent, result) = tokio::join!(server, selected);
        assert!(matches!(result, Err(Error::TargetMismatch)));
        assert!(matches!(intent, Err(Error::Io)));
    }

    #[tokio::test]
    async fn matching_bound_and_direct_desktop_requests_reach_explicit_acceptance() {
        let selected = HostIdentity {
            node: "host-fixture".into(),
            instance: instance('a'),
        };
        for expected in [None, Some(&selected)] {
            let (client, host) = sockets().await;
            let server = async {
                let intent = authenticate_verified_fixture(
                    host,
                    host_identity(),
                    instance('a'),
                    Instant::now() + DEADLINE,
                )
                .await
                .unwrap();
                let AuthenticatedIntent::Desktop(request) = intent else {
                    panic!("expected desktop intent");
                };
                accept(request).await.unwrap()
            };
            let request = request_verified(
                client,
                client_identity(),
                Operation::Desktop,
                expected.map(|host| host.node.as_str()),
                expected.map(|host| &host.instance),
                Instant::now() + DEADLINE,
            );
            let (mut session, response) = tokio::join!(server, request);
            let AdmissionResponse {
                session: challenge,
                message,
                ..
            } = response.unwrap();
            assert!(
                matches!(message, AdmissionMessage::Accepted { version: VERSION, session, .. } if session == challenge)
            );
            session.close().await.unwrap();
        }
    }

    #[test]
    fn remote_session_four_status_carries_availability_timing() {
        assert_eq!(
            serde_json::to_value(snapshot()).unwrap(),
            serde_json::json!({
                "listener": "listening", "screen_capture": "granted", "accessibility": "denied",
                "desktop": "unverified", "occupancy": "active",
                "availability":{"generation":0,"available_age_ms":null,"uncertainty_ms":0,"valid":false},
            })
        );
    }

    #[tokio::test]
    async fn status_preserves_orthogonal_observations_and_closes() {
        let (request, mut client) = pending(Operation::Status).await;
        let expected = snapshot();
        request.status(expected.clone()).await.unwrap();
        match read_packet(&mut client).await.unwrap() {
            AdmissionMessage::Status {
                version: VERSION,
                session,
                host_instance,
                snapshot,
                ..
            } if session == [7; 32] && host_instance == instance('a') => {
                assert_eq!(snapshot, expected);
            }
            _ => panic!("expected authenticated status response"),
        }
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn status_cannot_create_a_desktop_session_or_report_busy() {
        let (request, mut client) = pending(Operation::Status).await;
        assert!(matches!(accept(request).await, Err(Error::InvalidProtocol)));
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        let (request, _) = pending(Operation::Status).await;
        assert_eq!(request.busy().await, Err(Error::InvalidProtocol));
        let (request, _) = pending(Operation::Desktop).await;
        assert_eq!(
            request.status(snapshot()).await,
            Err(Error::InvalidProtocol)
        );
    }

    fn app(index: usize) -> HostApp {
        HostApp {
            id: format!("com.example.app{index}"),
            name: format!("App {index} {}", "n".repeat(40)),
            is_running: index.is_multiple_of(2),
        }
    }

    /// The host and the client of one apps request, the host answering with `answer`.
    async fn apps_exchange<F, Fut>(answer: F) -> Result<AppsAnswer, Error>
    where
        F: FnOnce(PendingRequest) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (host, _) = listener.accept().await.unwrap();
            let deadline = Instant::now() + DEADLINE;
            let intent =
                authenticate_verified_fixture(host, host_identity(), instance('a'), deadline);
            // Every host answers an apps request where it answers a status request.
            let AuthenticatedIntent::Status(request) = intent.await.unwrap() else {
                panic!("expected an apps request where a status request is")
            };
            assert!(request.is_apps());
            answer(request).await;
        });
        let deadline = Instant::now() + DEADLINE;
        let client = TcpStream::connect(address).await.unwrap();
        let prepared = prepare_verified_fixture(
            client,
            client_identity(),
            Some("host-fixture"),
            None,
            deadline,
        )
        .await
        .unwrap();
        let answer = apps_answer(prepared.request(Operation::Apps, deadline).await, false).await;
        server.await.unwrap();
        answer
    }

    /// A host lists the apps it can open to a peer it let in that asked for them: no more than
    /// [`MAX_APPS`], and an entry it cannot carry is left out. The list is longer than any
    /// other admission frame.
    #[tokio::test]
    async fn an_apps_request_is_answered_with_the_apps_a_host_can_open() {
        let mut offered = vec![
            HostApp {
                id: "com.example/../x".into(),
                ..app(0)
            },
            HostApp {
                name: "Bell\u{7}".into(),
                ..app(1)
            },
            HostApp {
                name: String::new(),
                ..app(2)
            },
        ];
        offered.extend((3..MAX_APPS + 10).map(app));
        let sent = offered.clone();
        let answer =
            apps_exchange(|request| async move { request.apps(sent, false).await.unwrap() });
        assert_eq!(
            answer.await,
            Ok(AppsAnswer::Listed {
                apps: offered[3..3 + MAX_APPS].to_vec(),
                has_more: true,
            })
        );
        // A list says the host has more where it left an entry out, and where the host knows
        // of more than it gave.
        for (offered, knows_more) in [(offered[..4].to_vec(), false), (vec![app(3)], true)] {
            let answer = apps_exchange(move |request| async move {
                request.apps(offered, knows_more).await.unwrap()
            });
            assert_eq!(
                answer.await,
                Ok(AppsAnswer::Listed {
                    apps: vec![app(3)],
                    has_more: true,
                })
            );
        }
    }

    /// A host that lists no apps answers an apps request as it answers a status request: one
    /// that is not a macOS development host says it cannot, and one from before the list reads
    /// no such request and closes. Both are read as a host that cannot list its apps, never as
    /// one that could not be reached. A list answers no other request.
    #[tokio::test]
    async fn a_host_that_lists_no_apps_is_read_as_one_that_cannot() {
        let told =
            apps_exchange(|request| async move { request.status(snapshot()).await.unwrap() });
        assert_eq!(told.await, Ok(AppsAnswer::Unsupported));
        let closed = apps_exchange(|request| async move { drop(request) });
        assert_eq!(closed.await, Ok(AppsAnswer::Unsupported));
        for operation in [Operation::Status, Operation::Desktop] {
            let (request, _) = pending(operation).await;
            assert_eq!(
                request.apps(vec![app(1)], false).await,
                Err(Error::InvalidProtocol)
            );
        }
    }

    /// A list that breaks the host's own rules is refused whole and never shown in part: a name
    /// that would drive the terminal it is printed in, an identifier that is none, one entry
    /// too many, or another session's list.
    #[test]
    fn a_list_outside_the_rules_is_refused_whole() {
        let listed = |apps: Vec<HostApp>, session| AdmissionMessage::Apps {
            version: VERSION,
            session,
            host_instance: instance('a'),
            apps,
            has_more: false,
            host_key: None,
            host_key_signature: None,
        };
        let read = |message| apps_response(&instance('a'), [7; 32], message);
        assert_eq!(
            read(listed(vec![app(1)], [7; 32])),
            Ok(AppsAnswer::Listed {
                apps: vec![app(1)],
                has_more: false
            })
        );
        let renamed = |name: &str| HostApp {
            name: name.into(),
            ..app(1)
        };
        for apps in [
            vec![renamed("\u{1b}[2J")],
            vec![renamed("Notes\u{202e}txt.exe")],
            vec![renamed("Notes\u{61c}txt")],
            vec![renamed("Two\u{2028}lines")],
            vec![renamed("Two\u{2029}paragraphs")],
            vec![HostApp {
                id: "a b".into(),
                ..app(1)
            }],
            (0..=MAX_APPS).map(app).collect(),
        ] {
            assert_eq!(read(listed(apps, [7; 32])), Err(Error::InvalidProtocol));
        }
        assert_eq!(
            read(listed(vec![app(1)], [8; 32])),
            Err(Error::InvalidProtocol)
        );
    }

    use crate::MAX_THUMBNAIL_BYTES;

    /// A picture as a host's encoder makes one, `size` bytes long: the JPEG start, then
    /// anything.
    fn jpeg(size: usize) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0];
        bytes.extend((4..size).map(|index| index as u8));
        bytes.truncate(size);
        bytes
    }

    /// The host and the client of one thumbnail request, the host answering with `answer`.
    async fn thumbnail_exchange<F, Fut>(answer: F) -> Result<ThumbnailAnswer, Error>
    where
        F: FnOnce(PendingRequest) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (host, _) = listener.accept().await.unwrap();
            let deadline = Instant::now() + DEADLINE;
            let intent =
                authenticate_verified_fixture(host, host_identity(), instance('a'), deadline);
            // Every host answers a thumbnail request where it answers a status request, so
            // none takes a session for it or answers it as busy.
            let AuthenticatedIntent::Status(request) = intent.await.unwrap() else {
                panic!("expected a thumbnail request where a status request is")
            };
            assert!(request.is_thumbnail());
            answer(request).await;
        });
        let deadline = Instant::now() + DEADLINE;
        let client = TcpStream::connect(address).await.unwrap();
        let prepared = prepare_verified_fixture(
            client,
            client_identity(),
            Some("host-fixture"),
            None,
            deadline,
        )
        .await
        .unwrap();
        let answer = prepared.thumbnail(deadline).await;
        server.await.unwrap();
        answer
    }

    /// A host sends the picture of its main display to a peer it let in that asked for it,
    /// and the peer reads back the very bytes, the largest picture included, which is longer
    /// than any other admission frame.
    #[tokio::test]
    async fn a_thumbnail_request_is_answered_with_the_hosts_picture_byte_for_byte() {
        for size in [3, 2048, MAX_THUMBNAIL_BYTES] {
            let picture = jpeg(size);
            let sent = picture.clone();
            let answer =
                thumbnail_exchange(|request| async move { request.thumbnail(sent).await.unwrap() });
            assert_eq!(
                answer.await,
                Ok(ThumbnailAnswer::Picture(picture)),
                "{size}"
            );
        }
    }

    /// A host that sends no picture answers a thumbnail request as it answers a status
    /// request, and one from before the picture reads no such request and closes. Both are
    /// read as a host that sends none, never as one that could not be reached. A picture
    /// answers no other request.
    #[tokio::test]
    async fn a_host_that_sends_no_picture_is_read_as_one_that_cannot() {
        let told =
            thumbnail_exchange(|request| async move { request.status(snapshot()).await.unwrap() });
        assert_eq!(told.await, Ok(ThumbnailAnswer::Unsupported));
        let closed = thumbnail_exchange(|request| async move { drop(request) });
        assert_eq!(closed.await, Ok(ThumbnailAnswer::Unsupported));
        for operation in [Operation::Status, Operation::Desktop, Operation::Apps] {
            let (request, _client) = pending(operation).await;
            assert_eq!(
                request.thumbnail(jpeg(16)).await,
                Err(Error::InvalidProtocol)
            );
        }
    }

    /// A picture outside the rules (none, one byte over the largest, or no JPEG) is neither
    /// sent by a host, which closes the connection with nothing said, nor read by a peer,
    /// which refuses the whole answer. Nor is a picture sent for another session or by
    /// another hosting instance.
    #[tokio::test]
    async fn a_picture_outside_the_rules_is_neither_sent_nor_read() {
        let mut png = jpeg(64);
        png[..4].copy_from_slice(b"\x89PNG");
        let outside = [vec![], jpeg(MAX_THUMBNAIL_BYTES + 1), png, vec![0xff, 0xd8]];
        for picture in &outside {
            let (request, mut client) = pending(Operation::Thumbnail).await;
            let sent = request.thumbnail(picture.clone()).await;
            assert_eq!(sent, Err(Error::InvalidProtocol), "{} bytes", picture.len());
            assert_eq!(
                client.read(&mut [0]).await.unwrap(),
                0,
                "something was sent"
            );
        }

        let sent = |jpeg: String, session, host_instance| AdmissionMessage::Thumbnail {
            version: VERSION,
            session,
            host_instance,
            jpeg,
            host_key: None,
            host_key_signature: None,
        };
        let read = |message| thumbnail_response(&instance('a'), [7; 32], message);
        let picture = jpeg(64);
        let encoded = STANDARD.encode(&picture);
        assert_eq!(
            read(sent(encoded.clone(), [7; 32], instance('a'))),
            Ok(ThumbnailAnswer::Picture(picture))
        );
        for picture in &outside {
            let message = sent(STANDARD.encode(picture), [7; 32], instance('a'));
            assert_eq!(
                read(message),
                Err(Error::InvalidProtocol),
                "{}",
                picture.len()
            );
        }
        for message in [
            sent("not base64!".into(), [7; 32], instance('a')),
            sent(encoded.clone(), [8; 32], instance('a')),
            sent(encoded, [7; 32], instance('b')),
        ] {
            assert_eq!(read(message), Err(Error::InvalidProtocol));
        }
    }

    use crate::maintenance::{tests::report, UpdateRefusal};

    fn node(name: &str) -> PeerIdentity {
        PeerIdentity::Tailscale(crate::NodeId::try_from(name.to_owned()).unwrap())
    }

    /// One maintenance request `ask` over Tailscale from `peer`, which holds the capability
    /// where `is_granted`, to a host that judges it and answers it as `respond` does. Gives
    /// what the host ended with and what the asking side heard.
    async fn maintenance_exchange<F, Fut>(
        peer: &str,
        is_granted: bool,
        ask: Ask,
        respond: F,
    ) -> (
        Result<(), Error>,
        Result<(HostInstance, [u8; 32], Heard), Error>,
    )
    where
        F: FnOnce(PendingRequest) -> Fut,
        Fut: std::future::Future<Output = Result<(), Error>>,
    {
        let ends = |local: &str, remote: &str| VerifiedConnection {
            local_node: local.into(),
            remote_node: remote.into(),
        };
        let (client, host) = sockets().await;
        let host = match is_granted {
            true => AuthorizedConnection::granted_fixture(host, ends("host-fixture", peer)),
            false => AuthorizedConnection::fixture(host, ends("host-fixture", peer)),
        };
        let verdict = Verdict::for_role(host, Role::Host);
        let deadline = Instant::now() + DEADLINE;
        let hosting = async {
            match answer(verdict, instance('a'), None, deadline).await? {
                // Every host is asked for maintenance where it is asked for its status.
                AuthenticatedIntent::Status(request) => respond(request).await,
                AuthenticatedIntent::Desktop(_) => panic!("maintenance came as a desktop"),
            }
        };
        let asking = async {
            let client = AuthorizedConnection::fixture(client, ends(peer, "host-fixture"));
            let greeted = Greeted::ForMaintenance;
            let expected = node("host-fixture");
            let prepared =
                prepare_verified_as(client, Some(&expected), None, deadline, greeted).await?;
            prepared.maintenance(ask, deadline).await
        };
        tokio::join!(hosting, asking)
    }

    fn build_of(
        heard: Result<(HostInstance, [u8; 32], Heard), Error>,
    ) -> Result<BuildAnswer, Error> {
        let (instance, session, heard) = heard?;
        maintenance::build_answer(&instance, session, heard)
    }

    fn update_of(
        heard: Result<(HostInstance, [u8; 32], Heard), Error>,
    ) -> Result<UpdateAnswer, Error> {
        let (instance, session, heard) = heard?;
        maintenance::update_answer(&instance, session, heard)
    }

    /// A maintenance request is admitted exactly as a desktop session is. A device the host
    /// refuses, its own computer among them, is told so in place of the hello and nothing is
    /// read of it. Only a peer that holds the capability is asked what it wants, and hears
    /// which build the host runs.
    #[tokio::test]
    async fn only_a_peer_the_host_lets_in_is_told_its_build() {
        for (peer, is_granted) in [
            ("client-fixture", false),
            ("host-fixture", true),
            ("client-fixture", true),
        ] {
            let case = format!("{peer}, granted: {is_granted}");
            let (hosted, heard) =
                maintenance_exchange(peer, is_granted, Ask::Build, |request| async move {
                    assert_eq!(request.maintenance(), Some(Ask::Build));
                    request.build(report()).await
                })
                .await;
            if peer == "client-fixture" && is_granted {
                assert_eq!(hosted, Ok(()), "{case}");
                assert_eq!(
                    build_of(heard),
                    Ok(BuildAnswer::Reported(Box::new(report()))),
                    "{case}"
                );
            } else {
                assert_eq!(hosted, Err(Error::NotPermitted), "{case}");
                assert!(matches!(heard, Err(Error::NotPermitted)), "{case}");
            }
        }
    }

    /// A host answers an update request with what its hand-over said. A host whose hosting
    /// mode has no maintenance answers it as a status request and says so, and a host from
    /// before the exchange reads no such request and closes: both are read as a host that
    /// does not answer it, never as one that refused or could not be reached.
    #[tokio::test]
    async fn an_update_request_is_answered_with_the_hosts_hand_over_or_as_unsupported() {
        let peer = "client-fixture";
        let refusal = UpdateAnswer::Refused(UpdateRefusal::Elevated);
        for told in [UpdateAnswer::Started, UpdateAnswer::UpToDate, refusal] {
            let (hosted, heard) =
                maintenance_exchange(peer, true, Ask::Update, |request| request.update(told)).await;
            assert_eq!(hosted, Ok(()), "{told:?}");
            assert_eq!(update_of(heard), Ok(told), "{told:?}");
        }
        for ask in [Ask::Build, Ask::Update] {
            let (hosted, heard) =
                maintenance_exchange(peer, true, ask, |request| request.status(snapshot())).await;
            assert_eq!(hosted, Ok(()), "{ask:?}");
            let unsupported = match ask {
                Ask::Build => build_of(heard).map(|answer| answer == BuildAnswer::Unsupported),
                Ask::Update => update_of(heard).map(|answer| answer == UpdateAnswer::Unsupported),
            };
            assert_eq!(unsupported, Ok(true), "{ask:?}");
            let closed = maintenance_exchange(peer, true, ask, |request| async move {
                drop(request);
                Ok(())
            });
            let (_, heard) = closed.await;
            assert!(matches!(heard, Ok((_, _, Heard::Closed))), "{ask:?}");
        }
    }

    /// A maintenance request is answered only as what it asks, and nothing else it might be
    /// taken for answers it.
    #[tokio::test]
    async fn each_request_is_answered_only_as_what_it_asks() {
        let (build, _client) = pending_with(Operation::Status, Some(Ask::Build)).await;
        assert_eq!(
            build.update(UpdateAnswer::Started).await,
            Err(Error::InvalidProtocol)
        );
        let (update, _client) = pending_with(Operation::Status, Some(Ask::Update)).await;
        assert_eq!(update.build(report()).await, Err(Error::InvalidProtocol));
        let (update, _client) = pending_with(Operation::Status, Some(Ask::Update)).await;
        assert_eq!(
            update.apps(vec![], false).await,
            Err(Error::InvalidProtocol)
        );
        let (update, _client) = pending_with(Operation::Status, Some(Ask::Update)).await;
        assert!(matches!(accept(update).await, Err(Error::InvalidProtocol)));
        let (update, _client) = pending_with(Operation::Status, Some(Ask::Update)).await;
        assert_eq!(update.busy().await, Err(Error::InvalidProtocol));
        for operation in [Operation::Status, Operation::Desktop, Operation::Apps] {
            let (request, _client) = pending(operation).await;
            assert_eq!(request.maintenance(), None);
            assert_eq!(request.build(report()).await, Err(Error::InvalidProtocol));
            let (request, _client) = pending(operation).await;
            let answer = request.update(UpdateAnswer::Started).await;
            assert_eq!(answer, Err(Error::InvalidProtocol));
        }
        // A host sends no report it would refuse to read.
        let (build, _client) = pending_with(Operation::Status, Some(Ask::Build)).await;
        let broken = maintenance::BuildReport {
            channel: "dev\u{1b}".into(),
            ..report()
        };
        assert_eq!(build.build(broken).await, Err(Error::InvalidProtocol));
    }

    /// The exchange is frozen, so a host of a later session protocol, whose hello this side
    /// cannot read as one of its own, is still asked and its answer read. Every other request
    /// still reads that hello strictly and goes no further.
    #[tokio::test]
    async fn a_host_of_a_later_protocol_is_asked_for_maintenance_and_nothing_else() {
        let mut later = hello();
        later["version"] = serde_json::json!(9);
        later["host_features"] = serde_json::json!(["x"]);
        let (client, mut host) = sockets().await;
        write_packet(&mut host, &later).await.unwrap();
        let strict = request_verified(
            client,
            client_identity(),
            Operation::Status,
            Some("host-fixture"),
            None,
            Instant::now() + DEADLINE,
        );
        assert!(matches!(strict.await, Err(Error::InvalidProtocol)));

        let (client, mut host) = sockets().await;
        let hosting = async {
            write_packet(&mut host, &later).await.unwrap();
            let asked: serde_json::Value = read_packet(&mut host).await.unwrap();
            let mut build = serde_json::json!({
                "kind": "build", "version": 9, "session": vec![7; 32],
                "host_instance": "a".repeat(64), "build": serde_json::to_value(report()).unwrap(),
                "signed": "later",
            });
            build["build"]["features"] = serde_json::json!(["x"]);
            write_packet(&mut host, &build).await.unwrap();
            asked
        };
        let asking = async {
            let deadline = Instant::now() + DEADLINE;
            let client = AuthorizedConnection::fixture(client, client_identity());
            let greeted = Greeted::ForMaintenance;
            let prepared = prepare_verified_as(client, None, None, deadline, greeted).await?;
            build_of(prepared.maintenance(Ask::Build, deadline).await)
        };
        let (asked, heard) = tokio::join!(hosting, asking);
        assert_eq!(heard, Ok(BuildAnswer::Reported(Box::new(report()))));
        let request = serde_json::json!({
            "kind": "maintenance", "version": VERSION, "session": vec![7; 32],
            "host_node": "host-fixture", "host_instance": "a".repeat(64), "ask": "build",
        });
        assert_eq!(asked, request);
    }

    /// A host reads the maintenance request of a computer of any later protocol, and every
    /// other request strictly as before.
    #[tokio::test]
    async fn a_host_reads_the_maintenance_request_of_a_later_computer() {
        for (version, ask) in [(VERSION + 5, "update"), (VERSION, "build")] {
            let (mut client, host) = sockets().await;
            let deadline = Instant::now() + DEADLINE;
            let host = AuthorizedConnection::granted_fixture(host, host_identity());
            let hosting = authenticate_verified(host, instance('a'), deadline);
            let asking = async {
                let hello: serde_json::Value = read_packet(&mut client).await.unwrap();
                let request = serde_json::json!({
                    "kind": "maintenance", "version": version, "session": hello["session"],
                    "host_node": "host-fixture", "host_instance": "a".repeat(64), "ask": ask,
                });
                write_packet(&mut client, &request).await.unwrap();
                client
            };
            let (intent, _client) = tokio::join!(hosting, asking);
            let Ok(AuthenticatedIntent::Status(request)) = intent else {
                panic!("no maintenance request of version {version}");
            };
            let expected = if ask == "build" {
                Ask::Build
            } else {
                Ask::Update
            };
            assert_eq!(request.maintenance(), Some(expected));
        }
        for (field, value) in [
            ("session", serde_json::json!(vec![8; 32])),
            ("host_instance", serde_json::json!("b".repeat(64))),
            ("host_node", serde_json::json!("other-fixture")),
            ("ask", serde_json::json!("logs")),
            ("reason", serde_json::json!("none")),
        ] {
            let (mut client, host) = sockets().await;
            let deadline = Instant::now() + DEADLINE;
            let host = AuthorizedConnection::granted_fixture(host, host_identity());
            let hosting = authenticate_verified(host, instance('a'), deadline);
            let asking = async {
                let hello: serde_json::Value = read_packet(&mut client).await.unwrap();
                let mut request = serde_json::json!({
                    "kind": "maintenance", "version": VERSION, "session": hello["session"],
                    "host_node": "host-fixture", "host_instance": "a".repeat(64), "ask": "build",
                });
                request[field] = value;
                write_packet(&mut client, &request).await.unwrap();
                client
            };
            let (intent, _client) = tokio::join!(hosting, asking);
            assert!(matches!(intent, Err(Error::InvalidProtocol)), "{field}");
        }
    }

    #[tokio::test]
    async fn desktop_receives_explicit_acceptance_or_busy() {
        let (request, mut client) = pending(Operation::Desktop).await;
        let requested_peer = request.peer_identity().clone();
        let mut session = accept(request).await.unwrap();
        assert_eq!(&requested_peer, session.peer_identity());
        assert!(matches!(read_packet(&mut client).await.unwrap(),
            AdmissionMessage::Accepted { version: VERSION, session: received, .. } if received == [7; 32]));
        session.close().await.unwrap();
        let (request, mut client) = pending(Operation::Desktop).await;
        assert_eq!(request.peer_identity(), &requested_peer);
        request.busy().await.unwrap();
        assert!(matches!(read_packet(&mut client).await.unwrap(),
            AdmissionMessage::Busy { version: VERSION, session: received, .. } if received == [7; 32]));
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn expired_request_cannot_start_a_session() {
        let (mut request, mut client) = pending(Operation::Desktop).await;
        request.deadline = Instant::now();
        assert!(matches!(
            accept(request).await,
            Err(Error::HandshakeTimeout)
        ));
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn observed_targets_reject_non_tailnet_addresses_and_custom_ports() {
        for target in [
            "192.0.2.1:49379".parse().unwrap(),
            SocketAddr::from(([100, 63, 0, 1], PUBLIC_PORT)),
            SocketAddr::from(([100, 128, 0, 1], PUBLIC_PORT)),
            SocketAddr::from(([100, 64, 0, 1], PUBLIC_PORT + 1)),
            "[::1]:49379".parse().unwrap(),
        ] {
            assert!(matches!(
                Session::connect_desktop(DesktopTarget::Observed {
                    address: target,
                    host: HostIdentity {
                        node: "host-fixture".into(),
                        instance: instance('a')
                    },
                })
                .await,
                Err(Error::Unauthorized)
            ));
        }
    }

    #[tokio::test]
    async fn oversized_admission_packet_is_rejected_before_reading_body() {
        let (mut request, mut client) = pending(Operation::Status).await;
        client.write_u32(MAX_PACKET as u32 + 1).await.unwrap();
        assert!(matches!(
            read_packet::<AdmissionMessage>(&mut request.stream).await,
            Err(Error::LimitExceeded)
        ));
    }
    #[tokio::test]
    async fn all_listener_families_share_one_admission_capacity_and_source_limit() {
        let mut admissions = Admissions::default();
        for peer in [
            "192.0.2.1",
            "192.0.2.1",
            "2001:db8::1",
            "192.0.2.2",
            "2001:db8::2",
            "192.0.2.3",
            "2001:db8::3",
        ] {
            admissions.spawn(peer.parse().unwrap(), std::future::pending());
        }
        assert_eq!(admissions.tasks.len(), CAPACITY);
        assert_eq!(admissions.sources.len(), CAPACITY);
        assert!(admissions.sources.values().any(|ip| ip.is_ipv4()));
        assert!(admissions.sources.values().any(|ip| ip.is_ipv6()));
        admissions.tasks.abort_all();
        while admissions.tasks.join_next().await.is_some() {}
    }

    #[tokio::test]
    async fn transport_failure_falls_back_before_exactly_one_desktop_intent() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("[::1]:0").await.unwrap();
        let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addresses = [
            first.local_addr().unwrap(),
            second.local_addr().unwrap(),
            unused.local_addr().unwrap(),
        ];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let intents = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_intents = intents.clone();
        let server = tokio::spawn(async move {
            let (mut failed, _) = first.accept().await.unwrap();
            failed.shutdown().await.unwrap();
            drop(failed);
            let (mut host, _) = second.accept().await.unwrap();
            write_packet(&mut host, &hello()).await.unwrap();
            assert!(matches!(
                read_packet(&mut host).await.unwrap(),
                AdmissionMessage::Request {
                    operation: Operation::Desktop,
                    ..
                }
            ));
            server_intents.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Closing after the request models an uncertain acknowledgement.
            host.shutdown().await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(30), unused.accept())
                    .await
                    .is_err()
            );
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let prepared = prepare_candidates(&addresses, deadline, |address, deadline| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                let stream = TcpStream::connect(address).await.map_err(|_| Error::Io)?;
                prepare_verified_fixture(
                    stream,
                    client_identity(),
                    Some("host-fixture"),
                    None,
                    deadline,
                )
                .await
            }
        })
        .await
        .unwrap();
        assert_eq!(prepared.stream.peer_addr().unwrap(), addresses[1]);
        assert!(matches!(
            prepared.request(Operation::Desktop, deadline).await,
            Err(Error::Io)
        ));
        server.await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(intents.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn identity_and_protocol_errors_never_try_another_endpoint() {
        for error in [
            Error::Unauthorized,
            Error::InvalidProtocol,
            Error::LimitExceeded,
            Error::IdentityTimeout,
            Error::DaemonUnavailable,
        ] {
            let mut attempts = 0;
            let result = prepare_candidates(
                &["127.0.0.1:1".parse().unwrap(), "[::1]:1".parse().unwrap()],
                Instant::now() + DEADLINE,
                |_, _| {
                    attempts += 1;
                    std::future::ready(Err(error))
                },
            )
            .await;
            assert!(matches!(result, Err(actual) if actual == error));
            assert_eq!(attempts, 1);
        }
    }

    #[tokio::test]
    async fn a_refusal_tries_the_next_address_and_is_what_is_reported() {
        use Error::*;
        let addresses: [SocketAddr; 3] = [
            "127.0.0.1:1".parse().unwrap(),
            "[::1]:1".parse().unwrap(),
            "127.0.0.1:2".parse().unwrap(),
        ];
        for (answers, expected) in [
            (
                &[NotPermitted, NotPermitted, NotPermitted][..],
                NotPermitted,
            ),
            (&[NotPermitted, Io, ConnectionTimeout], NotPermitted),
            (&[HandshakeTimeout, NotPermitted, Io], NotPermitted),
            // An answer that ends the attempt still does, as itself.
            (&[NotPermitted, Unauthorized], Unauthorized),
            // An address where the host did not prove to be the one pinned may be another
            // program's, so the next is tried, and only the host's refusal says more.
            (&[NotPermitted, TargetMismatch, Io], NotPermitted),
            (&[TargetMismatch, Io, ConnectionTimeout], TargetMismatch),
            (&[TargetMismatch, NotPermitted, Io], NotPermitted),
            // An address that took the connection and did not answer in time says more of
            // the host than one that refused it or where nothing answered, in either order,
            // and less than a pinned key the host did not prove or the host's refusal.
            (&[HandshakeTimeout, Io, ConnectionTimeout], HandshakeTimeout),
            (&[Io, ConnectionTimeout, HandshakeTimeout], HandshakeTimeout),
            (&[HandshakeTimeout, TargetMismatch, Io], TargetMismatch),
            (&[TargetMismatch, HandshakeTimeout, Io], TargetMismatch),
            (&[HandshakeTimeout, Io, NotPermitted], NotPermitted),
        ] {
            let mut attempts = 0;
            let result = prepare_candidates(&addresses, Instant::now() + DEADLINE, |_, _| {
                attempts += 1;
                std::future::ready(Err(answers[attempts - 1]))
            })
            .await;
            assert!(
                matches!(result, Err(actual) if actual == expected),
                "{answers:?}"
            );
            assert_eq!(attempts, answers.len(), "{answers:?}");
        }
    }

    #[tokio::test]
    async fn a_host_that_refuses_at_one_address_is_joined_at_the_next_that_admits() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("[::1]:0").await.unwrap();
        let addresses = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        let server = tokio::spawn(async move {
            let (mut refusing, _) = first.accept().await.unwrap();
            write_packet(&mut refusing, &refused()).await.unwrap();
            let (mut admitting, _) = second.accept().await.unwrap();
            write_packet(&mut admitting, &hello()).await.unwrap();
            admitting
        });
        let deadline = Instant::now() + DEADLINE;
        let prepared = prepare_candidates(&addresses, deadline, |address, deadline| async move {
            let stream = TcpStream::connect(address).await.map_err(|_| Error::Io)?;
            prepare_verified_fixture(
                stream,
                client_identity(),
                Some("host-fixture"),
                None,
                deadline,
            )
            .await
        })
        .await;
        let Ok(prepared) = prepared else {
            panic!("the address that admits was not joined");
        };
        assert_eq!(prepared.stream.peer_addr().unwrap(), addresses[1]);
        drop(server.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_uses_one_total_preparation_deadline() {
        let started = Instant::now();
        let mut attempts = 0;
        let result = prepare_candidates(
            &["127.0.0.1:1".parse().unwrap(), "[::1]:1".parse().unwrap()],
            started + Duration::from_secs(5),
            |_, deadline| {
                attempts += 1;
                async move {
                    timeout_at(deadline, std::future::pending::<()>())
                        .await
                        .map_err(|_| Error::HandshakeTimeout)?;
                    unreachable!()
                }
            },
        )
        .await;
        assert!(matches!(result, Err(Error::HandshakeTimeout)));
        assert_eq!(attempts, 2);
        assert_eq!(Instant::now() - started, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn status_fallback_reports_the_endpoint_that_answered() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let addresses = ["127.0.0.1:1".parse().unwrap(), address];
        let server = tokio::spawn(async move {
            let (host, _) = listener.accept().await.unwrap();
            let AuthenticatedIntent::Status(request) = authenticate_verified_fixture(
                host,
                host_identity(),
                instance('a'),
                Instant::now() + DEADLINE,
            )
            .await
            .unwrap() else {
                panic!("expected status")
            };
            request.status(snapshot()).await.unwrap();
        });
        let mut attempt = 0;
        let deadline = Instant::now() + DEADLINE;
        let prepared = prepare_candidates(&addresses, deadline, |address, deadline| {
            attempt += 1;
            let unavailable = attempt == 1;
            async move {
                if unavailable {
                    return Err(Error::ConnectionTimeout);
                }
                prepare_verified_fixture(
                    TcpStream::connect(address).await.unwrap(),
                    client_identity(),
                    Some("host-fixture"),
                    None,
                    deadline,
                )
                .await
            }
        })
        .await
        .unwrap();
        let AdmissionResponse {
            stream,
            identity,
            instance,
            session,
            message,
            ..
        } = prepared.request(Operation::Status, deadline).await.unwrap();
        let observation = status_response(
            stream.peer_addr().unwrap(),
            identity,
            instance,
            session,
            message,
        )
        .unwrap();
        assert_eq!(observation.address, address);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stalled_ipv4_hello_falls_back_to_ipv6_status_within_list_budget() {
        let ipv4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ipv6 = TcpListener::bind("[::1]:0").await.unwrap();
        let addresses = [ipv4.local_addr().unwrap(), ipv6.local_addr().unwrap()];
        let server = tokio::spawn(async move {
            let (mut stalled, _) = ipv4.accept().await.unwrap();
            let (host, _) = ipv6.accept().await.unwrap();
            let AuthenticatedIntent::Status(request) = authenticate_verified_fixture(
                host,
                host_identity(),
                instance('a'),
                Instant::now() + STATUS_DEADLINE,
            )
            .await
            .unwrap() else {
                panic!("expected status")
            };
            request.status(snapshot()).await.unwrap();
            assert_eq!(stalled.read(&mut [0]).await.unwrap(), 0);
        });
        let started = Instant::now();
        let deadline = started + STATUS_DEADLINE;
        let prepared = prepare_candidates(&addresses, deadline, |address, deadline| async move {
            let stream = timeout_at(deadline, TcpStream::connect(address))
                .await
                .map_err(|_| Error::ConnectionTimeout)?
                .map_err(|_| Error::Io)?;
            prepare_verified_fixture(
                stream,
                client_identity(),
                Some("host-fixture"),
                None,
                deadline,
            )
            .await
        })
        .await
        .unwrap();
        let AdmissionResponse {
            stream,
            identity,
            instance,
            session,
            message,
            ..
        } = prepared.request(Operation::Status, deadline).await.unwrap();
        let observation = status_response(
            stream.peer_addr().unwrap(),
            identity,
            instance,
            session,
            message,
        )
        .unwrap();
        assert_eq!(observation.address, addresses[1]);
        assert!(started.elapsed() < Duration::from_secs(5));
        server.await.unwrap();
    }

    /// One address of `request` made at the real connect, judged as a host fixture.
    async fn admitted_at(
        request: Request,
        address: SocketAddr,
        deadline: Instant,
    ) -> Result<PreparedAdmission, Missed> {
        let stream = connect_candidate(address, deadline, request).await?;
        let fixture = client_identity();
        Ok(prepare_verified_fixture(stream, fixture, Some("host-fixture"), None, deadline).await?)
    }

    /// Only a list's check stops Windows sending a SYN again, to be quick: before a join and
    /// for a desktop one lost SYN must not fail the join, so the system's own retransmission is
    /// kept. A refusal shows which connect was made, as Windows sends a refused SYN again for
    /// about two seconds unless it is told not to.
    #[cfg(windows)]
    #[tokio::test]
    async fn only_a_list_connects_without_the_systems_syn_retransmission() {
        for (request, is_quick) in [
            (Request::Status(StatusCheck::Listing), true),
            (Request::Status(StatusCheck::BeforeJoin), false),
            (Request::Desktop, false),
        ] {
            // The listener ends with the statement, so nothing listens at its port.
            let closed = TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap()
                .local_addr()
                .unwrap();
            let started = Instant::now();
            let result = connect_candidate(closed, started + request.deadline(), request).await;
            let elapsed = started.elapsed();
            assert!(result.is_err(), "{request:?}");
            assert_eq!(
                elapsed < Duration::from_secs(1),
                is_quick,
                "{request:?}: {elapsed:?}"
            );
        }
    }

    /// One address's scripted answer, after a delay; `None` never answers before its deadline.
    async fn scripted(
        answer: Option<(Duration, Missed)>,
        deadline: Instant,
    ) -> Result<PreparedAdmission, Missed> {
        match answer {
            Some((after, missed)) => {
                tokio::time::sleep(after).await;
                Err(missed)
            }
            None => {
                let _ = timeout_at(deadline, std::future::pending::<()>()).await;
                Err(Missed::Failed(Error::ConnectionTimeout))
            }
        }
    }

    /// The address that admits is joined at once, not after a silent one has had its share.
    #[tokio::test]
    async fn a_status_check_asks_every_address_at_once() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let addresses = [
            "127.0.0.1:1".parse().unwrap(),
            listener.local_addr().unwrap(),
        ];
        let server = tokio::spawn(async move {
            let (mut host, _) = listener.accept().await.unwrap();
            write_packet(&mut host, &hello()).await.unwrap();
            host
        });
        let started = Instant::now();
        let request = Request::Status(StatusCheck::BeforeJoin);
        let prepared = prepare_for(
            request,
            &addresses,
            started + STATUS_DEADLINE,
            |address, deadline| async move {
                if address.is_ipv4() {
                    return scripted(None, deadline).await;
                }
                admitted_at(request, address, deadline).await
            },
        )
        .await;
        assert!(prepared.is_ok());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        drop(server.await.unwrap());
    }

    /// A check before a join waits for every address, so a host that serves only at IPv6 is
    /// found there although nothing listens at its IPv4 address.
    #[tokio::test]
    async fn a_check_before_a_join_takes_the_ipv6_admission_where_ipv4_refuses() {
        // The listener ends with the statement, so nothing listens at its port.
        let closed = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let ipv6 = TcpListener::bind("[::1]:0").await.unwrap();
        let addresses = [closed, ipv6.local_addr().unwrap()];
        let server = tokio::spawn(async move {
            let (mut host, _) = ipv6.accept().await.unwrap();
            // The refusal at IPv4 comes first.
            tokio::time::sleep(Duration::from_millis(50)).await;
            write_packet(&mut host, &hello()).await.unwrap();
            host
        });
        let request = Request::Status(StatusCheck::BeforeJoin);
        let deadline = Instant::now() + STATUS_DEADLINE;
        let admitted = |address, deadline| admitted_at(request, address, deadline);
        let prepared = prepare_for(request, &addresses, deadline, admitted).await;
        let Ok(prepared) = prepared else {
            panic!("the IPv6 admission was not taken: {:?}", prepared.err());
        };
        assert_eq!(prepared.stream.peer_addr().unwrap(), addresses[1]);
        drop(server.await.unwrap());
    }

    /// Where both addresses admit, the check observes IPv4, which a join then uses, also when
    /// IPv6 answered a little sooner.
    #[tokio::test]
    async fn a_status_check_that_both_addresses_admit_observes_ipv4() {
        for check in [StatusCheck::Listing, StatusCheck::BeforeJoin] {
            let ipv4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ipv6 = TcpListener::bind("[::1]:0").await.unwrap();
            let addresses = [ipv4.local_addr().unwrap(), ipv6.local_addr().unwrap()];
            let server = tokio::spawn(async move {
                let (mut sooner, _) = ipv6.accept().await.unwrap();
                write_packet(&mut sooner, &hello()).await.unwrap();
                let (mut later, _) = ipv4.accept().await.unwrap();
                // Far inside the quarter second the check waits for IPv4, so that a loaded
                // machine still answers within it. The admissions run on real sockets, which a
                // paused clock would jump past.
                tokio::time::sleep(Duration::from_millis(20)).await;
                write_packet(&mut later, &hello()).await.unwrap();
                (sooner, later)
            });
            let deadline = Instant::now() + STATUS_DEADLINE;
            let request = Request::Status(check);
            let admitted = |address, deadline| admitted_at(request, address, deadline);
            let prepared = prepare_for(request, &addresses, deadline, admitted)
                .await
                .unwrap();
            assert_eq!(
                prepared.stream.peer_addr().unwrap(),
                addresses[0],
                "{check:?}"
            );
            drop(server.await.unwrap());
        }
    }

    /// For a list, nothing listening at a device's IPv4 address is its answer; a refused IPv6
    /// address may be one its host has yet to bind, so the other addresses are still waited
    /// for. Before a join every address is waited for.
    #[tokio::test(start_paused = true)]
    async fn what_a_status_check_of_two_addresses_ends_with() {
        use Error::*;
        use Missed::*;
        use StatusCheck::*;
        let (now, soon) = (Duration::ZERO, Duration::from_millis(10));
        let silent = None;
        for (check, ipv4, ipv6, expected, after) in [
            (Listing, Some((now, NothingListening)), silent, Io, now),
            (
                BeforeJoin,
                Some((now, NothingListening)),
                silent,
                ConnectionTimeout,
                STATUS_DEADLINE,
            ),
            (
                Listing,
                Some((now, NothingListening)),
                Some((soon, Failed(NotPermitted))),
                Io,
                now,
            ),
            (
                BeforeJoin,
                Some((now, NothingListening)),
                Some((soon, Failed(NotPermitted))),
                NotPermitted,
                soon,
            ),
            (
                Listing,
                silent,
                Some((now, Failed(Unauthorized))),
                Unauthorized,
                now,
            ),
            (
                Listing,
                silent,
                Some((now, NothingListening)),
                ConnectionTimeout,
                STATUS_DEADLINE,
            ),
            (
                Listing,
                Some((now, Failed(NotPermitted))),
                silent,
                NotPermitted,
                STATUS_DEADLINE,
            ),
            (
                Listing,
                Some((soon, NothingListening)),
                Some((now, Failed(NotPermitted))),
                NotPermitted,
                soon,
            ),
            (Listing, silent, silent, ConnectionTimeout, STATUS_DEADLINE),
            // An address that took the connection and did not answer in time is not hidden by
            // one that refused it later, also where an IPv4 refusal ends a listing.
            (
                BeforeJoin,
                Some((now, Failed(HandshakeTimeout))),
                Some((soon, NothingListening)),
                HandshakeTimeout,
                soon,
            ),
            (
                Listing,
                Some((soon, NothingListening)),
                Some((now, Failed(HandshakeTimeout))),
                HandshakeTimeout,
                soon,
            ),
        ] {
            let addresses = ["127.0.0.1:1".parse().unwrap(), "[::1]:1".parse().unwrap()];
            let started = Instant::now();
            let result = prepare_for(
                Request::Status(check),
                &addresses,
                started + STATUS_DEADLINE,
                |address: SocketAddr, deadline| {
                    scripted(if address.is_ipv4() { ipv4 } else { ipv6 }, deadline)
                },
            )
            .await;
            let case = format!("{check:?} {ipv4:?} {ipv6:?}");
            assert!(
                matches!(result, Err(actual) if actual == expected),
                "{case}"
            );
            assert_eq!(started.elapsed(), after, "{case}");
        }
    }

    /// A desktop request tries one address after another, and goes on from one where nothing
    /// listens to the next, reporting it as `Io`; a status check asks them all at once.
    #[tokio::test(start_paused = true)]
    async fn a_desktop_request_tries_its_addresses_in_turn_and_a_status_check_at_once() {
        let at_once = [Duration::ZERO; 2];
        let refused = Some((Duration::ZERO, Missed::NothingListening));
        let before_join = Request::Status(StatusCheck::BeforeJoin);
        for (request, ipv4, starts, expected) in [
            (
                Request::Desktop,
                None,
                [Duration::ZERO, DEADLINE / 2],
                Error::Io,
            ),
            (Request::Desktop, refused, at_once, Error::Io),
            (before_join, None, at_once, Error::ConnectionTimeout),
        ] {
            let addresses = ["127.0.0.1:1".parse().unwrap(), "[::1]:1".parse().unwrap()];
            let started = Instant::now();
            let mut asked = Vec::new();
            let result = prepare_for(
                request,
                &addresses,
                started + request.deadline(),
                |address: SocketAddr, deadline| {
                    asked.push(started.elapsed());
                    scripted(if address.is_ipv4() { ipv4 } else { refused }, deadline)
                },
            )
            .await;
            let case = format!("{request:?} {ipv4:?}");
            assert!(
                matches!(result, Err(actual) if actual == expected),
                "{case}"
            );
            assert_eq!(asked, starts, "{case}");
        }
    }
    #[tokio::test]
    async fn cancelled_admission_polls_retain_in_progress_authentication() {
        let sockets = crate::listeners::Listeners::bind(
            vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()],
            0,
        )
        .unwrap();
        let authority = Authority::unavailable_fixture();
        let live = instance('a');
        let mut admissions = Admissions::default();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        admissions.spawn("192.0.2.1".parse().unwrap(), async move {
            receiver.await.unwrap()
        });
        for _ in 0..8 {
            assert!(tokio::time::timeout(
                Duration::from_millis(1),
                admissions.next(&sockets, &authority, &live, None)
            )
            .await
            .is_err());
            assert_eq!(admissions.tasks.len(), 1);
            assert_eq!(admissions.sources.len(), 1);
        }
        let (request, _peer) = pending(Operation::Status).await;
        assert!(sender
            .send(Ok(AuthenticatedIntent::Status(request)))
            .is_ok());
        assert!(matches!(
            admissions.next(&sockets, &authority, &live, None).await,
            Ok(AuthenticatedIntent::Status(_))
        ));
        assert!(admissions.tasks.is_empty());
        assert!(admissions.sources.is_empty());
    }
    /// A local Tailscale that answers nothing and counts every question it is asked.
    #[derive(Default)]
    struct Questions(std::sync::atomic::AtomicUsize);

    impl crate::LocalTailscale for Questions {
        fn status(&self, _: crate::Peers) -> crate::Asked<'_, crate::Answer> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(crate::NoAnswer::DaemonUnavailable) })
        }
        fn whois(&self, _: crate::Proto, _: crate::Subject) -> crate::Asked<'_, crate::Answer> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(crate::NoAnswer::DaemonUnavailable) })
        }
        fn changes(&self) -> crate::Changes {
            crate::Changes::none()
        }
    }

    /// Turns of the runtime, each of which also takes in what the system said of every
    /// socket: enough for a listener with a connection queued to be accepted. Counted, so
    /// that nothing depends on how fast this computer is.
    async fn turns(count: usize) {
        for _ in 0..count {
            tokio::task::yield_now().await;
        }
    }

    /// A connection from an address outside Tailscale's ranges is closed before anybody asks
    /// the local Tailscale about it, as a loopback one is here: no tailnet device has it.
    #[tokio::test]
    async fn a_source_outside_tailscales_ranges_is_closed_before_the_local_tailscale_is_asked() {
        let sockets =
            crate::listeners::Listeners::bind(vec!["127.0.0.1".parse().unwrap()], 0).unwrap();
        let questions = std::sync::Arc::new(Questions::default());
        let authority = Authority::asking(questions.clone());
        let mut admissions = Admissions::default();
        let address = sockets.bound_addrs().unwrap()[0];
        let mut client = TcpStream::connect(address).await.unwrap();
        let (live, mut byte) = (instance('a'), [0]);
        tokio::select! {
            _ = admissions.next(&sockets, &authority, &live, None) => {
                panic!("a source outside Tailscale's ranges was admitted")
            }
            read = client.read(&mut byte) => assert_eq!(read.unwrap(), 0),
        }
        // The check would have been under way still had one been started.
        turns(64).await;
        assert_eq!(questions.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(admissions.tasks.is_empty() && admissions.sources.is_empty());
    }

    /// While four checks run the host accepts no connection, so one that comes then waits
    /// in the listener's queue and is not closed unanswered. It is taken once a check ends.
    #[tokio::test]
    async fn a_connection_that_comes_while_four_checks_run_waits_until_one_ends() {
        let sockets =
            crate::listeners::Listeners::bind(vec!["127.0.0.1".parse().unwrap()], 0).unwrap();
        let authority = Authority::asking(std::sync::Arc::new(Questions::default()));
        let mut admissions = Admissions::default();
        let mut ends = Vec::new();
        for source in 1..=CAPACITY {
            let (end, ended) = tokio::sync::oneshot::channel::<()>();
            ends.push(end);
            let source = std::net::Ipv4Addr::new(100, 64, 0, source as u8).into();
            admissions.spawn(source, async move {
                let _ = ended.await;
                Err(Error::Unauthorized)
            });
        }
        let address = sockets.bound_addrs().unwrap()[0];
        let mut client = TcpStream::connect(address).await.unwrap();
        let live = instance('a');
        tokio::select! {
            _ = admissions.next(&sockets, &authority, &live, None) => {
                panic!("nothing could have been admitted")
            }
            _ = turns(256) => {}
        }
        let mut byte = [0];
        let waiting = client.try_read(&mut byte);
        assert!(
            matches!(&waiting, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "the connection was taken while four checks ran: {waiting:?}"
        );
        drop(ends.remove(0));
        tokio::select! {
            _ = admissions.next(&sockets, &authority, &live, None) => {
                panic!("nothing could have been admitted")
            }
            // Taken now, and closed as it is no tailnet source.
            read = client.read(&mut byte) => assert_eq!(read.unwrap(), 0),
        }
        assert_eq!(admissions.tasks.len(), CAPACITY - 1);
        admissions.tasks.abort_all();
        while admissions.tasks.join_next().await.is_some() {}
    }

    /// A local Tailscale that answers each question only once it is let to, and then says it
    /// is not running, and counts the questions it was asked.
    struct Gated {
        asked: std::sync::atomic::AtomicUsize,
        answers: tokio::sync::Semaphore,
    }

    impl Default for Gated {
        fn default() -> Self {
            Self {
                asked: Default::default(),
                answers: tokio::sync::Semaphore::new(0),
            }
        }
    }

    impl Gated {
        fn asked(&self) -> usize {
            self.asked.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn answer(&self) -> Result<crate::Answer, crate::NoAnswer> {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Ok(answer) = self.answers.acquire().await {
                answer.forget();
            }
            Err(crate::NoAnswer::DaemonUnavailable)
        }
    }

    impl crate::LocalTailscale for Gated {
        fn status(&self, _: crate::Peers) -> crate::Asked<'_, crate::Answer> {
            Box::pin(self.answer())
        }
        fn whois(&self, _: crate::Proto, _: crate::Subject) -> crate::Asked<'_, crate::Answer> {
            Box::pin(self.answer())
        }
        fn changes(&self) -> crate::Changes {
            crate::Changes::none()
        }
    }

    /// A tailnet address a connection is taken from.
    fn tailnet_source(last: u8) -> IpAddr {
        std::net::Ipv4Addr::new(100, 64, 0, last).into()
    }

    /// A connection to this computer: the end the host accepted, and the end that made it.
    async fn connection() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, host) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        (host.unwrap().0, client.unwrap())
    }

    /// A connection from `source` that `admissions` took as it was accepted, as the end that
    /// made it holds it.
    async fn taken(admissions: &mut Admissions, check: &Check<'_>, source: u8) -> TcpStream {
        let (stream, client) = connection().await;
        let deadline = Instant::now() + DEADLINE;
        admissions.take(stream, tailnet_source(source), deadline, check);
        client
    }

    /// Whether the host closed the connection `client` made, as far as some turns of the
    /// runtime show. The host never writes to a connection before it is judged, so the end
    /// that made it reads nothing but the end of the file.
    async fn is_closed(client: &mut TcpStream) -> bool {
        let mut byte = [0];
        tokio::select! {
            biased;
            read = client.read(&mut byte) => {
                assert_eq!(read.unwrap(), 0, "the host wrote to a connection it had not judged");
                true
            }
            _ = turns(256) => false,
        }
    }

    /// A host that checks a connection from a source holds a further one from it, neither
    /// closing it nor judging it, and judges those it holds one at a time, the oldest first,
    /// once that check ends. A connection it held takes no more time than it had from its
    /// accept.
    #[tokio::test(start_paused = true)]
    async fn connections_from_a_source_being_checked_are_held_and_judged_in_turn() {
        let sockets =
            crate::listeners::Listeners::bind(vec!["127.0.0.1".parse().unwrap()], 0).unwrap();
        let tailscale = std::sync::Arc::new(Gated::default());
        let authority = Authority::asking(tailscale.clone());
        let live = instance('a');
        let check = Check {
            authority: &authority,
            instance: &live,
            identity: None,
        };
        let mut admissions = Admissions::default();
        let source = tailnet_source(1);
        let (end, ended) = tokio::sync::oneshot::channel();
        admissions.spawn(source, async move {
            ended.await.unwrap_or(Err(Error::Unauthorized))
        });
        let accepted = Instant::now();
        let (first, mut first_client) = connection().await;
        admissions.take(first, source, accepted + DEADLINE, &check);
        let (second, mut second_client) = connection().await;
        admissions.take(second, source, accepted + DEADLINE, &check);
        assert!(
            !is_closed(&mut first_client).await,
            "a connection from a source being checked was closed unanswered"
        );
        assert!(!is_closed(&mut second_client).await);
        // Room for three more checks, and still neither is judged while its source's runs.
        tokio::select! {
            _ = admissions.next(&sockets, &authority, &live, None) => {
                panic!("nothing could have been admitted")
            }
            _ = turns(256) => {}
        }
        assert_eq!(tailscale.asked(), 0);
        assert_eq!(admissions.tasks.len(), 1);

        // The check ends with a request, and the oldest held one is judged meanwhile.
        tokio::time::advance(Duration::from_secs(10)).await;
        let (request, _viewer) = pending(Operation::Status).await;
        assert!(end.send(Ok(AuthenticatedIntent::Status(request))).is_ok());
        assert!(matches!(
            admissions.next(&sockets, &authority, &live, None).await,
            Ok(AuthenticatedIntent::Status(_))
        ));
        turns(256).await;
        assert_eq!(
            tailscale.asked(),
            1,
            "not exactly one held connection was judged as its source's check ended"
        );
        tailscale.answers.add_permits(1);
        tokio::select! {
            _ = admissions.next(&sockets, &authority, &live, None) => {
                panic!("nothing could have been admitted")
            }
            closed = is_closed(&mut first_client) => {
                assert!(closed, "the oldest held connection was not the one judged first");
            }
        }
        assert!(!is_closed(&mut second_client).await);
        tokio::select! {
            _ = admissions.next(&sockets, &authority, &live, None) => {
                panic!("nothing could have been admitted")
            }
            _ = turns(256) => {}
        }
        assert_eq!(tailscale.asked(), 2);
        // Its check is left unanswered: it ends when its time from its accept is up.
        let tick = Duration::from_millis(1);
        tokio::time::advance(accepted + DEADLINE - tick - Instant::now()).await;
        assert!(!is_closed(&mut second_client).await);
        tokio::time::advance(tick).await;
        assert!(
            is_closed(&mut second_client).await,
            "a held connection was given more time than it had from its accept"
        );
    }

    /// What a host holds is bounded per source and in all, and a connection beyond either
    /// bound is closed as it comes. One from a source with no check running is judged at once
    /// whatever is held, and every held connection is closed with the host's admissions.
    #[tokio::test]
    async fn held_connections_are_bounded_per_source_and_in_all_and_end_with_the_admissions() {
        let questions = std::sync::Arc::new(Questions::default());
        let authority = Authority::asking(questions.clone());
        let live = instance('a');
        let check = Check {
            authority: &authority,
            instance: &live,
            identity: None,
        };
        let mut admissions = Admissions::default();
        for source in 1..=3 {
            admissions.spawn(tailnet_source(source), std::future::pending());
        }
        let mut held = Vec::new();
        for _ in 0..HELD_PER_SOURCE {
            held.push(taken(&mut admissions, &check, 1).await);
        }
        let mut beyond_its_source = taken(&mut admissions, &check, 1).await;
        assert!(is_closed(&mut beyond_its_source).await);
        while held.len() < HELD {
            let source = if held.len() < 2 * HELD_PER_SOURCE {
                2
            } else {
                3
            };
            held.push(taken(&mut admissions, &check, source).await);
        }
        let mut beyond_all = taken(&mut admissions, &check, 3).await;
        assert!(is_closed(&mut beyond_all).await);
        for client in &mut held {
            assert!(
                !is_closed(client).await,
                "a connection within the bounds was closed"
            );
        }
        assert_eq!(questions.0.load(std::sync::atomic::Ordering::SeqCst), 0);

        let mut unchecked_source = taken(&mut admissions, &check, 4).await;
        assert!(is_closed(&mut unchecked_source).await);
        assert_eq!(
            questions.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a connection from a source with no check running was not judged at once"
        );

        admissions = Admissions::default();
        for client in &mut held {
            assert!(
                is_closed(client).await,
                "a held connection outlived the admissions"
            );
        }
        drop(admissions);
    }

    /// A held connection is closed when its time from its accept is up, and not before, by
    /// the host's own wait for its next request: nothing else happens meanwhile. The clock is
    /// moved by hand, since a paused one would also move while a socket is read.
    #[tokio::test(start_paused = true)]
    async fn a_held_connection_is_closed_when_its_time_from_its_accept_is_up() {
        let sockets =
            crate::listeners::Listeners::bind(vec!["127.0.0.1".parse().unwrap()], 0).unwrap();
        let authority = Authority::asking(std::sync::Arc::new(Questions::default()));
        let live = instance('a');
        let check = Check {
            authority: &authority,
            instance: &live,
            identity: None,
        };
        let mut admissions = Admissions::default();
        let source = tailnet_source(1);
        admissions.spawn(source, std::future::pending());
        let (first, first_client) = connection().await;
        admissions.take(first, source, Instant::now() + DEADLINE, &check);
        let later = Duration::from_secs(5);
        tokio::time::advance(later).await;
        let (second, second_client) = connection().await;
        admissions.take(second, source, Instant::now() + DEADLINE, &check);
        let next = admissions.next(&sockets, &authority, &live, None);
        tokio::pin!(next);
        let tick = Duration::from_millis(1);
        let mut clients = [first_client, second_client];
        for (advance, client, is_closed_now) in [
            (Duration::ZERO, 0, false),
            (DEADLINE - later - tick, 0, false),
            (tick, 0, true),
            (Duration::ZERO, 1, false),
            (later - tick, 1, false),
            (tick, 1, true),
        ] {
            tokio::time::advance(advance).await;
            tokio::select! {
                _ = &mut next => panic!("nothing could have been admitted"),
                closed = is_closed(&mut clients[client]) => assert_eq!(closed, is_closed_now),
            }
        }
    }

    #[tokio::test]
    async fn oversized_status_is_rejected_without_sending_a_partial_frame() {
        let (request, mut client) = pending(Operation::Status).await;
        let mut status = snapshot();
        status.desktop = "x".repeat(MAX_PACKET);
        assert_eq!(request.status(status).await, Err(Error::LimitExceeded));
        assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
    }

    fn asking(transport: Transport, names: &[&str]) -> DesktopRequest {
        DesktopRequest {
            transport,
            features: features(names),
        }
    }

    /// A host that can run a session without a WebRTC peer and honours these features in one.
    fn direct_service(names: &[&str]) -> DesktopService {
        DesktopService::with_direct(features(names))
    }

    /// What one end of an admission came to: what its session says was settled, or its error.
    type Settled = Result<(Transport, Vec<String>, Option<HostKey>), Error>;

    /// What a viewer makes of `settled`, a session its host accepted without signing: a
    /// viewer of any channel but development takes no `direct` one (docs/direct.md §22.1).
    fn taken_unsigned(settled: Settled) -> Settled {
        match settled {
            Ok((Transport::Direct, _, None)) if rdx_protocol::CHANNEL != "development" => {
                Err(Error::InvalidProtocol)
            }
            settled => settled,
        }
    }

    /// `frame`, an acceptance written by hand in answer to `request`, with the key of
    /// `identity` and its signature over it, as a host that holds its identity answers the
    /// viewer of [`answered_request`] (`hello`'s session and instance, the fixtures' nodes and
    /// the viewer's loopback address).
    #[cfg(feature = "experimental-lan")]
    fn signed_by(
        identity: &crate::lan::HostIdentity,
        request: &serde_json::Value,
        mut frame: serde_json::Value,
    ) -> serde_json::Value {
        let nonce: [u8; 32] = serde_json::from_value(request["viewer_nonce"].clone()).unwrap();
        let session: [u8; 32] = serde_json::from_value(request["session"].clone()).unwrap();
        let signature = identity
            .sign(&Acceptance {
                session: &session,
                host_instance: &"a".repeat(64),
                host_node: "host-fixture",
                viewer_node: "client-fixture",
                viewer_nonce: &nonce,
                viewer_address: IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            })
            .unwrap();
        frame["host_key"] = STANDARD.encode(identity.public_key()).into();
        frame["host_key_signature"] = STANDARD.encode(signature).into();
        frame
    }

    fn settled(end: &Result<Session, Error>) -> Settled {
        let session = end.as_ref().map_err(|error| *error)?;
        let features = session.features().names().to_vec();
        Ok((session.transport(), features, session.host_key()))
    }

    /// A whole admission between two real ends over a socket pair, each of which was verified
    /// before: a host that does what `service` says, and a viewer that asks for `asked`. The
    /// two ends have different addresses, as over Tailscale.
    async fn admitted(
        service: &DesktopService,
        asked: DesktopRequest,
    ) -> (Result<Session, Error>, Result<Session, Error>) {
        let (client, host) = apart().await;
        let deadline = Instant::now() + DEADLINE;
        let hosting = async {
            let intent =
                authenticate_verified_fixture(host, host_identity(), instance('a'), deadline)
                    .await?;
            let AuthenticatedIntent::Desktop(request) = intent else {
                panic!("expected desktop intent");
            };
            request.desktop(service).await
        };
        let joining = async {
            let node = Some("host-fixture");
            prepare_verified_fixture(client, client_identity(), node, None, deadline)
                .await?
                .asking(asked)
                .request(Operation::Desktop, deadline)
                .await?
                .desktop()
                .await
        };
        tokio::join!(hosting, joining)
    }

    /// The host answers what it will do, with the transport that was asked for and no feature
    /// that was not. Both ends then hold the same answer. A host that cannot run a `direct`
    /// session never accepts one. (No host accepts a `webrtc` one:
    /// `the_verdict_stands_before_the_request_and_only_a_peer_let_in_hears_of_direct`.)
    #[tokio::test]
    async fn a_session_is_what_the_viewer_asked_for_and_the_host_honours() {
        use Transport::Direct;
        let unavailable = DesktopService::unavailable();
        let direct = direct_service(&[
            "input",
            "viewport",
            "cursor",
            "clipboard",
            "quality",
            "audio",
            "displays",
            "app-window",
        ]);
        let view_only = direct_service(&["viewport"]);
        let names = |names: &[&str]| features(names).names().to_vec();
        let cases: [(&str, &DesktopService, DesktopRequest, Result<_, Error>); 6] = [
            (
                "cursor, clipboard, quality, audio, displays and app-window are settled",
                &direct,
                asking(
                    Direct,
                    &[
                        "cursor",
                        "clipboard",
                        "quality",
                        "audio",
                        "displays",
                        "app-window",
                    ],
                ),
                Ok((
                    Direct,
                    names(&[
                        "cursor",
                        "clipboard",
                        "quality",
                        "audio",
                        "displays",
                        "app-window",
                    ]),
                )),
            ),
            (
                "a host that cannot share this session's sound leaves audio out",
                &view_only,
                asking(Direct, &["viewport", "audio"]),
                Ok((Direct, names(&["viewport"]))),
            ),
            (
                "a host that cannot run a direct session",
                &unavailable,
                asking(Direct, &["input", "viewport"]),
                Err(Error::DirectUnavailable),
            ),
            (
                "a name the host does not know is left out",
                &direct,
                asking(Direct, &["viewport", "x-later", "input"]),
                Ok((Direct, names(&["viewport", "input"]))),
            ),
            (
                "no name is answered that was not asked for",
                &direct,
                asking(Direct, &["viewport"]),
                Ok((Direct, names(&["viewport"]))),
            ),
            (
                "a view-only host leaves input out",
                &view_only,
                asking(Direct, &["input", "viewport"]),
                Ok((Direct, names(&["viewport"]))),
            ),
        ];
        // A host that signs, where this build can check a signature, so that a viewer of every
        // channel judges what was asked and answered, and not first that a `direct` session
        // came unsigned, which only a development viewer takes.
        #[cfg(feature = "experimental-lan")]
        let identity = crate::lan::HostIdentity::fixture();
        #[cfg(feature = "experimental-lan")]
        let key = Some(*identity.public_key());
        #[cfg(not(feature = "experimental-lan"))]
        let key = None;
        for (case, service, asked, expected) in cases {
            #[cfg(feature = "experimental-lan")]
            let signed = service.clone().signed_by(identity.clone());
            #[cfg(feature = "experimental-lan")]
            let service = &signed;
            let (host, viewer) = admitted(service, asked).await;
            // Only a `direct` session holds the key.
            let expected: Settled = expected.map(|(transport, features)| {
                (transport, features, key.filter(|_| transport == Direct))
            });
            assert_eq!(settled(&host), expected, "host: {case}");
            assert_eq!(settled(&viewer), taken_unsigned(expected), "viewer: {case}");
        }
    }

    /// Each end of an admitted `direct` session makes its binding by itself, from the session
    /// and the hosting instance of this admission and the two nodes as it verified them. Both
    /// come to the same bytes, with or without a host key in the acceptance (a viewer of any
    /// channel but development takes none without), and no other admission to the same host
    /// comes to them.
    #[tokio::test]
    async fn both_ends_of_an_admitted_direct_session_hold_one_binding_that_no_other_has() {
        let direct = direct_service(&["input"]);
        let asked = || asking(Transport::Direct, &["input"]);
        let bound = |ends: &(Result<Session, Error>, Result<Session, Error>)| {
            let host = ends.0.as_ref().unwrap().direct_binding();
            let viewer = ends.1.as_ref().unwrap().direct_binding();
            assert!(host.is_some() && host == viewer);
            host
        };
        if rdx_protocol::CHANNEL == "development" {
            let first = admitted(&direct, asked()).await;
            let second = admitted(&direct, asked()).await;
            assert!(bound(&first) != bound(&second));
        }

        #[cfg(feature = "experimental-lan")]
        {
            let signing = direct
                .clone()
                .signed_by(crate::lan::HostIdentity::fixture());
            let keyed = admitted(&signing, asked()).await;
            let again = admitted(&signing, asked()).await;
            assert!(keyed.0.as_ref().unwrap().host_key().is_some());
            assert!(bound(&keyed) != bound(&again));
        }
    }

    /// Every frame a host writes to a raw peer, up to its acceptance or to the frame after
    /// which it closed. The peer answers a hello with a desktop request for `transport`, as a
    /// viewer does. To a host that said anything else it sends one all the same, which a host
    /// that already closed does not read.
    async fn frames_from_host(mut peer: TcpStream, transport: &str) -> Vec<String> {
        let mut frames = Vec::new();
        loop {
            let size = peer.read_u32().await.expect("the host said nothing more");
            let mut bytes = vec![0; size as usize];
            peer.read_exact(&mut bytes).await.unwrap();
            let frame: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            frames.push(String::from_utf8(bytes).unwrap());
            if frames.len() == 1 {
                let session = match frame["kind"].as_str() {
                    Some("hello") => frame["session"].clone(),
                    _ => serde_json::json!(vec![1; 32]),
                };
                let request = serde_json::json!({
                    "kind": "request", "version": VERSION, "session": session,
                    "operation": "desktop", "host_node": "host-fixture",
                    "host_instance": "a".repeat(64), "transport": transport, "features": ["input"],
                    "viewer_nonce": vec![9; 32],
                });
                let _ = write_packet(&mut peer, &request).await;
            }
            match frame["kind"].as_str() {
                Some("hello") => {}
                Some("accepted") => return frames,
                _ => {
                    let is_closed = !matches!(peer.read(&mut [0]).await, Ok(read) if read > 0);
                    assert!(is_closed, "the host went on after {frame}");
                    return frames;
                }
            }
        }
    }

    /// The host judges its peer before it reads anything the peer asks for, so what a request
    /// names cannot change who is let in. A device the host refuses is told exactly what it
    /// was told before, whichever transport it wants, and nothing of Direct. Only a peer that
    /// passed is told that this host has no such session to offer, in place of an acceptance:
    /// a host that runs `direct` sessions accepts only a `direct` request, and no host accepts
    /// a `webrtc` one (issue 402).
    #[tokio::test]
    async fn the_verdict_stands_before_the_request_and_only_a_peer_let_in_hears_of_direct() {
        let refusal = r#"{"kind":"refused","version":4,"host_node":"host-fixture","client_node":"client-fixture"}"#;
        for serves_direct in [false, true] {
            for (is_granted, transport) in [
                (false, "direct"),
                (false, "webrtc"),
                (true, "direct"),
                (true, "webrtc"),
            ] {
                let case = format!(
                    "serves direct: {serves_direct}, granted: {is_granted}, asks for {transport}"
                );
                let service = match serves_direct {
                    true => direct_service(&["input"]),
                    false => DesktopService::unavailable(),
                };
                let (client, host) = sockets().await;
                let host = if is_granted {
                    AuthorizedConnection::granted_fixture(host, host_identity())
                } else {
                    AuthorizedConnection::fixture(host, host_identity())
                };
                let verdict = Verdict::for_role(host, Role::Host);
                let deadline = Instant::now() + DEADLINE;
                let hosting = async {
                    match answer(verdict, instance('a'), None, deadline).await? {
                        AuthenticatedIntent::Desktop(request) => {
                            request.desktop(&service).await.map(drop)
                        }
                        AuthenticatedIntent::Status(_) => panic!("expected desktop intent"),
                    }
                };
                let (outcome, frames) = tokio::join!(hosting, frames_from_host(client, transport));
                let kinds: Vec<_> = frames
                    .iter()
                    .map(|frame| {
                        serde_json::from_str::<serde_json::Value>(frame).unwrap()["kind"].clone()
                    })
                    .collect();
                match (is_granted, serves_direct && transport == "direct") {
                    (false, _) => {
                        assert_eq!(outcome, Err(Error::NotPermitted), "{case}");
                        assert_eq!(frames, [refusal], "{case}");
                    }
                    (true, false) => {
                        assert_eq!(outcome, Err(Error::DirectUnavailable), "{case}");
                        assert_eq!(kinds, ["hello", "unavailable"], "{case}");
                    }
                    (true, true) => {
                        assert_eq!(outcome, Ok(()), "{case}");
                        assert_eq!(kinds, ["hello", "accepted"], "{case}");
                    }
                }
            }
        }
    }

    /// What a viewer that asks for `asked` makes of a hand-written `reply` to its request,
    /// from a host that greeted it honestly. The reply is given the session it answers.
    async fn answered(
        asked: DesktopRequest,
        reply: impl FnOnce(&serde_json::Value) -> serde_json::Value,
    ) -> Result<Session, Error> {
        answered_request(asked, |request| reply(&request["session"])).await
    }

    /// As [`answered`], with the reply given the whole request it answers.
    async fn answered_request(
        asked: DesktopRequest,
        reply: impl FnOnce(&serde_json::Value) -> serde_json::Value,
    ) -> Result<Session, Error> {
        let (client, mut host) = sockets().await;
        let deadline = Instant::now() + DEADLINE;
        let hosting = async {
            write_packet(&mut host, &hello()).await.unwrap();
            let request: serde_json::Value = read_packet(&mut host).await.unwrap();
            let reply = reply(&request);
            write_packet(&mut host, &reply).await.unwrap();
            host
        };
        let joining = async {
            let node = Some("host-fixture");
            prepare_verified_fixture(client, client_identity(), node, None, deadline)
                .await?
                .asking(asked)
                .request(Operation::Desktop, deadline)
                .await?
                .desktop()
                .await
        };
        let (mut host, joined) = tokio::join!(hosting, joining);
        if joined.is_err() {
            // No session is made of the connection: the viewer let go of it.
            let is_closed = !matches!(host.read(&mut [0]).await, Ok(read) if read > 0);
            assert!(is_closed);
        }
        joined
    }

    /// A viewer believes an acceptance only when it answers the very request: the transport
    /// it asked for and none of a feature it did not. Anything else, a frame of the protocol
    /// before included, makes no session. `Unavailable` is believed only as the answer to a
    /// `direct` request of this session. The acceptance carries the host's key and signature
    /// where this build can check one, so that each changed one is refused by the check its
    /// case names on every channel, and not first as an unsigned `direct` session, which only a
    /// development viewer takes.
    #[tokio::test]
    async fn an_answer_that_is_not_the_answer_to_what_was_asked_makes_no_session() {
        use serde_json::{json, Value};
        use Transport::{Direct, Webrtc};
        let asked = || asking(Direct, &["input", "viewport"]);
        #[cfg(feature = "experimental-lan")]
        let identity = crate::lan::HostIdentity::fixture();
        #[cfg(feature = "experimental-lan")]
        let key = Some(*identity.public_key());
        #[cfg(not(feature = "experimental-lan"))]
        let key = None;
        let accepted = |request: &Value| {
            let frame = json!({
                "kind": "accepted", "version": VERSION, "session": request["session"],
                "transport": "direct", "features": ["input"],
            });
            #[cfg(feature = "experimental-lan")]
            let frame = signed_by(&identity, request, frame);
            frame
        };
        let unavailable = |session: &Value| json!({"kind": "unavailable", "version": VERSION, "session": session});
        let changed = |frame: Value, field: &str, value: Option<Value>| {
            let mut frame = frame;
            match value {
                Some(value) => frame[field] = value,
                None => drop(frame.as_object_mut().unwrap().remove(field)),
            }
            frame
        };

        let session = answered_request(asked(), accepted).await;
        let honoured = vec!["input".to_owned()];
        assert_eq!(
            settled(&session),
            taken_unsigned(Ok((Direct, honoured, key)))
        );
        for (case, field, value) in [
            ("another transport", "transport", Some(json!("webrtc"))),
            ("a transport no build has", "transport", Some(json!("quic"))),
            ("no transport", "transport", None),
            ("no features", "features", None),
            (
                "a feature nobody asked for",
                "features",
                Some(json!(["input", "cursor"])),
            ),
            (
                "one name twice",
                "features",
                Some(json!(["input", "input"])),
            ),
            (
                "a name outside the alphabet",
                "features",
                Some(json!(["Input"])),
            ),
            ("the protocol before", "version", Some(json!(3))),
            ("another session", "session", Some(json!(vec![8; 32]))),
            ("a field no frame has", "mode", Some(json!("direct"))),
        ] {
            let reply = |request: &Value| changed(accepted(request), field, value);
            let result = answered_request(asked(), reply).await;
            assert_eq!(settled(&result), Err(Error::InvalidProtocol), "{case}");
        }

        let result = answered(asked(), unavailable).await;
        assert_eq!(settled(&result), Err(Error::DirectUnavailable));
        // Every host can run a `webrtc` session, so none says this to a request for one.
        let result = answered(asking(Webrtc, &[]), unavailable).await;
        assert_eq!(settled(&result), Err(Error::InvalidProtocol));
        for (case, field, value) in [
            ("another session", "session", json!(vec![8; 32])),
            ("the protocol before", "version", json!(3)),
            ("a reason", "reason", json!("not_granted")),
        ] {
            let reply = |session: &Value| changed(unavailable(session), field, Some(value));
            let result = answered(asked(), reply).await;
            assert_eq!(settled(&result), Err(Error::InvalidProtocol), "{case}");
        }
    }

    /// Over Tailscale no TLS proves the host's key, so a host that holds its identity says
    /// the key in the acceptance of a `direct` session and signs for it over the viewer's
    /// nonce, and the viewer takes the key once the signature verifies against what its own
    /// check said of both ends. Both ends then name the same key. The two ends have addresses
    /// of their own, so this holds only when the address the host signs as the viewer's is
    /// the one the viewer verifies as its own. A host without its identity sends none, which
    /// ends nothing where no key is pinned but a `direct` session at a viewer of any channel
    /// but development. A request that names
    /// no nonce is not answered at all
    /// (`host_rejects_mismatched_or_incomplete_requests_before_desktop_intent`).
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_direct_acceptance_over_tailscale_carries_the_key_of_a_host_that_holds_one() {
        use Transport::Direct;
        let identity = crate::lan::HostIdentity::fixture();
        let key = *identity.public_key();
        let without_identity = direct_service(&[]);
        let with_identity = direct_service(&[]).signed_by(identity);
        for (case, service, transport, expected) in [
            ("a direct session", &with_identity, Direct, Some(key)),
            (
                "a host without its identity",
                &without_identity,
                Direct,
                None,
            ),
        ] {
            let (host, viewer) = admitted(service, asking(transport, &[])).await;
            let expected: Settled = Ok((transport, Vec::new(), expected));
            assert_eq!(settled(&host), expected, "host: {case}");
            assert_eq!(settled(&viewer), taken_unsigned(expected), "viewer: {case}");
        }
    }

    /// A key is taken only with its own signature over this very acceptance, the viewer's
    /// nonce and address included. One signed for another viewer, as a relay through another
    /// admitted device would have it, one signed by another host, for another session,
    /// hosting instance, nonce or viewer address, a key that is not the signer's, one field
    /// without the other, a wrong length or encoding, and a key in a `webrtc` acceptance each
    /// end the attempt with no session, although the same host would have been joined
    /// without any key.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_host_key_that_is_not_signed_for_this_very_acceptance_makes_no_session() {
        use serde_json::{json, Value};
        use std::net::{IpAddr, Ipv4Addr};
        use Transport::{Direct, Webrtc};
        let identity = crate::lan::HostIdentity::fixture();
        let key = *identity.public_key();
        let another = crate::lan::HostIdentity::fixture();
        /// What a reply signs for.
        struct For {
            session: [u8; 32],
            instance: String,
            nodes: [&'static str; 2],
            nonce: [u8; 32],
            address: IpAddr,
        }
        // What the viewer verifies against: the session and instance of `hello`, the nodes
        // of its own check, the nonce of its request and its own loopback address, which is
        // the one the host saw.
        let good = |nonce: Option<[u8; 32]>| For {
            session: [7; 32],
            instance: "a".repeat(64),
            nodes: ["host-fixture", "client-fixture"],
            nonce: nonce.expect("a direct request over Tailscale carries the viewer's nonce"),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let sign = |by: &crate::lan::HostIdentity, signed: For| {
            by.sign(&Acceptance {
                session: &signed.session,
                host_instance: &signed.instance,
                host_node: signed.nodes[0],
                viewer_node: signed.nodes[1],
                viewer_nonce: &signed.nonce,
                viewer_address: signed.address,
            })
            .unwrap()
        };
        let text = |bytes: &[u8]| Some(Value::from(STANDARD.encode(bytes)));
        /// The `host_key` and `host_key_signature` of a reply to a request with this nonce.
        type Fields<'a> = Box<dyn Fn(Option<[u8; 32]>) -> (Option<Value>, Option<Value>) + 'a>;
        fn reply<'a>(
            transport: Transport,
            fields: &'a Fields<'_>,
        ) -> impl FnOnce(&Value) -> Value + 'a {
            move |request: &Value| {
                let nonce = serde_json::from_value(request["viewer_nonce"].clone()).ok();
                let mut frame = json!({
                    "kind": "accepted", "version": VERSION, "session": request["session"],
                    "transport": transport, "features": [],
                });
                let (key, signature) = fields(nonce);
                if let Some(key) = key {
                    frame["host_key"] = key;
                }
                if let Some(signature) = signature {
                    frame["host_key_signature"] = signature;
                }
                frame
            }
        }
        // The host's key and its signature over what `change` makes of the honest acceptance.
        let signed_for = |change: fn(&mut For)| -> Fields<'_> {
            let (good, sign, identity) = (&good, &sign, &identity);
            Box::new(move |nonce| {
                let mut signed = good(nonce);
                change(&mut signed);
                (text(&key), text(&sign(identity, signed)))
            })
        };
        // The host's honest signature, beside `key`, and as `change` leaves its bytes.
        let signature_as = |key: Option<Value>, change: fn(&mut Vec<u8>)| -> Fields<'_> {
            let (good, sign, identity) = (&good, &sign, &identity);
            Box::new(move |nonce| {
                let mut signature = sign(identity, good(nonce)).to_vec();
                change(&mut signature);
                (key.clone(), text(&signature))
            })
        };
        let unchanged = |_: &mut Vec<u8>| {};

        let joined =
            answered_request(asking(Direct, &[]), reply(Direct, &signed_for(|_| {}))).await;
        assert_eq!(settled(&joined), Ok((Direct, Vec::new(), Some(key))));

        let other_key = text(another.public_key());
        let cases: [(&str, Transport, Fields<'_>); 17] = [
            (
                "signed for another viewer",
                Direct,
                signed_for(|signed| signed.nodes[1] = "other-fixture"),
            ),
            (
                "signed as another host",
                Direct,
                signed_for(|signed| signed.nodes[0] = "other-fixture"),
            ),
            (
                "signed for another session",
                Direct,
                signed_for(|signed| signed.session = [8; 32]),
            ),
            (
                "signed for another instance",
                Direct,
                signed_for(|signed| signed.instance = "b".repeat(64)),
            ),
            (
                "signed for another nonce",
                Direct,
                signed_for(|signed| signed.nonce[0] ^= 1),
            ),
            (
                "signed for another viewer address",
                Direct,
                signed_for(|signed| signed.address = Ipv4Addr::new(192, 0, 2, 7).into()),
            ),
            (
                "another key's signature beside this key",
                Direct,
                Box::new(|nonce| (text(&key), text(&sign(&another, good(nonce))))),
            ),
            (
                "this key's signature beside another key",
                Direct,
                signature_as(other_key, unchanged),
            ),
            (
                "an altered signature",
                Direct,
                signature_as(text(&key), |signature| signature[0] ^= 1),
            ),
            (
                "a key without a signature",
                Direct,
                Box::new(|_| (text(&key), None)),
            ),
            (
                "a signature without a key",
                Direct,
                signature_as(None, unchanged),
            ),
            (
                "a key one byte short",
                Direct,
                signature_as(text(&key[..43]), unchanged),
            ),
            (
                "a signature one byte short",
                Direct,
                signature_as(text(&key), |signature| signature.truncate(63)),
            ),
            (
                "a key that is no base64",
                Direct,
                signature_as(Some(json!("not base64")), unchanged),
            ),
            (
                "a key that is no text",
                Direct,
                signature_as(Some(json!([1, 2, 3])), unchanged),
            ),
            (
                "a key in a webrtc acceptance",
                Webrtc,
                Box::new(|_| (text(&key), text(&[1; 64]))),
            ),
            (
                "a signature of zeros",
                Direct,
                Box::new(|_| (text(&key), text(&[0; 64]))),
            ),
        ];
        for (case, transport, fields) in cases {
            let joined = answered_request(asking(transport, &[]), reply(transport, &fields)).await;
            assert_eq!(settled(&joined), Err(Error::InvalidProtocol), "{case}");
        }
    }

    /// The viewer makes a fresh nonce for every request over Tailscale, of either transport,
    /// which the host's signature must cover.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn every_request_over_tailscale_carries_a_fresh_nonce_of_the_viewer() {
        let nonce_of = |asked: DesktopRequest| async move {
            let seen = std::sync::Mutex::new(serde_json::Value::Null);
            let busy = |request: &serde_json::Value| {
                *seen.lock().unwrap() = request["viewer_nonce"].clone();
                serde_json::json!({
                    "kind": "busy", "version": VERSION, "session": request["session"],
                })
            };
            assert_eq!(
                settled(&answered_request(asked, busy).await),
                Err(Error::Busy)
            );
            let nonce = seen.lock().unwrap().clone();
            serde_json::from_value::<Option<[u8; 32]>>(nonce).unwrap()
        };
        let direct = || asking(Transport::Direct, &["input"]);
        let (first, second) = (nonce_of(direct()).await, nonce_of(direct()).await);
        let first = first.expect("a direct request names a nonce");
        assert_ne!(first, [0; 32]);
        assert_ne!(Some(first), second);
        let webrtc = nonce_of(asking(Transport::Webrtc, &["input"])).await;
        let webrtc = webrtc.expect("a webrtc request names a nonce");
        assert!(webrtc != [0; 32] && webrtc != first);
    }

    /// What a viewer asks a host over Tailscale, in the tests of which host it believes.
    #[cfg(feature = "experimental-lan")]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Asking {
        Status,
        Apps,
        Direct,
        Build,
        Update,
    }

    #[cfg(feature = "experimental-lan")]
    const EVERY_ASK: [Asking; 5] = [
        Asking::Status,
        Asking::Apps,
        Asking::Direct,
        Asking::Build,
        Asking::Update,
    ];

    /// What a viewer that holds `pins` makes of the host at `host-fixture`, a real host end
    /// over a socket pair whose ends have addresses of their own, which signs with `signer`
    /// where it holds one and answers `asking` as a host that does it all does. Both ends were
    /// verified before, as by their own checks.
    #[cfg(feature = "experimental-lan")]
    async fn believed(
        what: Asking,
        signer: Option<&crate::lan::HostIdentity>,
        pins: &std::sync::Arc<dyn crate::pins::Pins>,
    ) -> Result<(), Error> {
        let (client, host) = apart().await;
        let deadline = Instant::now() + DEADLINE;
        let hosting = async {
            let host = AuthorizedConnection::fixture(host, host_identity());
            let signer = signer.cloned();
            let intent = authenticate_verified_as(host, instance('a'), signer, deadline).await?;
            let request = match intent {
                AuthenticatedIntent::Status(request) => request,
                AuthenticatedIntent::Desktop(request) => {
                    return request.desktop(&direct_service(&[])).await.map(drop);
                }
            };
            match what {
                Asking::Status => request.status(snapshot()).await,
                Asking::Apps => request.apps(vec![app(0)], false).await,
                Asking::Build => request.build(maintenance::tests::report()).await,
                Asking::Update => request.update(UpdateAnswer::Started).await,
                Asking::Direct => panic!("a desktop request came as a status"),
            }
        };
        let joining = async {
            let client = AuthorizedConnection::fixture(client, client_identity());
            let greeted = match what {
                Asking::Build | Asking::Update => Greeted::ForMaintenance,
                _ => Greeted::Strictly,
            };
            let expected = PeerIdentity::Tailscale("host-fixture".to_owned().try_into().unwrap());
            let known = Known::pinning(pins.clone());
            let prepared =
                prepare_known(client, Some(&expected), None, deadline, greeted, known).await?;
            match what {
                Asking::Status => {
                    let response = prepared.request(Operation::Status, deadline).await?;
                    response.observed().await.map(drop)
                }
                Asking::Apps => {
                    let is_pinned = prepared.is_pinned();
                    let response = prepared.request(Operation::Apps, deadline).await;
                    apps_answer(response, is_pinned).await.map(drop)
                }
                Asking::Direct => {
                    let asked = prepared.asking(asking(Transport::Direct, &[]));
                    let response = asked.request(Operation::Desktop, deadline).await?;
                    response.desktop().await.map(drop)
                }
                Asking::Build => {
                    build_of(prepared.maintenance(Ask::Build, deadline).await).map(drop)
                }
                Asking::Update => {
                    update_of(prepared.maintenance(Ask::Update, deadline).await).map(drop)
                }
            }
        };
        tokio::join!(hosting, joining).1
    }

    /// The key pinned for `host-fixture` in `pins`.
    #[cfg(feature = "experimental-lan")]
    async fn pin_of(pins: &std::sync::Arc<dyn crate::pins::Pins>) -> Option<HostKey> {
        pins.pinned("host-fixture").await.unwrap()
    }

    /// A viewer pins the key of a host it reached over Tailscale at the first answer the
    /// host signs, whatever it asked: its status, its apps or a session.
    /// From then on only that key's signature stands for the host's node: a host there that
    /// signs with another key, as another program holding the host's port on that computer
    /// would, or that signs nothing is not believed, and the pin stays as it was. A host that
    /// signs nothing is believed where nothing is pinned, as a host from before the pins, and
    /// pins nothing; but a viewer of any channel but development takes a `direct` session
    /// only from a host that signed its acceptance (docs/direct.md §22.1), and ends an
    /// unsigned one as a protocol error.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn the_first_signed_answer_pins_the_hosts_key_and_only_that_key_stands_for_it_after() {
        let identity = crate::lan::HostIdentity::fixture();
        let key = *identity.public_key();
        let another = crate::lan::HostIdentity::fixture();
        let is_development = rdx_protocol::CHANNEL == "development";
        for asking in [Asking::Status, Asking::Apps, Asking::Direct] {
            let pins: std::sync::Arc<dyn crate::pins::Pins> =
                std::sync::Arc::new(crate::pins::Remembered::default());
            let unsigned = match asking {
                Asking::Direct if !is_development => Err(Error::InvalidProtocol),
                _ => Ok(()),
            };
            assert_eq!(believed(asking, None, &pins).await, unsigned, "{asking:?}");
            assert_eq!(pin_of(&pins).await, None, "{asking:?}");
            assert_eq!(
                believed(asking, Some(&identity), &pins).await,
                Ok(()),
                "{asking:?}"
            );
            assert_eq!(pin_of(&pins).await, Some(key), "{asking:?}");
            assert_eq!(
                believed(asking, Some(&identity), &pins).await,
                Ok(()),
                "{asking:?}"
            );
            for (case, signer) in [("another key", Some(&another)), ("no key", None)] {
                let result = believed(asking, signer, &pins).await;
                assert_eq!(result, Err(Error::TargetMismatch), "{asking:?}: {case}");
                assert_eq!(pin_of(&pins).await, Some(key), "{asking:?}: {case}");
            }
        }
    }

    /// A maintenance request is the frozen frame, which a host from before the pins reads
    /// strictly, so a viewer names its nonce only to a host whose key it pinned, and pins
    /// nothing by it. There only the pinned key's signature over its answer stands for the
    /// host, as for any other answer.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_maintenance_answer_is_believed_by_the_pinned_key_alone() {
        let identity = crate::lan::HostIdentity::fixture();
        let key = *identity.public_key();
        let another = crate::lan::HostIdentity::fixture();
        for asking in [Asking::Build, Asking::Update] {
            let pins: std::sync::Arc<dyn crate::pins::Pins> =
                std::sync::Arc::new(crate::pins::Remembered::default());
            assert_eq!(
                believed(asking, Some(&identity), &pins).await,
                Ok(()),
                "{asking:?}"
            );
            assert_eq!(pin_of(&pins).await, None, "{asking:?}");
            pins.pin("host-fixture", key, Instant::now() + DEADLINE)
                .await;
            assert_eq!(
                believed(asking, Some(&identity), &pins).await,
                Ok(()),
                "{asking:?}"
            );
            for (case, signer) in [("another key", Some(&another)), ("no key", None)] {
                let result = believed(asking, signer, &pins).await;
                assert_eq!(result, Err(Error::TargetMismatch), "{asking:?}: {case}");
            }
            assert_eq!(pin_of(&pins).await, Some(key), "{asking:?}");
        }
    }

    /// Pins that cannot be read believe no host, whatever it is asked and whatever it signs.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn pins_that_cannot_be_read_believe_no_host() {
        let identity = crate::lan::HostIdentity::fixture();
        let pins: std::sync::Arc<dyn crate::pins::Pins> =
            std::sync::Arc::new(crate::pins::Unreadable);
        for asking in EVERY_ASK {
            for signer in [Some(&identity), None] {
                let result = believed(asking, signer, &pins).await;
                assert_eq!(result, Err(Error::TargetMismatch), "{asking:?}");
            }
        }
    }

    /// A "no" a host over Tailscale can answer with, in the tests of which host is believed.
    #[cfg(feature = "experimental-lan")]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum No {
        /// A refusal in place of its hello.
        Refused,
        /// A desktop session while it serves another.
        Busy,
        /// A `direct` session it cannot run.
        Direct,
        /// No list of apps.
        Apps,
        /// No answer at all to an apps request: the connection closed before one.
        AppsClosed,
        /// No maintenance, asked for its build.
        Build,
        /// No maintenance, asked to update.
        Update,
        /// No answer at all to a maintenance request: the connection closed before one.
        Closed,
    }

    /// What a viewer that holds `pins` makes of the host at `host-fixture` when that host
    /// answers `no`, a real host end over a socket pair whose ends have addresses of their own,
    /// which signs with `signer` where it holds one. `Ok` is an answer that the host has no
    /// such thing (apps, or maintenance); every other "no" is the error it ends with.
    #[cfg(feature = "experimental-lan")]
    async fn answered_no(
        no: No,
        signer: Option<&crate::lan::HostIdentity>,
        pins: &std::sync::Arc<dyn crate::pins::Pins>,
    ) -> Result<(), Error> {
        let (client, host) = apart().await;
        let deadline = Instant::now() + DEADLINE;
        let signer = signer.cloned();
        let hosting = async {
            let host = AuthorizedConnection::fixture(host, host_identity());
            if no == No::Refused {
                let refused = Verdict::for_role(host, Role::Host);
                return answer(refused, instance('a'), signer, deadline)
                    .await
                    .map(drop);
            }
            let intent = authenticate_verified_as(host, instance('a'), signer, deadline).await?;
            match (no, intent) {
                (No::Busy, AuthenticatedIntent::Desktop(request)) => request.busy().await,
                (No::Direct, AuthenticatedIntent::Desktop(request)) => {
                    let service = DesktopService::unavailable();
                    request.desktop(&service).await.map(drop)
                }
                (No::Apps | No::Build | No::Update, AuthenticatedIntent::Status(request)) => {
                    request.status(snapshot()).await
                }
                (No::Closed | No::AppsClosed, AuthenticatedIntent::Status(request)) => {
                    drop(request);
                    Ok(())
                }
                (no, _) => panic!("{no:?} was asked as something else"),
            }
        };
        let joining = async {
            let client = AuthorizedConnection::fixture(client, client_identity());
            let greeted = match no {
                No::Build | No::Update | No::Closed => Greeted::ForMaintenance,
                _ => Greeted::Strictly,
            };
            let expected = PeerIdentity::Tailscale("host-fixture".to_owned().try_into().unwrap());
            let known = Known::pinning(pins.clone());
            let prepared =
                prepare_known(client, Some(&expected), None, deadline, greeted, known).await?;
            match no {
                No::Refused => panic!("a refused viewer was greeted"),
                No::Busy | No::Direct => {
                    let transport = match no {
                        No::Direct => Transport::Direct,
                        _ => Transport::Webrtc,
                    };
                    let asked = prepared.asking(asking(transport, &[]));
                    let response = asked.request(Operation::Desktop, deadline).await?;
                    response.desktop().await.map(drop)
                }
                No::Apps | No::AppsClosed => {
                    let is_pinned = prepared.is_pinned();
                    let response = prepared.request(Operation::Apps, deadline).await;
                    match apps_answer(response, is_pinned).await? {
                        AppsAnswer::Unsupported => Ok(()),
                        listed => panic!("no apps were listed as {listed:?}"),
                    }
                }
                No::Build | No::Closed => {
                    match build_of(prepared.maintenance(Ask::Build, deadline).await)? {
                        BuildAnswer::Unsupported => Ok(()),
                        reported => panic!("no build was reported as {reported:?}"),
                    }
                }
                No::Update => match update_of(prepared.maintenance(Ask::Update, deadline).await)? {
                    UpdateAnswer::Unsupported => Ok(()),
                    answered => panic!("no update was answered as {answered:?}"),
                },
            }
        };
        tokio::join!(hosting, joining).1
    }

    /// A host's "no" says what the host is or does as much as a yes, so a viewer that pinned
    /// the host's key believes it only where that key signed it: a refusal in place of the
    /// hello, a busy host, a `direct` session it cannot run, no apps and no maintenance. Another
    /// program holding the host's port on that computer could say any of them, so another key
    /// and no key each end as not that host. A connection closed before any answer to an apps
    /// or maintenance request is not the host's "no" either, but nothing in it says which
    /// computer closed it: a host that stops or a connection that is cut ends the same way, so
    /// it ends as closed. Where nothing is pinned, the "no" of a host that signs nothing
    /// stands, as from a host from before the keys.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_hosts_no_stands_only_where_its_key_signed_it() {
        let identity = crate::lan::HostIdentity::fixture();
        let another = crate::lan::HostIdentity::fixture();
        let said = |no| match no {
            No::Refused => Err(Error::NotPermitted),
            No::Busy => Err(Error::Busy),
            No::Direct => Err(Error::DirectUnavailable),
            No::Apps | No::AppsClosed | No::Build | No::Update | No::Closed => Ok(()),
        };
        let every_no = [
            No::Refused,
            No::Busy,
            No::Direct,
            No::Apps,
            No::AppsClosed,
            No::Build,
            No::Update,
            No::Closed,
        ];
        for no in every_no {
            let unpinned: std::sync::Arc<dyn crate::pins::Pins> =
                std::sync::Arc::new(crate::pins::Remembered::default());
            assert_eq!(answered_no(no, None, &unpinned).await, said(no), "{no:?}");
            let pinned: std::sync::Arc<dyn crate::pins::Pins> =
                std::sync::Arc::new(crate::pins::Remembered::default());
            let key = *identity.public_key();
            pinned
                .pin("host-fixture", key, Instant::now() + DEADLINE)
                .await;
            // Nothing signs a connection that closed before any answer.
            let is_closed = matches!(no, No::Closed | No::AppsClosed);
            let signed = if is_closed {
                Err(Error::Closed)
            } else {
                said(no)
            };
            let by_pinned_key = answered_no(no, Some(&identity), &pinned).await;
            assert_eq!(by_pinned_key, signed, "{no:?}");
            let unsigned = if is_closed {
                Err(Error::Closed)
            } else {
                Err(Error::TargetMismatch)
            };
            for (case, signer) in [("another key", Some(&another)), ("no key", None)] {
                let result = answered_no(no, signer, &pinned).await;
                assert_eq!(result, unsigned, "{no:?}: {case}");
            }
        }
    }

    /// A viewer that pinned a host's key goes past an address where the answer did not prove
    /// to be that host, as another program holding that address on the host's computer would
    /// answer, and asks the host at its next address by the same deadline. Where no address is
    /// the host's, or the next one gives no answer, it ends as not that host. An update is the
    /// exception: the request starts it, and the host that answered may be the one whose key
    /// changed, so an update is asked at one address only.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_viewer_goes_past_an_address_that_is_not_the_host_to_its_next() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let identity = crate::lan::HostIdentity::fixture();
        let another = crate::lan::HostIdentity::fixture();
        // What listens at each of the host's two addresses: an end that signs with this
        // key, or nothing.
        let host = Some(&identity);
        let other = Some(&another);
        let status = Request::Status(StatusCheck::Listing);
        let build = Request::Maintenance(Ask::Build);
        let update = Request::Maintenance(Ask::Update);
        for (request, ends, expected, asked) in [
            (status, [other, host], Ok(()), 2),
            (status, [host, other], Ok(()), 1),
            (status, [other, other], Err(Error::TargetMismatch), 2),
            (status, [other, None], Err(Error::TargetMismatch), 1),
            (build, [other, host], Ok(()), 2),
            (update, [other, host], Err(Error::TargetMismatch), 1),
            (update, [host, other], Ok(()), 1),
        ] {
            let is_host =
                |end: &crate::lan::HostIdentity| end.public_key() == identity.public_key();
            let case = format!("{request:?} {:?}", ends.map(|end| end.map(is_host)));
            let pins: std::sync::Arc<dyn crate::pins::Pins> =
                std::sync::Arc::new(crate::pins::Remembered::default());
            let key = *identity.public_key();
            pins.pin("host-fixture", key, Instant::now() + DEADLINE)
                .await;
            let mut addresses = Vec::new();
            let mut hosts = tokio::task::JoinSet::new();
            for end in ends {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                addresses.push(listener.local_addr().unwrap());
                // Nothing listens at an address whose listener is dropped.
                let Some(signer) = end.cloned() else { continue };
                hosts.spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let host = AuthorizedConnection::fixture(stream, host_identity());
                    let deadline = Instant::now() + DEADLINE;
                    let intent =
                        authenticate_verified_as(host, instance('a'), Some(signer), deadline);
                    let Ok(AuthenticatedIntent::Status(request)) = intent.await else {
                        return;
                    };
                    let _ = match request.maintenance() {
                        Some(Ask::Build) => request.build(maintenance::tests::report()).await,
                        Some(Ask::Update) => request.update(UpdateAnswer::Started).await,
                        None => request.status(snapshot()).await,
                    };
                });
            }
            let expected_node =
                PeerIdentity::Tailscale("host-fixture".to_owned().try_into().unwrap());
            let prepare = |left: Vec<SocketAddr>, deadline: Instant| {
                let (pins, expected_node) = (pins.clone(), expected_node.clone());
                async move {
                    let stream = TcpStream::connect(left[0]).await.map_err(|_| Error::Io)?;
                    let client = AuthorizedConnection::fixture(stream, client_identity());
                    let known = Known::pinning(pins);
                    let greeted = request.greeted();
                    prepare_known(client, Some(&expected_node), None, deadline, greeted, known)
                        .await
                }
            };
            let asks = AtomicUsize::new(0);
            let ask = |prepared: PreparedAdmission, deadline| {
                asks.fetch_add(1, Ordering::SeqCst);
                async move {
                    match request {
                        Request::Maintenance(Ask::Build) => {
                            build_of(prepared.maintenance(Ask::Build, deadline).await).map(drop)
                        }
                        Request::Maintenance(Ask::Update) => {
                            update_of(prepared.maintenance(Ask::Update, deadline).await).map(drop)
                        }
                        _ => {
                            let response = prepared.request(Operation::Status, deadline).await?;
                            response.observed().await.map(drop)
                        }
                    }
                }
            };
            let deadline = Instant::now() + DEADLINE;
            let result = past_others(request, addresses, deadline, prepare, ask).await;
            assert_eq!(result, expected, "{case}");
            assert_eq!(asks.load(Ordering::SeqCst), asked, "{case}");
            hosts.abort_all();
        }
    }

    /// A host whose key this computer pinned and that moved to a later session protocol, as
    /// one does while its owner updates the computers one at a time, greets a status check with
    /// a hello this side cannot read, which is not the pinned host's. Its maintenance greeting
    /// is frozen, so asked which build it runs it answers, signed by the pinned key over this
    /// request's nonce and this viewer's address, and is believed: that is what tells another
    /// version of the host from another computer.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_host_of_a_later_protocol_is_believed_by_its_signed_build() {
        let identity = crate::lan::HostIdentity::fixture();
        let pins: std::sync::Arc<dyn crate::pins::Pins> =
            std::sync::Arc::new(crate::pins::Remembered::default());
        let key = *identity.public_key();
        pins.pin("host-fixture", key, Instant::now() + DEADLINE)
            .await;
        let mut later = hello();
        later["version"] = serde_json::json!(VERSION + 1);
        let expected = PeerIdentity::Tailscale("host-fixture".to_owned().try_into().unwrap());
        for greeted in [Greeted::Strictly, Greeted::ForMaintenance] {
            let (client, mut host) = apart().await;
            let viewer = host.peer_addr().unwrap().ip();
            let deadline = Instant::now() + DEADLINE;
            let hosting = async {
                write_packet(&mut host, &later).await.unwrap();
                let Ok(asked) = read_packet::<serde_json::Value>(&mut host).await else {
                    return;
                };
                let signed = Signed {
                    nodes: ["host-fixture", "client-fixture"],
                    nonce: serde_json::from_value(asked["viewer_nonce"].clone()).unwrap(),
                    address: viewer,
                };
                let build = serde_json::json!({
                    "kind": "build", "version": VERSION + 1, "session": vec![7; 32],
                    "host_instance": "a".repeat(64),
                    "build": serde_json::to_value(maintenance::tests::report()).unwrap(),
                    "host_key": STANDARD.encode(key),
                    "host_key_signature": signature_by(&identity, &signed),
                });
                write_packet(&mut host, &build).await.unwrap();
            };
            let asking = async {
                let client = AuthorizedConnection::fixture(client, client_identity());
                let known = Known::pinning(pins.clone());
                let prepared =
                    prepare_known(client, Some(&expected), None, deadline, greeted, known).await?;
                build_of(prepared.maintenance(Ask::Build, deadline).await)
            };
            let heard = tokio::join!(hosting, asking).1;
            let reported = match greeted {
                Greeted::Strictly => Err(Error::TargetMismatch),
                Greeted::ForMaintenance => Ok(BuildAnswer::Reported(Box::new(
                    maintenance::tests::report(),
                ))),
            };
            assert_eq!(heard, reported, "{greeted:?}");
        }
    }

    /// What a pinned host's signature in a test is over, besides the session and instance of
    /// `hello`.
    #[cfg(feature = "experimental-lan")]
    struct Signed {
        nodes: [&'static str; 2],
        nonce: [u8; 32],
        address: IpAddr,
    }

    /// The two addresses of the host's end of a connection: the viewer's as the host sees it,
    /// and the host's own.
    #[cfg(feature = "experimental-lan")]
    #[derive(Clone, Copy)]
    struct Ends {
        viewer: IpAddr,
        host: IpAddr,
    }

    /// The signature `by` makes over what `signed` says, as `host_key_signature` carries it.
    #[cfg(feature = "experimental-lan")]
    fn signature_by(by: &crate::lan::HostIdentity, signed: &Signed) -> serde_json::Value {
        let signature = by.sign(&Acceptance {
            session: &[7; 32],
            host_instance: &"a".repeat(64),
            host_node: signed.nodes[0],
            viewer_node: signed.nodes[1],
            viewer_nonce: &signed.nonce,
            viewer_address: signed.address,
        });
        serde_json::Value::from(STANDARD.encode(signature.unwrap()))
    }

    /// What a viewer that pins `pin` makes of a host that says `hello` and then `reply` to its
    /// request, over two ends with addresses of their own. The reply is given the request
    /// and the host's two addresses. A viewer that makes no session lets go of the connection.
    #[cfg(feature = "experimental-lan")]
    async fn pinned_answered(
        pin: HostKey,
        hello: serde_json::Value,
        reply: impl FnOnce(&serde_json::Value, Ends) -> serde_json::Value,
    ) -> Result<Session, Error> {
        let (client, mut host) = apart().await;
        let ends = Ends {
            viewer: host.peer_addr().unwrap().ip(),
            host: host.local_addr().unwrap().ip(),
        };
        let deadline = Instant::now() + DEADLINE;
        let hosting = async {
            write_packet(&mut host, &hello).await.unwrap();
            // A viewer that was refused asks for nothing.
            if let Ok(request) = read_packet::<serde_json::Value>(&mut host).await {
                write_packet(&mut host, &reply(&request, ends))
                    .await
                    .unwrap();
            }
            host
        };
        let joining = pinned_over(client, pin, Features::default(), deadline);
        let (mut host, joined) = tokio::join!(hosting, joining);
        if joined.is_err() {
            let is_closed = !matches!(host.read(&mut [0]).await, Ok(read) if read > 0);
            assert!(is_closed);
        }
        joined
    }

    /// A viewer with no Tailscale of its own to ask takes the nodes of the hello as claimed,
    /// and joins only where the acceptance carries the pinned key with that key's signature
    /// over them, its own nonce and its own address. Each of these ends the attempt with no
    /// session: a host that holds another key, the pinned key beside another key's signature,
    /// no key, a `webrtc` acceptance, a signature replayed from a request with another nonce,
    /// one made for the host's own address, and a relay: another of the owner's devices that
    /// forwards this viewer's request and the pinned host's answer to it, which names that
    /// device, so that only the address tells it apart here. A refusal in place of the hello
    /// is what the computer said.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_join_takes_only_the_pinned_keys_signature_over_its_own_nonce_and_address() {
        use serde_json::{json, Value};
        use Transport::{Direct, Webrtc};
        let identity = crate::lan::HostIdentity::fixture();
        let pin = *identity.public_key();
        let another = crate::lan::HostIdentity::fixture();
        let text = |bytes: &[u8]| Some(Value::from(STANDARD.encode(bytes)));
        let nonce_of = |request: &Value| {
            serde_json::from_value::<[u8; 32]>(request["viewer_nonce"].clone()).unwrap()
        };
        // What the pinned host signs: the nodes of its hello, the request's nonce and the
        // viewer's address as it sees it.
        let honest = |request: &Value, ends: Ends| Signed {
            nodes: ["host-fixture", "client-fixture"],
            nonce: nonce_of(request),
            address: ends.viewer,
        };
        /// The transport, `host_key` and `host_key_signature` of an acceptance.
        type Fields<'a> =
            Box<dyn Fn(&Value, Ends) -> (Transport, Option<Value>, Option<Value>) + 'a>;
        let accepted = |fields: &Fields<'_>, request: &Value, ends: Ends| {
            let (transport, key, signature) = fields(request, ends);
            let mut frame = json!({
                "kind": "accepted", "version": VERSION, "session": request["session"],
                "transport": transport, "features": [],
            });
            if let Some(key) = key {
                frame["host_key"] = key;
            }
            if let Some(signature) = signature {
                frame["host_key_signature"] = signature;
            }
            frame
        };
        let signed_as = |change: fn(&mut Signed, Ends)| -> Fields<'_> {
            let (honest, identity) = (&honest, &identity);
            Box::new(move |request, ends| {
                let mut signed = honest(request, ends);
                change(&mut signed, ends);
                (Direct, text(&pin), Some(signature_by(identity, &signed)))
            })
        };

        let pinned_host = signed_as(|_, _| {});
        let joined = pinned_answered(pin, hello(), |request, ends| {
            accepted(&pinned_host, request, ends)
        })
        .await;
        assert_eq!(settled(&joined), Ok((Direct, Vec::new(), Some(pin))));

        let mut relayed_hello = hello();
        relayed_hello["client_node"] = json!("other-fixture");
        let cases: [(&str, Value, Fields<'_>, Error); 8] = [
            (
                "a host that holds another key",
                hello(),
                Box::new(|request, ends| {
                    let signature = signature_by(&another, &honest(request, ends));
                    (Direct, text(another.public_key()), Some(signature))
                }),
                Error::TargetMismatch,
            ),
            (
                "the pinned key beside another key's signature",
                hello(),
                Box::new(|request, ends| {
                    let signature = signature_by(&another, &honest(request, ends));
                    (Direct, text(&pin), Some(signature))
                }),
                Error::TargetMismatch,
            ),
            (
                "no key",
                hello(),
                Box::new(|_, _| (Direct, None, None)),
                Error::InvalidProtocol,
            ),
            (
                "a webrtc acceptance",
                hello(),
                Box::new(|request, ends| {
                    let signature = signature_by(&identity, &honest(request, ends));
                    (Webrtc, text(&pin), Some(signature))
                }),
                Error::InvalidProtocol,
            ),
            (
                "a signature replayed from a request with another nonce",
                hello(),
                signed_as(|signed, _| signed.nonce[0] ^= 1),
                Error::TargetMismatch,
            ),
            (
                "a signature for the host's own address",
                hello(),
                signed_as(|signed, ends| signed.address = ends.host),
                Error::TargetMismatch,
            ),
            (
                "a relay through another of the owner's devices",
                relayed_hello,
                signed_as(|signed, _| {
                    signed.nodes[1] = "other-fixture";
                    signed.address = std::net::Ipv4Addr::new(192, 0, 2, 7).into();
                }),
                Error::TargetMismatch,
            ),
            (
                "an unsigned refusal",
                refused(),
                Box::new(|_, _| (Direct, None, None)),
                Error::TargetMismatch,
            ),
        ];
        for (case, hello, fields, expected) in cases {
            let reply = |request: &Value, ends| accepted(&fields, request, ends);
            let joined = pinned_answered(pin, hello, reply).await;
            assert_eq!(settled(&joined), Err(expected), "{case}");
        }
    }

    /// A pinned host that ends the connection before anything of its hello is what a host
    /// does to a device that is not its owner's: it closed the connection, an answer, which a
    /// phone tells apart from a host that never answered. A connection cut in the middle of
    /// the hello's frame is no such answer, and stays a failure of the connection.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_host_that_closes_before_its_hello_is_told_apart_from_a_cut_connection() {
        for (case, sent, expected) in [
            ("closed before its hello", &[][..], Error::Closed),
            ("cut inside the hello's length", &[0, 0][..], Error::Io),
        ] {
            let (client, mut host) = apart().await;
            host.write_all(sent).await.unwrap();
            drop(host);
            let deadline = Instant::now() + DEADLINE;
            let joined = pinned_over(client, [0; 44], Features::default(), deadline).await;
            assert_eq!(joined.err(), Some(expected), "{case}");
        }
    }

    /// A pinned join with a real host over two ends with addresses of their own: the host
    /// admits the viewer by its access rule as it does every Tailscale peer, and signs its
    /// acceptance as for every `direct` request with a nonce. Both ends then hold the pinned
    /// key and one binding, whose nodes the viewer took from the hello. A viewer that pins
    /// another key and one that joins a host without its key make no session, and a device
    /// that the host refuses hears that it was refused.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_join_holds_the_key_of_the_real_host_that_admitted_it() {
        let identity = crate::lan::HostIdentity::fixture();
        let pin = *identity.public_key();
        let other = *crate::lan::HostIdentity::fixture().public_key();
        let signing = direct_service(&[]).signed_by(identity);
        let unsigned = direct_service(&[]);
        let admitted = |service: &DesktopService, is_granted: bool, pin: HostKey| {
            let service = service.clone();
            async move {
                let (client, host) = apart().await;
                let host = if is_granted {
                    AuthorizedConnection::granted_fixture(host, host_identity())
                } else {
                    AuthorizedConnection::fixture(host, host_identity())
                };
                let verdict = Verdict::for_role(host, Role::Host);
                let deadline = Instant::now() + DEADLINE;
                let hosting = async {
                    match answer(
                        verdict,
                        instance('a'),
                        service.identity().cloned(),
                        deadline,
                    )
                    .await?
                    {
                        AuthenticatedIntent::Desktop(request) => request.desktop(&service).await,
                        AuthenticatedIntent::Status(_) => panic!("expected desktop intent"),
                    }
                };
                let joining = pinned_over(client, pin, Features::default(), deadline);
                tokio::join!(hosting, joining)
            }
        };

        let (host, viewer) = admitted(&signing, true, pin).await;
        let expected: Settled = Ok((Transport::Direct, Vec::new(), Some(pin)));
        assert_eq!(settled(&host), expected);
        assert_eq!(settled(&viewer), expected);
        let binding = viewer.as_ref().unwrap().direct_binding();
        assert!(binding.is_some() && binding == host.as_ref().unwrap().direct_binding());

        for (case, service, is_granted, pin, expected) in [
            (
                "another pinned key",
                &signing,
                true,
                other,
                Error::TargetMismatch,
            ),
            (
                "a host without its key",
                &unsigned,
                true,
                pin,
                Error::InvalidProtocol,
            ),
            (
                "a device the host refuses",
                &signing,
                false,
                pin,
                Error::NotPermitted,
            ),
            (
                "an unsigned refusal for a pinned host",
                &unsigned,
                false,
                pin,
                Error::TargetMismatch,
            ),
            (
                "a refusal signed by another key",
                &signing,
                false,
                other,
                Error::TargetMismatch,
            ),
        ] {
            let (_, viewer) = admitted(service, is_granted, pin).await;
            assert_eq!(settled(&viewer), Err(expected), "{case}");
        }
    }

    /// A pinned viewer asks a real host for its picture as a pinned join asks for a session:
    /// the host admits it by its access rule and signs its answer over the viewer's nonce and
    /// address. The picture is believed only by the pinned key's own signature: a viewer that
    /// pins another key hears not that host, and a host without its key sends a picture
    /// nobody can believe. A device the host refuses hears that it was refused.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_viewer_believes_a_picture_only_by_the_pinned_keys_signature() {
        let identity = crate::lan::HostIdentity::fixture();
        let pin = *identity.public_key();
        let other = *crate::lan::HostIdentity::fixture().public_key();
        let asked = |signer: Option<crate::lan::HostIdentity>, is_granted: bool, pin| async move {
            let (client, host) = apart().await;
            let host = if is_granted {
                AuthorizedConnection::granted_fixture(host, host_identity())
            } else {
                AuthorizedConnection::fixture(host, host_identity())
            };
            let verdict = Verdict::for_role(host, Role::Host);
            let deadline = Instant::now() + DEADLINE;
            let hosting = async {
                match answer(verdict, instance('a'), signer, deadline).await {
                    Ok(AuthenticatedIntent::Status(request)) => {
                        request.thumbnail(jpeg(64)).await.unwrap()
                    }
                    Ok(AuthenticatedIntent::Desktop(_)) => panic!("expected a thumbnail"),
                    Err(_) => {}
                }
            };
            let asking = thumbnail_pinned_over(client, pin, deadline);
            tokio::join!(hosting, asking).1
        };

        let picture = asked(Some(identity.clone()), true, pin).await;
        assert_eq!(picture, Ok(ThumbnailAnswer::Picture(jpeg(64))));
        for (case, signer, is_granted, pin, expected) in [
            (
                "another pinned key",
                Some(&identity),
                true,
                other,
                Error::TargetMismatch,
            ),
            (
                "a host without its key",
                None,
                true,
                pin,
                Error::InvalidProtocol,
            ),
            (
                "a device the host refuses",
                Some(&identity),
                false,
                pin,
                Error::NotPermitted,
            ),
        ] {
            let answered = asked(signer.cloned(), is_granted, pin).await;
            assert_eq!(answered, Err(expected), "{case}");
        }
    }

    /// A pinned mobile viewer (using `AuthorizedConnection::pinned`) verifies host-key signatures
    /// on "no" answers (`Busy`, `Unavailable`), maps unreadable/oversized frames to
    /// `TargetMismatch`, and reports `Error::Closed` (never `Unsupported`) on thumbnail close.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_mobile_viewer_verifies_signatures_on_no_answers_and_close() {
        use serde_json::{json, Value};
        let identity = crate::lan::HostIdentity::fixture();
        let pin = *identity.public_key();
        let other = crate::lan::HostIdentity::fixture();
        let signed =
            |signer: &crate::lan::HostIdentity, kind: &str, request: &Value, ends: Ends| {
                let nonce =
                    serde_json::from_value::<[u8; 32]>(request["viewer_nonce"].clone()).unwrap();
                let sig = signature_by(
                    signer,
                    &Signed {
                        nodes: ["host-fixture", "client-fixture"],
                        nonce,
                        address: ends.viewer,
                    },
                );
                json!({
                    "kind": kind,
                    "version": VERSION,
                    "session": request["session"],
                    "host_key": STANDARD.encode(signer.public_key()),
                    "host_key_signature": sig,
                })
            };
        let unsigned = |kind: &str, request: &Value| {
            json!({
                "kind": kind,
                "version": VERSION,
                "session": request["session"],
            })
        };

        // Signed Busy/Unavailable from the pinned key are believed.
        let busy = pinned_answered(pin, hello(), |req, ends| {
            signed(&identity, "busy", req, ends)
        })
        .await;
        assert_eq!(settled(&busy), Err(Error::Busy));
        let unavailable = pinned_answered(pin, hello(), |req, ends| {
            signed(&identity, "unavailable", req, ends)
        })
        .await;
        assert_eq!(settled(&unavailable), Err(Error::DirectUnavailable));

        // Unsigned or wrong-key Busy/Unavailable are rejected as TargetMismatch.
        for kind in ["busy", "unavailable"] {
            let got = pinned_answered(pin, hello(), |req, _| unsigned(kind, req)).await;
            assert_eq!(settled(&got), Err(Error::TargetMismatch), "unsigned {kind}");
        }
        for kind in ["busy", "unavailable"] {
            let got =
                pinned_answered(pin, hello(), |req, ends| signed(&other, kind, req, ends)).await;
            assert_eq!(
                settled(&got),
                Err(Error::TargetMismatch),
                "wrong-key {kind}"
            );
        }

        // Malformed / oversized frames map to TargetMismatch for a pinned mobile viewer.
        for (case, raw) in [
            ("invalid protocol frame", {
                let mut frame = 3u32.to_be_bytes().to_vec();
                frame.extend_from_slice(b"bad");
                frame
            }),
            (
                "oversized frame",
                ((MAX_PACKET as u32) + 1).to_be_bytes().to_vec(),
            ),
        ] {
            let (client, mut host) = apart().await;
            let deadline = Instant::now() + DEADLINE;
            let hosting = async {
                write_packet(&mut host, &hello()).await.unwrap();
                let _ = read_packet::<Value>(&mut host).await.unwrap();
                host.write_all(&raw).await.unwrap();
                host
            };
            let (_, joined) = tokio::join!(
                hosting,
                pinned_over(client, pin, Features::default(), deadline)
            );
            assert_eq!(settled(&joined), Err(Error::TargetMismatch), "{case}");
        }

        // Thumbnail: signed Unavailable -> Unsupported; unsigned/wrong-key -> TargetMismatch;
        // abrupt close after request -> Error::Closed (not Unsupported).
        let ask_thumbnail = |mode: &'static str| {
            let identity = identity.clone();
            let other = other.clone();
            async move {
                let (client, mut host) = apart().await;
                let ends = Ends {
                    viewer: host.peer_addr().unwrap().ip(),
                    host: host.local_addr().unwrap().ip(),
                };
                let deadline = Instant::now() + DEADLINE;
                let hosting = async {
                    write_packet(&mut host, &hello()).await.unwrap();
                    let req = read_packet::<Value>(&mut host).await.unwrap();
                    match mode {
                        "signed" => {
                            write_packet(&mut host, &signed(&identity, "unavailable", &req, ends))
                                .await
                                .unwrap()
                        }
                        "unsigned" => write_packet(&mut host, &unsigned("unavailable", &req))
                            .await
                            .unwrap(),
                        "wrong-key" => {
                            write_packet(&mut host, &signed(&other, "unavailable", &req, ends))
                                .await
                                .unwrap()
                        }
                        "close" => drop(host),
                        _ => unreachable!(),
                    }
                };
                let asking = thumbnail_pinned_over(client, pin, deadline);
                tokio::join!(hosting, asking).1
            }
        };
        assert_eq!(
            ask_thumbnail("signed").await,
            Ok(ThumbnailAnswer::Unsupported)
        );
        assert_eq!(ask_thumbnail("unsigned").await, Err(Error::TargetMismatch));
        assert_eq!(ask_thumbnail("wrong-key").await, Err(Error::TargetMismatch));
        assert_eq!(ask_thumbnail("close").await, Err(Error::Closed));
    }

    /// A pinned join dials only a Tailscale address on the RDX port, as a join at an observed
    /// address does, and so does a pinned thumbnail request: any other route is refused
    /// before anything is dialed.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_pinned_join_or_thumbnail_dials_only_a_tailscale_address_on_the_rdx_port() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        let pin = *crate::lan::HostIdentity::fixture().public_key();
        let tailnet_v4 = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2));
        let tailnet_v6 = IpAddr::V6(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 2));
        let tunnels = [IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))];
        for route in [
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), PUBLIC_PORT),
            SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), PUBLIC_PORT),
            SocketAddr::new(
                Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2).into(),
                PUBLIC_PORT,
            ),
            SocketAddr::new(tailnet_v4, PUBLIC_PORT + 1),
            SocketAddr::new(tailnet_v6, 80),
        ] {
            let joined =
                Session::connect_desktop_pinned(route, pin, &tunnels, Features::default()).await;
            assert_eq!(settled(&joined), Err(Error::Unauthorized), "{route}");
            let pictured = Session::query_thumbnail_pinned(route, pin, &tunnels).await;
            assert_eq!(pictured, Err(Error::Unauthorized), "{route}");
        }
    }

    /// The address a pinned join leaves from is the one the host signs, so it must be one of
    /// the addresses the caller lists for its tunnels, and in Tailscale's ranges. An address
    /// in those ranges that no listed tunnel holds, a tunnel's address outside them (another
    /// VPN) and loopback are not.
    #[cfg(feature = "experimental-lan")]
    #[test]
    fn a_pinned_join_leaves_only_from_a_tailscale_address_of_a_tunnel() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        let tailnet = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1));
        let tailnet_v6 = IpAddr::V6(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1));
        let vpn = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let tunnels = [tailnet, tailnet_v6, vpn];
        let mapped = IpAddr::V6(Ipv4Addr::new(100, 64, 0, 1).to_ipv6_mapped());
        for (local, is_allowed) in [
            (tailnet, true),
            (tailnet_v6, true),
            (mapped, true),
            (IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)), false),
            (vpn, false),
            (IpAddr::V4(Ipv4Addr::LOCALHOST), false),
        ] {
            assert_eq!(is_tunnel_address(local, &tunnels), is_allowed, "{local}");
        }
        assert!(!is_tunnel_address(tailnet, &[]));
    }
}

#[cfg(all(test, feature = "experimental-lan"))]
mod lan_ack_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    struct PendingFixture {
        request: PendingRequest,
        peer: AuthorizedConnection,
        session: [u8; 32],
        cancel_host: Box<dyn Fn() + Send>,
        cancel_helper: Box<dyn Fn() + Send>,
    }
    async fn pending(lifetime: Duration) -> PendingFixture {
        pending_offering(lifetime, CURRENT, CURRENT).await
    }
    use crate::lan::session::{ALPN, NAME_ALPN, PLATFORM_ALPN};
    const CURRENT: &[&[u8]] = crate::lan::session::ALPNS;
    // Every generation of peer by the session ALPNs it offers, spelled out so that each one
    // stays tested whatever the current list is.
    const OLDER: &[&[u8]] = &[ALPN];
    const PLATFORM: &[&[u8]] = &[PLATFORM_ALPN, ALPN];
    const NAMED: &[&[u8]] = &[NAME_ALPN, PLATFORM_ALPN, ALPN];
    async fn pending_offering(
        lifetime: Duration,
        host: &[&'static [u8]],
        helper: &[&'static [u8]],
    ) -> PendingFixture {
        pending_asking(lifetime, host, helper, direct_request()).await
    }
    /// What every helper of these tests asks unless a test says otherwise: a `direct` session
    /// with no features, the only kind a host runs.
    fn direct_request() -> DesktopRequest {
        DesktopRequest {
            transport: Transport::Direct,
            features: Features::default(),
        }
    }
    /// As `pending_offering`, for a helper whose desktop request asks for `asked`.
    async fn pending_asking(
        lifetime: Duration,
        host: &[&'static [u8]],
        helper: &[&'static [u8]],
        asked: DesktopRequest,
    ) -> PendingFixture {
        let pair = crate::lan::session::authorized_pair_fixture_offering(host, helper).await;
        let mut peer = pair.helper;
        let (accepted, session) =
            authenticate_asking(pair.host, &mut peer, lifetime, asked, None).await;
        let AuthenticatedIntent::Desktop(request) = accepted.unwrap() else {
            panic!("expected desktop");
        };
        PendingFixture {
            request,
            peer,
            session,
            cancel_host: pair.cancel_host,
            cancel_helper: pair.cancel_helper,
        }
    }
    /// What the host makes of a desktop request for `asked` that `peer` sends it with
    /// `viewer_nonce`, and the session the host's hello named.
    async fn authenticate_asking(
        host: AuthorizedConnection,
        peer: &mut AuthorizedConnection,
        lifetime: Duration,
        asked: DesktopRequest,
        viewer_nonce: Option<[u8; 32]>,
    ) -> (Result<AuthenticatedIntent, Error>, [u8; 32]) {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let deadline = Instant::now() + lifetime;
        let client = async {
            let AdmissionMessage::Hello {
                version: VERSION,
                session,
                host_node,
                host_instance,
                ..
            } = read_packet(&mut *peer).await.unwrap()
            else {
                panic!("expected hello");
            };
            write_packet(
                &mut *peer,
                &AdmissionMessage::Request {
                    version: VERSION,
                    session,
                    operation: Operation::Desktop,
                    host_node,
                    host_instance,
                    transport: Some(asked.transport),
                    features: Some(asked.features.clone()),
                    viewer_nonce,
                },
            )
            .await
            .unwrap();
            session
        };
        tokio::join!(authenticate_verified(host, instance, deadline), client)
    }
    fn response(
        stream: AuthorizedConnection,
        session: [u8; 32],
        message: AdmissionMessage,
        operation: Operation,
        deadline: Instant,
    ) -> AdmissionResponse {
        AdmissionResponse {
            identity: stream.identity().clone(),
            stream,
            instance: "a".repeat(64).parse().unwrap(),
            session,
            message,
            operation,
            asked: direct_request(),
            viewer_nonce: None,
            deadline,
            viewer_name: None,
            known: Known::default(),
        }
    }
    /// As `accept` of the Tailscale tests: a host that runs `direct` sessions and honours no
    /// feature.
    async fn accept(request: PendingRequest) -> Result<Session, Error> {
        request
            .desktop(&DesktopService::with_direct(Features::default()))
            .await
    }
    /// A connection made over the maintenance ALPN carries the maintenance exchange and
    /// nothing else: a helper that proved its pairing over it and asks for a desktop session
    /// or a status is turned away before either is answered. The very same requests over a
    /// session ALPN come to the host as what they ask, so it is the maintenance ALPN that
    /// turns them away. Maintenance is answered over either, as over Tailscale.
    #[tokio::test]
    async fn the_maintenance_alpn_carries_maintenance_alone() {
        use crate::lan::session::MAINT_ALPN;
        #[derive(Debug, PartialEq)]
        enum Came {
            Maintenance,
            Status,
            Desktop,
            TurnedAway,
        }
        let maintenance_only = &[MAINT_ALPN][..];
        for (alpns, operation, expected) in [
            (maintenance_only, Some(Operation::Desktop), Came::TurnedAway),
            (maintenance_only, Some(Operation::Status), Came::TurnedAway),
            (maintenance_only, None, Came::Maintenance),
            (CURRENT, Some(Operation::Desktop), Came::Desktop),
            (CURRENT, Some(Operation::Status), Came::Status),
            (CURRENT, None, Came::Maintenance),
        ] {
            let asked = operation.map(|operation| serde_json::to_string(&operation).unwrap());
            let case = format!("{asked:?} over {}", String::from_utf8_lossy(alpns[0]));
            let pair = crate::lan::session::authorized_pair_fixture_offering(alpns, alpns).await;
            let mut peer = pair.helper;
            let instance: HostInstance = "a".repeat(64).parse().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let asking = async {
                let hello: serde_json::Value = read_packet(&mut peer).await.unwrap();
                let mut request = serde_json::json!({
                    "kind": "maintenance", "version": VERSION, "session": hello["session"],
                    "host_node": hello["host_node"], "host_instance": hello["host_instance"],
                    "ask": "build",
                });
                if let Some(operation) = operation {
                    request = serde_json::json!({
                        "kind": "request", "version": VERSION, "session": hello["session"],
                        "operation": operation, "host_node": hello["host_node"],
                        "host_instance": hello["host_instance"],
                    });
                    if operation == Operation::Desktop {
                        request["transport"] = "webrtc".into();
                        request["features"] = serde_json::json!([]);
                    }
                }
                write_packet(&mut peer, &request).await.unwrap();
            };
            let (intent, ()) =
                tokio::join!(authenticate_verified(pair.host, instance, deadline), asking);
            let came = match intent {
                Ok(AuthenticatedIntent::Status(request)) => match request.maintenance() {
                    Some(Ask::Build) => Came::Maintenance,
                    Some(Ask::Update) => panic!("{case}: asked for an update"),
                    None => Came::Status,
                },
                Ok(AuthenticatedIntent::Desktop(_)) => Came::Desktop,
                Err(Error::InvalidProtocol) => Came::TurnedAway,
                Err(error) => panic!("{case}: {error:?}"),
            };
            assert_eq!(came, expected, "{case}");
        }
    }
    #[tokio::test]
    async fn closed_peer_or_prequeued_ack_cannot_be_accepted() {
        for prequeue in [false, true] {
            let mut fixture = pending(Duration::from_secs(1)).await;
            if prequeue {
                write_packet(
                    &mut fixture.peer,
                    &AdmissionMessage::LanAcknowledged {
                        version: VERSION,
                        session: fixture.session,
                        challenge: fixture.session,
                        viewer_name: None,
                    },
                )
                .await
                .unwrap();
            }
            drop(fixture.peer);
            assert!(matches!(
                accept(fixture.request).await,
                Err(Error::Io | Error::InvalidProtocol)
            ));
        }
    }
    #[tokio::test]
    async fn wrong_or_malformed_final_ack_is_rejected_before_session() {
        for invalid in [
            "session",
            "challenge",
            "version",
            "reflected",
            "extra",
            "duplicate",
            "zero_length",
            "oversized",
            "truncated",
        ] {
            let mut fixture = pending(Duration::from_secs(1)).await;
            let accepting = tokio::spawn(accept(fixture.request));
            let AdmissionMessage::LanAccepted {
                version: VERSION,
                session,
                challenge,
                ..
            } = read_packet(&mut fixture.peer).await.unwrap()
            else {
                panic!("expected LAN accepted");
            };
            assert_ne!(challenge, [0; 32]);
            assert_eq!(session, fixture.session);
            let mut ack = serde_json::json!({"kind":"lan_acknowledged","version":VERSION,"session":session,"challenge":challenge});
            match invalid {
                "session" => ack["session"] = serde_json::json!([0; 32].as_slice()),
                "challenge" => ack["challenge"] = serde_json::json!([0; 32].as_slice()),
                "version" => ack["version"] = 0.into(),
                "reflected" => ack["kind"] = "lan_accepted".into(),
                "extra" => ack["unknown"] = true.into(),
                _ => {}
            }
            match invalid {
                "zero_length" => fixture.peer.write_u32(0).await.unwrap(),
                "oversized" => fixture.peer.write_u32(MAX_PACKET as u32 + 1).await.unwrap(),
                "truncated" => {
                    fixture.peer.write_u32(100).await.unwrap();
                    fixture.peer.write_all(b"{").await.unwrap();
                }
                "duplicate" => {
                    let bytes = serde_json::to_string(&ack).unwrap();
                    let bytes = format!(
                        "{},\"challenge\":{}}}",
                        bytes.strip_suffix('}').unwrap(),
                        serde_json::to_string(&challenge).unwrap()
                    );
                    fixture.peer.write_u32(bytes.len() as u32).await.unwrap();
                    fixture.peer.write_all(bytes.as_bytes()).await.unwrap();
                }
                _ => write_packet(&mut fixture.peer, &ack).await.unwrap(),
            }
            fixture.peer.flush().await.unwrap();
            if invalid == "truncated" {
                drop(fixture.peer);
            }
            let result = tokio::time::timeout(Duration::from_secs(1), accepting)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    result,
                    Err(Error::InvalidProtocol | Error::LimitExceeded | Error::Io)
                ),
                "invalid ack case {invalid}"
            );
        }
    }
    #[tokio::test]
    async fn missing_ack_and_cancelled_host_cannot_extend_admission() {
        for cancel in [false, true] {
            let mut fixture = pending(Duration::from_millis(150)).await;
            let started = Instant::now();
            let accepting = tokio::spawn(accept(fixture.request));
            assert!(matches!(
                read_packet::<AdmissionMessage>(&mut fixture.peer)
                    .await
                    .unwrap(),
                AdmissionMessage::LanAccepted { .. }
            ));
            if cancel {
                (fixture.cancel_host)();
            }
            let result = tokio::time::timeout(Duration::from_secs(1), accepting)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                result,
                Err(Error::Unauthorized | Error::HandshakeTimeout)
            ));
            assert!(started.elapsed() < Duration::from_secs(1));
        }
    }
    #[tokio::test]
    async fn helper_cancellation_before_ack_closes_host_acceptance() {
        let mut fixture = pending(Duration::from_secs(1)).await;
        let accepting = tokio::spawn(accept(fixture.request));
        let message = read_packet(&mut fixture.peer).await.unwrap();
        (fixture.cancel_helper)();
        let result = response(
            fixture.peer,
            fixture.session,
            message,
            Operation::Desktop,
            Instant::now() + Duration::from_secs(1),
        )
        .desktop()
        .await;
        assert!(matches!(result, Err(Error::Unauthorized)));
        assert!(matches!(accepting.await.unwrap(), Err(Error::Io)));
    }
    #[tokio::test]
    async fn client_rejects_downgrade_wrong_operation_and_expired_buffered_response() {
        for invalid in ["legacy", "zero_challenge", "status", "expired"] {
            let pair = crate::lan::session::authorized_pair_fixture().await;
            let message = if invalid == "legacy" {
                AdmissionMessage::Accepted {
                    version: VERSION,
                    session: [7; 32],
                    transport: Transport::Direct,
                    features: Features::default(),
                    host_key: None,
                    host_key_signature: None,
                }
            } else {
                AdmissionMessage::LanAccepted {
                    version: VERSION,
                    session: [7; 32],
                    challenge: if invalid == "zero_challenge" {
                        [0; 32]
                    } else {
                        [9; 32]
                    },
                    transport: Transport::Direct,
                    features: Features::default(),
                    host_platform: None,
                }
            };
            let operation = if invalid == "status" {
                Operation::Status
            } else {
                Operation::Desktop
            };
            let deadline = if invalid == "expired" {
                Instant::now()
            } else {
                Instant::now() + Duration::from_secs(1)
            };
            let result = response(pair.helper, [7; 32], message, operation, deadline)
                .desktop()
                .await;
            assert!(matches!(
                result,
                Err(Error::InvalidProtocol | Error::HandshakeTimeout)
            ));
        }
    }
    #[tokio::test]
    async fn a_refusal_is_not_a_frame_of_the_lan_protocol() {
        let pair = crate::lan::session::authorized_pair_fixture().await;
        let mut host = pair.host;
        let identity = host.identity().clone();
        // It names both ends as the helper knows them, so only the transport is against it.
        let refused = AdmissionMessage::Refused {
            version: VERSION,
            host_node: identity.local_node,
            client_node: identity.remote_node,
            host_key: None,
            host_key_signature: None,
        };
        write_packet(&mut host, &refused).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let result = prepare_verified(pair.helper, None, None, deadline).await;
        assert!(matches!(result, Err(Error::InvalidProtocol)));
    }
    #[tokio::test]
    async fn tailscale_rejects_each_lan_only_final_frame() {
        for message in [
            AdmissionMessage::LanAccepted {
                version: VERSION,
                session: [7; 32],
                challenge: [9; 32],
                transport: Transport::Webrtc,
                features: Features::default(),
                host_platform: Some(crate::PeerPlatform::Macos),
            },
            AdmissionMessage::LanAcknowledged {
                version: VERSION,
                session: [7; 32],
                challenge: [9; 32],
                viewer_name: None,
            },
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (peer, accepted) = tokio::join!(
                TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept()
            );
            let stream = AuthorizedConnection::fixture(
                accepted.unwrap().0,
                crate::tailscale::VerifiedConnection {
                    local_node: "host-fixture".into(),
                    remote_node: "helper-fixture".into(),
                },
            );
            assert!(matches!(
                response(
                    stream,
                    [7; 32],
                    message,
                    Operation::Desktop,
                    Instant::now() + Duration::from_secs(1)
                )
                .desktop()
                .await,
                Err(Error::InvalidProtocol)
            ));
            drop(peer);
        }
    }
    #[tokio::test]
    async fn buffered_valid_ack_after_deadline_cannot_create_session_without_timer_wakeup() {
        let mut fixture = pending(Duration::from_millis(150)).await;
        let deadline = fixture.request.deadline;
        fixture.request._expiry.take();
        let accepting = accept(fixture.request);
        tokio::pin!(accepting);
        let message = tokio::select! {
            message = read_packet(&mut fixture.peer) => message.unwrap(),
            _ = &mut accepting => panic!("host completed before acknowledgement"),
        };
        let AdmissionMessage::LanAccepted {
            version: VERSION,
            session,
            challenge,
            ..
        } = message
        else {
            panic!("expected accepted");
        };
        write_packet(
            &mut fixture.peer,
            &AdmissionMessage::LanAcknowledged {
                version: VERSION,
                session,
                challenge,
                viewer_name: None,
            },
        )
        .await
        .unwrap();
        tokio::time::sleep_until(deadline + Duration::from_millis(1)).await;
        assert!(matches!(accepting.await, Err(Error::HandshakeTimeout)));
    }
    #[tokio::test]
    async fn lan_busy_finishes_without_acknowledgement_or_session() {
        let mut fixture = pending(Duration::from_secs(1)).await;
        fixture.request.busy().await.unwrap();
        let message = read_packet(&mut fixture.peer).await.unwrap();
        assert!(matches!(
            response(
                fixture.peer,
                fixture.session,
                message,
                Operation::Desktop,
                Instant::now() + Duration::from_secs(1)
            )
            .desktop()
            .await,
            Err(Error::Busy)
        ));
    }
    struct Admitted {
        /// The host's acceptance as it went over the connection.
        accepted: serde_json::Value,
        host: Session,
        helper: Session,
    }
    impl Admitted {
        async fn close(mut self) {
            self.host.close().await.unwrap();
            self.helper.close().await.unwrap();
        }
    }
    /// What a whole LAN desktop admission came to at each end.
    struct Exchange {
        /// The host's answer to the request as it went over the connection.
        answer: serde_json::Value,
        host: Result<Session, Error>,
        helper: Result<Session, Error>,
    }
    /// A whole LAN desktop admission between a host and a helper that have the given session
    /// ALPNs: the helper reports `name` as its own and asks for `asked`, and the host does
    /// what `service` says.
    async fn exchange(
        host: &[&'static [u8]],
        helper: &[&'static [u8]],
        name: Option<&str>,
        service: DesktopService,
        asked: DesktopRequest,
    ) -> Exchange {
        let lifetime = Duration::from_secs(1);
        let fixture = pending_asking(lifetime, host, helper, asked.clone()).await;
        let (request, mut peer) = (fixture.request, fixture.peer);
        let accepting = tokio::spawn(async move { request.desktop(&service).await });
        let size = peer.read_u32().await.unwrap() as usize;
        let mut bytes = vec![0; size];
        peer.read_exact(&mut bytes).await.unwrap();
        let message = serde_json::from_slice(&bytes).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut answered = response(peer, fixture.session, message, Operation::Desktop, deadline);
        answered.asked = asked;
        let helper = answered
            .with_viewer_name(name.map(str::to_owned))
            .desktop()
            .await;
        Exchange {
            answer: serde_json::from_slice(&bytes).unwrap(),
            host: accepting.await.unwrap(),
            helper,
        }
    }
    /// [`exchange`] for a `direct` session with no features: both ends must come to one.
    async fn admit(
        host: &[&'static [u8]],
        helper: &[&'static [u8]],
        name: Option<&str>,
    ) -> Admitted {
        let service = DesktopService::with_direct(Features::default());
        let (service, asked) = (service, direct_request());
        let exchange = exchange(host, helper, name, service, asked).await;
        Admitted {
            accepted: exchange.answer,
            host: exchange.host.expect("the host refused"),
            helper: exchange.helper.expect("the helper refused"),
        }
    }
    fn features(names: &[&str]) -> Features {
        Features::new(names.iter().map(|name| (*name).to_owned()).collect()).unwrap()
    }

    /// Over LAN the exchange is the one over Tailscale, in the LAN acceptance: a host answers
    /// the asked transport and the asked features it honours, or says in place of accepting
    /// that it has no `direct` session to offer. The TLS connection already proved the host's
    /// key there, so no LAN acceptance carries one, also from a host that holds its identity.
    #[tokio::test]
    async fn a_lan_host_answers_a_direct_request_as_over_tailscale_and_sends_no_key() {
        let asked = || DesktopRequest {
            transport: Transport::Direct,
            features: features(&["viewport", "x-later", "input"]),
        };
        let identity = crate::lan::HostIdentity::fixture();
        let direct = DesktopService::with_direct(features(&["input", "viewport"]));
        let settled = |end: &Result<Session, Error>| {
            let session = end.as_ref().map_err(|error| *error)?;
            let features = session.features().names().to_vec();
            Ok::<_, Error>((session.transport(), features, session.host_key()))
        };

        let served = exchange(CURRENT, CURRENT, None, direct.signed_by(identity), asked()).await;
        let honoured = vec!["viewport".to_owned(), "input".to_owned()];
        let expected = Ok((Transport::Direct, honoured, None));
        assert_eq!(settled(&served.host), expected);
        assert_eq!(settled(&served.helper), expected);
        assert_eq!(served.answer["kind"], "lan_accepted");
        assert_eq!(served.answer["transport"], "direct");
        assert_eq!(
            served.answer["features"],
            serde_json::json!(["viewport", "input"])
        );
        let keys = served.answer.as_object().unwrap();
        assert!(!keys.contains_key("host_key") && !keys.contains_key("host_key_signature"));

        let refused = exchange(
            CURRENT,
            CURRENT,
            None,
            DesktopService::unavailable(),
            asked(),
        )
        .await;
        assert_eq!(refused.answer["kind"], "unavailable");
        assert_eq!(settled(&refused.host), Err(Error::DirectUnavailable));
        assert_eq!(settled(&refused.helper), Err(Error::DirectUnavailable));

        // A nonce asks for the host's signature over an answer over Tailscale, which no LAN
        // answer carries, so a LAN request that names one is no request.
        let pair = crate::lan::session::authorized_pair_fixture().await;
        let mut peer = pair.helper;
        let lifetime = Duration::from_secs(1);
        let nonce = Some([9; 32]);
        let (intent, _) = authenticate_asking(pair.host, &mut peer, lifetime, asked(), nonce).await;
        let refusal = intent.err();
        assert!(
            matches!(refusal, Some(Error::InvalidProtocol)),
            "{refusal:?}"
        );
    }

    /// Over LAN each end makes its binding from the exporter of its own end of the TLS
    /// connection and the two keys that connection pinned. The two ends of one session come
    /// to the same bytes, and those of another session to others.
    #[tokio::test]
    async fn both_ends_of_a_lan_direct_session_hold_the_binding_of_their_one_connection() {
        let asked = || DesktopRequest {
            transport: Transport::Direct,
            features: features(&["input"]),
        };
        let direct = || DesktopService::with_direct(features(&["input"]));
        let bound = |served: &Exchange| {
            let host = served.host.as_ref().unwrap().direct_binding();
            let helper = served.helper.as_ref().unwrap().direct_binding();
            assert!(host.is_some() && host == helper);
            host
        };
        let first = exchange(CURRENT, CURRENT, None, direct(), asked()).await;
        let second = exchange(CURRENT, CURRENT, None, direct(), asked()).await;
        assert!(bound(&first) != bound(&second));
    }

    /// A helper believes a LAN acceptance only when it answers the very request, as over
    /// Tailscale.
    #[tokio::test]
    async fn a_lan_acceptance_that_does_not_answer_the_request_is_rejected_before_session() {
        for (case, transport, names) in [
            ("another transport", Transport::Webrtc, &["input"][..]),
            (
                "a feature nobody asked for",
                Transport::Direct,
                &["input", "viewport"][..],
            ),
        ] {
            let pair = crate::lan::session::authorized_pair_fixture().await;
            let message = AdmissionMessage::LanAccepted {
                version: VERSION,
                session: [7; 32],
                challenge: [9; 32],
                transport,
                features: features(names),
                host_platform: None,
            };
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut answered =
                response(pair.helper, [7; 32], message, Operation::Desktop, deadline);
            answered.asked = DesktopRequest {
                transport: Transport::Direct,
                features: features(&["input"]),
            };
            let result = answered.desktop().await;
            assert!(matches!(result, Err(Error::InvalidProtocol)), "{case}");
        }
    }
    #[tokio::test]
    async fn lan_acceptance_reports_the_host_build_platform_when_both_sides_negotiate_it() {
        let admitted = admit(CURRENT, CURRENT, None).await;
        let expected =
            crate::PeerPlatform::BUILD.expect("hosts build for macOS, Windows, or Linux");
        assert_eq!(
            admitted.accepted["host_platform"],
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(admitted.helper.reported_peer_platform(), Some(expected));
        admitted.close().await;
    }
    #[tokio::test]
    async fn older_peers_never_see_or_send_the_platform_field() {
        for (host, helper) in [(CURRENT, OLDER), (OLDER, CURRENT), (OLDER, OLDER)] {
            let admitted = admit(host, helper, None).await;
            assert_eq!(
                admitted
                    .accepted
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                [
                    "challenge",
                    "features",
                    "kind",
                    "session",
                    "transport",
                    "version"
                ],
                "a helper that did not negotiate the platform rejects the field"
            );
            assert_eq!(admitted.helper.reported_peer_platform(), None);
            admitted.close().await;
        }
    }
    #[tokio::test]
    async fn every_generation_admits_every_other_and_adds_only_what_both_have() {
        let name = "Synthetic viewer";
        let generations = [OLDER, PLATFORM, NAMED];
        for (host_generation, host) in generations.into_iter().enumerate() {
            for (helper_generation, helper) in generations.into_iter().enumerate() {
                let pair = format!("host {host_generation}, helper {helper_generation}");
                let both = host_generation.min(helper_generation);
                // The helper is handed a name every time. Where the connection did not
                // negotiate one it must leave the name out: the host refuses a named
                // acknowledgement there, so being admitted shows it did.
                let admitted = admit(host, helper, Some(name)).await;
                let expected = if both == 2 {
                    Report::Named(name.into())
                } else {
                    Report::NotNegotiated
                };
                assert_eq!(admitted.host.reported_viewer_name(), &expected, "{pair}");
                // A later protocol keeps what the earlier ones carry.
                assert_eq!(
                    admitted.helper.reported_peer_platform(),
                    crate::PeerPlatform::BUILD.filter(|_| both >= 1),
                    "{pair}"
                );
                admitted.close().await;
            }
        }
    }
    /// The keys of the acknowledgement a helper that was handed `name` really puts on the
    /// connection, and the name in it, between a host and a helper with these session ALPNs.
    async fn acknowledgement_sent(
        host: &[&'static [u8]],
        helper: &[&'static [u8]],
        name: Option<&str>,
    ) -> (Vec<String>, serde_json::Value) {
        let mut fixture = pending_offering(Duration::from_secs(1), host, helper).await;
        let accepted = AdmissionMessage::LanAccepted {
            version: VERSION,
            session: fixture.session,
            challenge: [9; 32],
            transport: Transport::Direct,
            features: Features::default(),
            host_platform: None,
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let helper = response(
            fixture.peer,
            fixture.session,
            accepted,
            Operation::Desktop,
            deadline,
        )
        .with_viewer_name(name.map(str::to_owned))
        .desktop()
        .await
        .expect("the helper refused");
        let host = &mut fixture.request.stream;
        let mut bytes = vec![0; host.read_u32().await.unwrap() as usize];
        host.read_exact(&mut bytes).await.unwrap();
        drop(helper);
        let sent: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let keys = sent.as_object().unwrap().keys().cloned().collect();
        (keys, sent["viewer_name"].clone())
    }
    /// An installed host from before names has exactly these keys in its strict frame. The
    /// hosts in these tests are this build behind a shorter ALPN list, which reads a `null`
    /// name as none, so only the bytes themselves show what such a host would be sent.
    const KEYS_BEFORE_NAMES: [&str; 4] = ["challenge", "kind", "session", "version"];
    #[tokio::test]
    async fn a_helper_writes_its_name_only_where_it_was_negotiated() {
        let name = "Synthetic viewer";
        let generations = [OLDER, PLATFORM, NAMED];
        for (host_generation, host) in generations.into_iter().enumerate() {
            for (helper_generation, helper) in generations.into_iter().enumerate() {
                let pair = format!("host {host_generation}, helper {helper_generation}");
                let (keys, sent) = acknowledgement_sent(host, helper, Some(name)).await;
                if host_generation.min(helper_generation) == 2 {
                    assert_eq!(keys.len(), KEYS_BEFORE_NAMES.len() + 1, "{pair}");
                    assert_eq!(sent, name, "{pair}");
                } else {
                    assert_eq!(keys, KEYS_BEFORE_NAMES, "{pair}");
                }
            }
        }
        // A helper that withholds its name leaves the key out there too.
        let (keys, _) = acknowledgement_sent(NAMED, NAMED, None).await;
        assert_eq!(keys, KEYS_BEFORE_NAMES);
    }
    /// What a host makes of a hand-written acknowledgement that carries `viewer_name`, on a
    /// connection whose two sides both have `alpns`.
    async fn acknowledged_with(
        alpns: &[&'static [u8]],
        viewer_name: serde_json::Value,
    ) -> Result<Report, Error> {
        let mut fixture = pending_offering(Duration::from_secs(1), alpns, alpns).await;
        let accepting = tokio::spawn(accept(fixture.request));
        let AdmissionMessage::LanAccepted {
            session, challenge, ..
        } = read_packet(&mut fixture.peer).await.unwrap()
        else {
            panic!("expected LAN accepted");
        };
        let ack = serde_json::json!({
            "kind": "lan_acknowledged", "version": VERSION, "session": session,
            "challenge": challenge, "viewer_name": viewer_name,
        });
        write_packet(&mut fixture.peer, &ack).await.unwrap();
        let session = accepting.await.unwrap()?;
        Ok(session.reported_viewer_name().clone())
    }
    #[tokio::test]
    async fn a_name_on_a_connection_that_did_not_negotiate_it_is_rejected() {
        for alpns in [OLDER, PLATFORM] {
            let result = acknowledged_with(alpns, "Synthetic viewer".into()).await;
            assert_eq!(result, Err(Error::InvalidProtocol));
        }
    }
    #[tokio::test]
    async fn a_reported_name_that_is_not_one_admits_the_computer_without_a_name() {
        let too_long = "x".repeat(peer_name::MAX_CHARS + 1);
        let hostile = [
            "esc\u{1b}[31m",
            "rtl\u{202e}txt",
            "zero\u{200b}width",
            &too_long,
            "",
            " studio-mac",
            "--clear",
        ];
        for name in hostile {
            let report = acknowledged_with(NAMED, name.into()).await;
            assert_eq!(report, Ok(Report::Withheld), "{name:?}");
        }
        let unset = acknowledged_with(NAMED, serde_json::Value::Null).await;
        assert_eq!(unset, Ok(Report::Withheld));
        let named = acknowledged_with(NAMED, "studio-mac".into()).await;
        assert_eq!(named, Ok(Report::Named("studio-mac".into())));
        // A frame whose name is not text is malformed, as any other frame would be.
        for malformed in [serde_json::json!(7), serde_json::json!(["studio-mac"])] {
            let result = acknowledged_with(NAMED, malformed).await;
            assert_eq!(result, Err(Error::InvalidProtocol));
        }
    }
    #[tokio::test]
    async fn platform_on_a_connection_that_did_not_negotiate_it_is_rejected() {
        let pair = crate::lan::session::authorized_pair_fixture_offering(OLDER, OLDER).await;
        let message = AdmissionMessage::LanAccepted {
            version: VERSION,
            session: [7; 32],
            challenge: [9; 32],
            transport: Transport::Direct,
            features: Features::default(),
            host_platform: Some(crate::PeerPlatform::Macos),
        };
        let result = response(
            pair.helper,
            [7; 32],
            message,
            Operation::Desktop,
            Instant::now() + Duration::from_secs(1),
        )
        .desktop()
        .await;
        assert!(matches!(result, Err(Error::InvalidProtocol)));
    }
    #[test]
    fn host_platform_wire_values_are_exact() {
        for (platform, wire) in [
            (crate::PeerPlatform::Macos, "macos"),
            (crate::PeerPlatform::Windows, "windows"),
            (crate::PeerPlatform::Linux, "linux"),
        ] {
            assert_eq!(serde_json::to_value(platform).unwrap(), wire);
        }
        for wire in ["macOS", "ios", ""] {
            let frame = serde_json::json!({"kind":"lan_accepted","version":VERSION,"session":vec![7; 32],"challenge":vec![9; 32],"transport":"webrtc","features":[],"host_platform":wire});
            assert!(
                serde_json::from_value::<AdmissionMessage>(frame).is_err(),
                "{wire}"
            );
        }
        let frame = serde_json::json!({"kind":"lan_accepted","version":VERSION,"session":vec![7; 32],"challenge":vec![9; 32],"transport":"webrtc","features":[],"host_platform":"linux"});
        assert!(matches!(
            serde_json::from_value(frame),
            Ok(AdmissionMessage::LanAccepted {
                host_platform: Some(crate::PeerPlatform::Linux),
                ..
            })
        ));
    }
}
