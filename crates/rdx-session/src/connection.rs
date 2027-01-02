use crate::{
    access::{
        self,
        watch::{AccessWatch, Recheck},
        Denial, GrantedPolicy, Origin, PeerStanding, PeerView, Refusal, Role,
    },
    peer_name::Report,
    tailscale::{Authority, PeerPlatform},
    Error, NodeId,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(all(feature = "host", feature = "experimental-lan"))]
use std::sync::Arc;
use std::{
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
#[cfg(all(feature = "host", feature = "experimental-lan"))]
use tokio::sync::watch;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{timeout_at, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PeerIdentity {
    Tailscale(NodeId),
    #[cfg(feature = "experimental-lan")]
    Lan(Ed25519Spki),
}
#[cfg(feature = "experimental-lan")]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ed25519Spki([u8; 44]);
#[cfg(feature = "experimental-lan")]
impl Ed25519Spki {
    pub fn as_bytes(&self) -> &[u8; 44] {
        &self.0
    }
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if !crate::lan::valid_peer_key(bytes) {
            return Err(Error::Unauthorized);
        }
        Ok(Self(bytes.try_into().map_err(|_| Error::Unauthorized)?))
    }
}
impl PeerIdentity {
    pub(crate) fn node(&self) -> Result<&str, Error> {
        match self {
            Self::Tailscale(node) => Ok(node.as_str()),
            #[cfg(feature = "experimental-lan")]
            Self::Lan(_) => Err(Error::Unauthorized),
        }
    }
}
impl Serialize for PeerIdentity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Tailscale(node) => serializer.serialize_str(node.as_str()),
            #[cfg(feature = "experimental-lan")]
            Self::Lan(key) => {
                #[derive(Serialize)]
                struct Tagged<'a> {
                    lan: &'a [u8],
                }
                Tagged { lan: &key.0 }.serialize(serializer)
            }
        }
    }
}
impl<'de> Deserialize<'de> for PeerIdentity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        enum Wire {
            Node(String),
            #[cfg(feature = "experimental-lan")]
            Lan {
                lan: Vec<u8>,
            },
        }
        match Wire::deserialize(deserializer)? {
            Wire::Node(node) => NodeId::try_from(node)
                .map(Self::Tailscale)
                .map_err(serde::de::Error::custom),
            #[cfg(feature = "experimental-lan")]
            Wire::Lan { lan } => Ed25519Spki::parse(&lan)
                .map(Self::Lan)
                .map_err(serde::de::Error::custom),
        }
    }
}
#[derive(Clone)]
pub(crate) struct ConnectionIdentity {
    pub local_node: PeerIdentity,
    pub remote_node: PeerIdentity,
    /// What Tailscale said of the remote node when the connection was verified: what it
    /// holds, and its name and addresses for a person to read. It stays with the identity for
    /// as long as a session made of the connection lasts. None over LAN, where a pairing says
    /// who the peer is.
    pub tailscale: Option<PeerView>,
}
impl ConnectionIdentity {
    pub(crate) fn is_self_tailscale_peer(&self) -> bool {
        matches!(
            (&self.local_node, &self.remote_node),
            (PeerIdentity::Tailscale(local), PeerIdentity::Tailscale(remote)) if local == remote
        )
    }

    /// Which computer the peer is to this one, for a host's access rule.
    fn origin(&self) -> Origin {
        if self.is_self_tailscale_peer() {
            Origin::ThisComputer
        } else {
            Origin::AnotherDevice
        }
    }
}
impl TryFrom<crate::tailscale::VerifiedConnection> for ConnectionIdentity {
    type Error = Error;
    fn try_from(identity: crate::tailscale::VerifiedConnection) -> Result<Self, Error> {
        Ok(Self {
            local_node: PeerIdentity::Tailscale(
                NodeId::try_from(identity.local_node).map_err(|_| Error::Unauthorized)?,
            ),
            remote_node: PeerIdentity::Tailscale(
                NodeId::try_from(identity.remote_node).map_err(|_| Error::Unauthorized)?,
            ),
            tailscale: None,
        })
    }
}
pub(crate) enum AdmissionProtocol {
    Tailscale,
    #[cfg(feature = "experimental-lan")]
    Lan,
}

pub(crate) struct AuthorizedConnection {
    stream: Stream,
    identity: ConnectionIdentity,
    peer_platform: Option<PeerPlatform>,
    viewer_name: Report,
    granted_policy: Option<GrantedPolicy>,
}
enum Stream {
    Tailscale {
        stream: TcpStream,
        /// How the local Tailscale is asked about the two ends again, as it was when they
        /// were verified. No Tailscale connection is without it, so a host can keep its
        /// watch over every peer that it lets in.
        recheck: Recheck,
    },
    #[cfg(feature = "experimental-lan")]
    Lan {
        stream: Box<tokio_rustls::TlsStream<TcpStream>>,
        lease: crate::lan::session::Lease,
        _closer: ShutdownWatch,
        capabilities: crate::lan::session::Capabilities,
        /// The TLS connection's own exporter value, for the binding of a Direct attempt.
        exporter: [u8; 32],
        #[cfg(feature = "host")]
        last_word: Arc<watch::Sender<Word>>,
    },
    /// A Tailscale connection that no local Tailscale verified, made by a viewer that has
    /// none to ask (a phone), for one host it knows by its key. Its nodes are the ones the
    /// host's hello claims, and only an acceptance signed by `host_key` over them, the
    /// viewer's nonce and the viewer's own address on it makes a session of it. Only that
    /// viewer's join makes one: no host has such a connection, so none is judged or watched.
    #[cfg(feature = "experimental-lan")]
    Pinned {
        stream: TcpStream,
        host_key: crate::HostKey,
    },
}

/// For how long a host's session may take to say why it ends, once it has ended for its
/// peer's access.
#[cfg(feature = "host")]
pub(crate) const LAST_WORD: std::time::Duration = std::time::Duration::from_millis(250);

/// Where the one frame stands that a host's session writes after its LAN approval ended: the
/// word that tells the peer why. A connection whose lease has ended takes no write and its
/// socket is shut, so a session that owes its peer the word claims it beforehand. The socket
/// then stays open until the word is over, for [`LAST_WORD`] at most, and takes writes only
/// while the word is being said. Nothing is read meanwhile, and nothing else is written:
/// whoever says the word is the only writer the connection has.
#[cfg(all(feature = "host", feature = "experimental-lan"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
    /// No session claimed it: the socket is shut the moment the lease ends.
    Unclaimed,
    Awaited,
    /// It is being written now.
    Spoken,
    /// It was said, or whoever claimed it will not say it.
    Over,
}

/// A session's claim to its connection's last word. Dropping it gives the claim up, said
/// or not, and the socket of a lease that ended is then shut.
#[cfg(all(feature = "host", feature = "experimental-lan"))]
pub(crate) struct LastWord(Arc<watch::Sender<Word>>);
#[cfg(all(feature = "host", feature = "experimental-lan"))]
impl LastWord {
    /// From here until this is dropped, the connection takes writes though its lease ended.
    pub(crate) fn speak(&self) {
        self.0.send_replace(Word::Spoken);
    }
}
#[cfg(all(feature = "host", feature = "experimental-lan"))]
impl Drop for LastWord {
    fn drop(&mut self) {
        self.0.send_replace(Word::Over);
    }
}
/// What becomes of a Tailscale connection whose two ends are verified.
pub(crate) enum Verdict {
    Admitted(AuthorizedConnection),
    /// The peer is one of the owner's devices, or the host's own computer, and this host
    /// does not let it in.
    // Without `host` nothing answers a refused peer. The connection is only dropped, which
    // closes it, so nothing reads what is kept of it.
    #[cfg_attr(not(feature = "host"), expect(dead_code))]
    Refused(RefusedConnection),
}
impl Verdict {
    #[cfg(test)]
    pub(crate) fn for_role(connection: AuthorizedConnection, role: Role) -> Self {
        let host_delegated_opt_in = if role == Role::Host
            && connection
                .identity
                .tailscale
                .as_ref()
                .is_some_and(|peer| peer.standing == PeerStanding::Delegated)
        {
            access::host_delegated_opt_in_enabled()
        } else {
            false
        };
        Self::for_role_with_opt_in(connection, role, host_delegated_opt_in)
    }

    pub(crate) fn for_role_with_opt_in(
        connection: AuthorizedConnection,
        role: Role,
        host_delegated_opt_in: bool,
    ) -> Self {
        match role {
            Role::Viewer => Self::Admitted(connection),
            Role::Host => Self::by_rule(connection, host_delegated_opt_in),
        }
    }

    fn by_rule(mut connection: AuthorizedConnection, host_delegated_opt_in: bool) -> Self {
        let origin = connection.identity.origin();
        let peer = connection.identity.tailscale.as_ref();
        let decision = match peer.map(|peer| (peer.standing, peer.capability)) {
            Some((standing, capability)) => {
                access::decide_policy(origin, standing, capability, host_delegated_opt_in)
            }
            None => Err(Denial::Device(Refusal::NotGranted)),
        };
        match decision {
            Ok(policy) => {
                connection.granted_policy = Some(policy);
                Self::Admitted(connection)
            }
            Err(denial) => Self::Refused(RefusedConnection {
                connection,
                denial,
                host_delegated_opt_in,
            }),
        }
    }

    pub(crate) fn admitted(self) -> Result<AuthorizedConnection, Error> {
        match self {
            Self::Admitted(connection) => Ok(connection),
            Self::Refused(_) => Err(Error::NotPermitted),
        }
    }
}

#[cfg_attr(not(feature = "host"), expect(dead_code))]
pub(crate) struct RefusedConnection {
    connection: AuthorizedConnection,
    denial: Denial,
    host_delegated_opt_in: bool,
}
#[cfg(feature = "host")]
impl RefusedConnection {
    pub(crate) fn identity(&self) -> &ConnectionIdentity {
        &self.connection.identity
    }

    pub(crate) fn listed(&self) -> Option<(&PeerView, Refusal)> {
        match self.denial {
            Denial::Device(refusal) => {
                let peer = self.connection.identity.tailscale.as_ref()?;
                if peer.standing == PeerStanding::Delegated && !self.host_delegated_opt_in {
                    return None;
                }
                Some((peer, refusal))
            }
            Denial::ThisComputer => None,
        }
    }

    pub(crate) fn stream(&mut self) -> &mut (impl AsyncWrite + Unpin) {
        &mut self.connection
    }

    pub(crate) fn peer_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.connection.peer_addr()
    }
}

impl AuthorizedConnection {
    pub(crate) async fn tailscale(
        stream: TcpStream,
        authority: &Authority,
        until: Instant,
        role: Role,
    ) -> Result<Verdict, Error> {
        #[cfg(not(feature = "host"))]
        if role == Role::Host {
            return Err(Error::Unauthorized);
        }
        stream.set_nodelay(true).map_err(|_| Error::Io)?;
        let local = stream.local_addr().map_err(|_| Error::Io)?;
        let peer = stream.peer_addr().map_err(|_| Error::Io)?;
        let verified = timeout_at(until, authority.verify_addresses(local.ip(), peer))
            .await
            .map_err(|_| Error::IdentityTimeout)??;
        let host_delegated_opt_in =
            if role == Role::Host && verified.peer.standing == PeerStanding::Delegated {
                timeout_at(
                    until,
                    tokio::task::spawn_blocking(access::host_delegated_opt_in_enabled),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false)
            } else {
                false
            };
        let recheck = Recheck::new(authority.clone(), local, peer, verified.connection.clone());
        let mut identity = ConnectionIdentity::try_from(verified.connection)?;
        identity.tailscale = Some(verified.peer);
        let connection = Self {
            stream: Stream::Tailscale { stream, recheck },
            identity,
            peer_platform: verified.platform,
            viewer_name: Report::NotNegotiated,
            granted_policy: None,
        };
        Ok(Verdict::for_role_with_opt_in(
            connection,
            role,
            host_delegated_opt_in,
        ))
    }
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn lan(proof: crate::lan::session::ProvenConnection) -> Result<Self, Error> {
        let parts = proof.into_parts();
        let (stream, lease) = (parts.stream, parts.lease);
        let socket = socket2::SockRef::from(stream.get_ref().0)
            .try_clone()
            .map_err(|_| Error::Io)?;
        let watched = lease.clone();
        #[cfg(feature = "host")]
        let last_word = Arc::new(watch::Sender::new(Word::Unclaimed));
        #[cfg(feature = "host")]
        let mut word = last_word.subscribe();
        let closer = ShutdownWatch(tokio::spawn(async move {
            watched.cancelled().await;
            #[cfg(feature = "host")]
            {
                let is_over = |word: &Word| matches!(word, Word::Unclaimed | Word::Over);
                let _ = tokio::time::timeout(LAST_WORD, word.wait_for(is_over)).await;
            }
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }));
        Ok(Self {
            stream: Stream::Lan {
                stream: Box::new(stream),
                lease,
                _closer: closer,
                capabilities: parts.capabilities,
                exporter: parts.exporter,
                #[cfg(feature = "host")]
                last_word,
            },
            identity: parts.identity,
            peer_platform: None,
            viewer_name: Report::NotNegotiated,
            granted_policy: None,
        })
    }
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn pinned(
        stream: TcpStream,
        identity: ConnectionIdentity,
        host_key: crate::HostKey,
    ) -> Self {
        Self {
            stream: Stream::Pinned { stream, host_key },
            identity,
            peer_platform: None,
            viewer_name: Report::NotNegotiated,
            granted_policy: None,
        }
    }
    pub(crate) fn pinned_key(&self) -> Option<&crate::HostKey> {
        #[cfg(feature = "experimental-lan")]
        if let Stream::Pinned { host_key, .. } = &self.stream {
            return Some(host_key);
        }
        None
    }
    #[cfg(test)]
    pub(crate) fn fixture(
        stream: TcpStream,
        identity: crate::tailscale::VerifiedConnection,
    ) -> Self {
        let (local, remote) = (stream.local_addr().unwrap(), stream.peer_addr().unwrap());
        let authority = Authority::unavailable_fixture();
        let recheck = Recheck::new(authority, local, remote, identity.clone());
        let peer = PeerView {
            node: NodeId::try_from(identity.remote_node.clone()).unwrap(),
            name: None,
            addresses: vec![remote.ip()],
            capability: access::Capability::Absent,
            standing: PeerStanding::SameOwnerUntagged,
            os: None,
        };
        let mut identity = ConnectionIdentity::try_from(identity).unwrap();
        identity.tailscale = Some(peer);
        Self {
            stream: Stream::Tailscale { stream, recheck },
            identity,
            peer_platform: None,
            viewer_name: Report::NotNegotiated,
            granted_policy: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn granted_fixture(
        stream: TcpStream,
        identity: crate::tailscale::VerifiedConnection,
    ) -> Self {
        let mut connection = Self::fixture(stream, identity);
        if let Some(peer) = &mut connection.identity.tailscale {
            peer.capability = access::Capability::LegacyFull;
        }
        connection
    }
    #[cfg(test)]
    pub(crate) fn fixture_with_recheck(
        stream: TcpStream,
        identity: ConnectionIdentity,
        recheck: Recheck,
    ) -> Self {
        Self {
            stream: Stream::Tailscale { stream, recheck },
            identity,
            peer_platform: None,
            viewer_name: Report::NotNegotiated,
            granted_policy: None,
        }
    }
    pub(crate) fn granted_policy(&self) -> Option<GrantedPolicy> {
        self.granted_policy
    }
    pub(crate) fn access_watch(&self) -> Option<AccessWatch> {
        match (&self.stream, self.granted_policy) {
            (Stream::Tailscale { recheck, .. }, Some(policy)) => {
                let standing = self
                    .identity
                    .tailscale
                    .as_ref()
                    .map(|peer| peer.standing)
                    .unwrap_or(PeerStanding::SameOwnerUntagged);
                Some(AccessWatch::for_policy(recheck.clone(), standing, policy))
            }
            (Stream::Tailscale { .. }, None) => None,
            #[cfg(feature = "experimental-lan")]
            (Stream::Lan { .. } | Stream::Pinned { .. }, _) => None,
        }
    }
    /// The local Tailscale to ask how this computer reaches the peer, for a Tailscale
    /// connection. None over LAN. It is the one the connection was verified by, so no second
    /// lookup is made, and a question put to it decides nothing.
    pub(crate) fn path_source(&self) -> Option<Authority> {
        match &self.stream {
            Stream::Tailscale { recheck, .. } => Some(recheck.authority()),
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { .. } | Stream::Pinned { .. } => None,
        }
    }
    pub(crate) fn admission_protocol(&self) -> AdmissionProtocol {
        match self.stream {
            Stream::Tailscale { .. } => AdmissionProtocol::Tailscale,
            // The frames of a Tailscale admission, with no Tailscale behind them.
            #[cfg(feature = "experimental-lan")]
            Stream::Pinned { .. } => AdmissionProtocol::Tailscale,
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { .. } => AdmissionProtocol::Lan,
        }
    }
    pub(crate) fn identity(&self) -> &ConnectionIdentity {
        &self.identity
    }
    pub(crate) fn peer_platform(&self) -> Option<PeerPlatform> {
        self.peer_platform
    }
    /// What a host learned of the joining computer's name. Only a LAN acknowledgement sets it.
    pub(crate) fn viewer_name(&self) -> &Report {
        &self.viewer_name
    }
    /// Whether this LAN connection negotiated the host platform report.
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn exchanges_platform(&self) -> bool {
        matches!(&self.stream, Stream::Lan { capabilities, .. } if capabilities.has_platform)
    }
    /// Whether this LAN connection negotiated the helper's report of its own name.
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn exchanges_viewer_name(&self) -> bool {
        matches!(&self.stream, Stream::Lan { capabilities, .. } if capabilities.has_viewer_name)
    }
    /// Whether this connection was made for the maintenance exchange alone (the LAN
    /// maintenance ALPN), and carries no other request.
    #[cfg(feature = "host")]
    pub(crate) fn is_maintenance_only(&self) -> bool {
        #[cfg(feature = "experimental-lan")]
        if let Stream::Lan { capabilities, .. } = &self.stream {
            return capabilities.is_maintenance_only;
        }
        false
    }
    /// Records the LAN host's self-reported platform, for keyboard defaults only.
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn report_peer_platform(&mut self, platform: PeerPlatform) {
        self.peer_platform = Some(platform);
    }
    /// Records what the LAN helper said of its own name, for the host's lists only.
    #[cfg(all(feature = "host", feature = "experimental-lan"))]
    pub(crate) fn report_viewer_name(&mut self, report: Report) {
        self.viewer_name = report;
    }
    /// This end's own address on the connection: over Tailscale the one the peer sees.
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match &self.stream {
            Stream::Tailscale { stream, .. } | Stream::Pinned { stream, .. } => stream.local_addr(),
            Stream::Lan { stream, .. } => stream.get_ref().0.local_addr(),
        }
    }
    pub(crate) fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        match &self.stream {
            Stream::Tailscale { stream, .. } => stream.peer_addr(),
            #[cfg(feature = "experimental-lan")]
            Stream::Pinned { stream, .. } => stream.peer_addr(),
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { stream, .. } => stream.get_ref().0.peer_addr(),
        }
    }
    /// The exporter value of the TLS connection this is. None over Tailscale, which has none.
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn exporter(&self) -> Option<[u8; 32]> {
        match &self.stream {
            Stream::Lan { exporter, .. } => Some(*exporter),
            Stream::Tailscale { .. } | Stream::Pinned { .. } => None,
        }
    }
    /// Claims the connection's last word for the session that is made of it, which a host's
    /// session does before anything can end it. None over Tailscale, where nothing shuts
    /// the socket of a session that ended for access before the session is closed.
    #[cfg(all(feature = "host", feature = "experimental-lan"))]
    pub(crate) fn last_word(&self) -> Option<LastWord> {
        match &self.stream {
            Stream::Lan { last_word, .. } => {
                last_word.send_replace(Word::Awaited);
                Some(LastWord(Arc::clone(last_word)))
            }
            Stream::Tailscale { .. } | Stream::Pinned { .. } => None,
        }
    }
    #[cfg(feature = "experimental-lan")]
    pub(crate) fn lease(&self) -> Option<crate::lan::session::Lease> {
        match &self.stream {
            Stream::Lan { lease, .. } => Some(lease.clone()),
            Stream::Tailscale { .. } | Stream::Pinned { .. } => None,
        }
    }
    #[cfg(all(feature = "host", feature = "experimental-lan"))]
    pub(crate) fn expire_at(&self, until: Instant) -> Option<ConnectionExpiry> {
        self.lease().map(|lease| {
            ConnectionExpiry(tokio::spawn(async move {
                tokio::time::sleep_until(until).await;
                lease.cancel();
            }))
        })
    }
    pub(crate) fn guard(&self) -> ConnectionGuard {
        ConnectionGuard {
            #[cfg(feature = "experimental-lan")]
            lease: self.lease(),
        }
    }
    pub(crate) fn check(&self) -> Result<(), Error> {
        #[cfg(feature = "experimental-lan")]
        if let Stream::Lan { lease, .. } = &self.stream {
            lease.check()?;
        }
        Ok(())
    }
    /// [`Self::check`] for a write. It differs only while a host's session says its last
    /// word on a LAN connection whose lease has ended ([`LastWord`]).
    fn check_write(&self) -> Result<(), Error> {
        #[cfg(all(feature = "host", feature = "experimental-lan"))]
        if let Stream::Lan { last_word, .. } = &self.stream {
            if *last_word.borrow() == Word::Spoken {
                return Ok(());
            }
        }
        self.check()
    }
}
impl AsyncRead for AuthorizedConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.check().is_err() {
            return Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        match &mut self.stream {
            Stream::Tailscale { stream, .. } => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { stream, .. } => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "experimental-lan")]
            Stream::Pinned { stream, .. } => Pin::new(stream).poll_read(cx, buf),
        }
    }
}
impl AsyncWrite for AuthorizedConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.check_write().is_err() {
            return Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        match &mut self.stream {
            Stream::Tailscale { stream, .. } => Pin::new(stream).poll_write(cx, bytes),
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { stream, .. } => Pin::new(stream).poll_write(cx, bytes),
            #[cfg(feature = "experimental-lan")]
            Stream::Pinned { stream, .. } => Pin::new(stream).poll_write(cx, bytes),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.check_write().is_err() {
            return Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        match &mut self.stream {
            Stream::Tailscale { stream, .. } => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { stream, .. } => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "experimental-lan")]
            Stream::Pinned { stream, .. } => Pin::new(stream).poll_flush(cx),
        }
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.check_write().is_err() {
            return Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        match &mut self.stream {
            Stream::Tailscale { stream, .. } => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "experimental-lan")]
            Stream::Lan { stream, .. } => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "experimental-lan")]
            Stream::Pinned { stream, .. } => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

pub(crate) struct ConnectionGuard {
    #[cfg(feature = "experimental-lan")]
    lease: Option<crate::lan::session::Lease>,
}
impl ConnectionGuard {
    pub(crate) async fn run<T>(
        &self,
        until: Instant,
        work: impl std::future::Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        #[cfg(feature = "experimental-lan")]
        if let Some(lease) = &self.lease {
            lease.check()?;
            let result = tokio::select! {
                biased;
                _ = lease.cancelled() => Err(Error::Unauthorized),
                result = timeout_at(until, work) => result.map_err(|_| Error::HandshakeTimeout)?,
            };
            lease.check()?;
            return result;
        }
        timeout_at(until, work)
            .await
            .map_err(|_| Error::HandshakeTimeout)?
    }
}

#[cfg(feature = "experimental-lan")]
struct ShutdownWatch(tokio::task::JoinHandle<()>);
#[cfg(feature = "experimental-lan")]
impl Drop for ShutdownWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(all(feature = "host", feature = "experimental-lan"))]
pub(crate) struct ConnectionExpiry(tokio::task::JoinHandle<()>);
#[cfg(all(feature = "host", feature = "experimental-lan"))]
impl Drop for ConnectionExpiry {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Capability;

    /// A verified connection of the node `host-fixture` whose peer is the node `peer`, which
    /// holds `capability`.
    async fn verified(peer: &str, capability: Capability) -> AuthorizedConnection {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (_peer, incoming) = tokio::join!(TcpStream::connect(address), listener.accept());
        let identity = crate::tailscale::VerifiedConnection {
            local_node: "host-fixture".to_owned(),
            remote_node: peer.to_owned(),
        };
        let mut connection = AuthorizedConnection::fixture(incoming.unwrap().0, identity);
        connection.identity.tailscale.as_mut().unwrap().capability = capability;
        connection
    }

    /// Every Tailscale connection of a host is judged here, whichever handshake follows: a
    /// device without the capability is refused, and so is the host's own computer whatever
    /// it holds. The host keeps a watch over every connection that it lets in, so none of
    /// them becomes a session that nothing asks about again. A viewer lets in nobody, so it
    /// keeps no watch.
    #[tokio::test]
    async fn only_a_host_judges_its_peer_and_it_watches_every_peer_that_it_lets_in() {
        use {Capability::*, Refusal::*, Role::*};
        let (watched, unwatched) = (Ok(true), Ok(false));
        let (another, itself) = ("client-fixture", "host-fixture");
        let refused = |refusal| Err(Denial::Device(refusal));
        for (role, peer, capability, expected) in [
            (Viewer, another, Absent, unwatched),
            (Viewer, another, NotUnderstood, unwatched),
            (Viewer, itself, Absent, unwatched),
            (Host, another, LegacyFull, watched),
            (Host, another, Absent, refused(NotGranted)),
            (Host, another, NotUnderstood, refused(GrantNotUnderstood)),
            (Host, itself, LegacyFull, Err(Denial::ThisComputer)),
            (Host, itself, Absent, Err(Denial::ThisComputer)),
        ] {
            let connection = verified(peer, capability).await;
            let outcome = match Verdict::for_role(connection, role) {
                Verdict::Admitted(connection) => Ok(connection.access_watch().is_some()),
                Verdict::Refused(refused) => Err(refused.denial),
            };
            assert_eq!(outcome, expected, "{role:?} {peer} {capability:?}");
        }
    }

    #[tokio::test]
    async fn delegated_host_verdict_requires_both_structured_grant_and_opt_in() {
        let delegated_view = GrantedPolicy {
            allow_view: true,
            delegated: true,
            ..GrantedPolicy::empty()
        };
        let owner_view = GrantedPolicy {
            allow_view: true,
            ..GrantedPolicy::empty()
        };

        let make = |capability: Capability| async move {
            let mut conn = verified("client-fixture", capability).await;
            conn.identity.tailscale.as_mut().unwrap().standing = PeerStanding::Delegated;
            conn
        };

        let legacy_opted_in =
            Verdict::for_role_with_opt_in(make(Capability::LegacyFull).await, Role::Host, true);
        assert!(matches!(
            legacy_opted_in,
            Verdict::Refused(RefusedConnection {
                denial: Denial::Device(Refusal::NotGranted),
                ..
            })
        ));

        let non_delegated_opted_in = Verdict::for_role_with_opt_in(
            make(Capability::Structured(owner_view)).await,
            Role::Host,
            true,
        );
        assert!(matches!(
            non_delegated_opted_in,
            Verdict::Refused(RefusedConnection {
                denial: Denial::Device(Refusal::NotGranted),
                ..
            })
        ));

        let opted_out = Verdict::for_role_with_opt_in(
            make(Capability::Structured(delegated_view)).await,
            Role::Host,
            false,
        );
        assert!(matches!(
            opted_out,
            Verdict::Refused(RefusedConnection {
                denial: Denial::Device(Refusal::NotGranted),
                ..
            })
        ));
        #[cfg(feature = "host")]
        if let Verdict::Refused(refused) = opted_out {
            assert!(refused.listed().is_none());
        }

        let admitted = Verdict::for_role_with_opt_in(
            make(Capability::Structured(delegated_view)).await,
            Role::Host,
            true,
        );
        match admitted {
            Verdict::Admitted(connection) => {
                assert_eq!(connection.granted_policy(), Some(delegated_view));
                assert!(connection.access_watch().is_some());
            }
            Verdict::Refused(_) => panic!("expected delegated peer with both gates to be admitted"),
        }
    }

    /// A LAN peer may stay for as long as its lease is renewed. No Tailscale is asked about
    /// it, and a host that has none must not lose its LAN sessions for that.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_host_keeps_no_tailscale_watch_over_a_lan_peer() {
        let pair = crate::lan::session::authorized_pair_fixture().await;
        assert!(pair.host.access_watch().is_none());
    }

    /// A host's session claims its connection's last word, and the socket of an approval
    /// that ended then stays open for the word. It stays open for a quarter of a second and
    /// no longer: a session that never says its word and never gives the claim up must not
    /// keep open a connection whose approval is gone.
    #[cfg(all(feature = "host", feature = "experimental-lan"))]
    #[tokio::test]
    async fn the_socket_of_an_ended_approval_waits_for_a_claimed_word_and_then_closes() {
        use crate::lan::session::{authorized_pair_fixture_lasting, ALPNS};
        use tokio::io::AsyncReadExt;
        let long = std::time::Duration::from_secs(60);
        let pair = authorized_pair_fixture_lasting(ALPNS, ALPNS, [long, long]).await;
        let mut helper = pair.helper;
        // Claimed and never said, as by a session whose writer never comes to it.
        let _claim = pair.host.last_word().unwrap();
        let ended = Instant::now();
        (pair.cancel_host)();
        let wait = std::time::Duration::from_secs(5);
        let read = tokio::time::timeout(wait, helper.read(&mut [0; 1])).await;
        let read = read.expect("the socket stayed open for a word that never came");
        assert!(!matches!(read, Ok(count) if count > 0), "the host wrote");
        assert!(ended.elapsed() >= LAST_WORD, "{:?}", ended.elapsed());
    }

    #[test]
    fn self_peer_requires_equal_tailscale_node_ids() {
        let identity = ConnectionIdentity::try_from(crate::tailscale::VerifiedConnection {
            local_node: "node-a".to_owned(),
            remote_node: "node-a".to_owned(),
        })
        .unwrap();
        assert!(identity.is_self_tailscale_peer());
        let distinct = ConnectionIdentity::try_from(crate::tailscale::VerifiedConnection {
            local_node: "node-a".to_owned(),
            remote_node: "node-b".to_owned(),
        })
        .unwrap();
        assert!(!distinct.is_self_tailscale_peer());
    }
    #[cfg(feature = "experimental-lan")]
    #[test]
    fn matching_lan_keys_are_not_tailscale_self_peers() {
        let key = crate::lan::DeviceIdentity::generate_ephemeral().unwrap();
        let peer = PeerIdentity::Lan(Ed25519Spki::parse(key.public_key().as_slice()).unwrap());
        let identity = ConnectionIdentity {
            local_node: peer.clone(),
            remote_node: peer,
            tailscale: None,
        };
        assert!(!identity.is_self_tailscale_peer());
    }
    #[test]
    fn tailscale_identity_keeps_existing_wire_bytes() {
        let peer = PeerIdentity::Tailscale(NodeId::try_from("host-fixture".to_owned()).unwrap());
        assert_eq!(serde_json::to_string(&peer).unwrap(), "\"host-fixture\"");
        assert_eq!(
            serde_json::from_str::<PeerIdentity>("\"host-fixture\"").unwrap(),
            peer
        );
        assert!(serde_json::from_str::<PeerIdentity>("\"\"").is_err());
    }
    #[cfg(feature = "experimental-lan")]
    #[test]
    fn lan_identity_requires_canonical_key_and_exact_tag_fields() {
        let key = crate::lan::DeviceIdentity::generate_ephemeral().unwrap();
        let value = serde_json::json!({"lan":key.public_key().as_slice()});
        let peer = serde_json::from_value::<PeerIdentity>(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(peer).unwrap(), value);
        let mut extra = value;
        extra["node"] = "spoof".into();
        assert!(serde_json::from_value::<PeerIdentity>(extra).is_err());
        assert!(
            serde_json::from_value::<PeerIdentity>(serde_json::json!({"lan":vec![0;32]})).is_err()
        );
        let encoded = serde_json::to_string(key.public_key().as_slice()).unwrap();
        assert!(serde_json::from_str::<PeerIdentity>(&format!(
            "{{\"lan\":{encoded},\"lan\":{encoded}}}"
        ))
        .is_err());
    }
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn cancellation_interrupts_an_idle_guard_without_socket_progress() {
        let (lease, cancel) =
            crate::lan::session::Lease::fixture(std::time::Duration::from_secs(2));
        let guard = ConnectionGuard { lease: Some(lease) };
        let wait = guard.run(
            Instant::now() + std::time::Duration::from_secs(10),
            std::future::pending::<Result<(), Error>>(),
        );
        tokio::pin!(wait);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
                .await
                .is_err()
        );
        cancel();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), wait)
                .await
                .unwrap(),
            Err(Error::Unauthorized)
        );
    }
}
