//! Remembered approvals authorize status and signaling over a fresh pinned TLS connection.
pub(in crate::lan) mod lease;
pub(crate) use lease::Lease;
pub use lease::SessionApproval;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod process_tests;
use super::tls::Handshake;
#[cfg(feature = "host")]
use super::ExperimentalLanHost;
use super::{
    activation::{
        model::{OutboundState, Receipt},
        PendingHandle,
    },
    tls::Channel,
    ExperimentalLanHelper, StoreError,
};
#[cfg(feature = "host")]
use crate::AuthenticatedIntent;
use crate::{
    admission::{self, Greeted, Operation},
    connection::{AuthorizedConnection, ConnectionIdentity},
    dial::{self, Syn, Unconnected},
    maintenance::{self, Ask, BuildAnswer, Heard, UpdateAnswer},
    peer_name::{self, Sharing},
    Ed25519Spki, Error, HostInstance, HostStatus, PeerIdentity, Session, ThumbnailAnswer,
};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{timeout_at, Instant},
};

pub(crate) const ALPN: &[u8] = b"rdx-lan-session/4";
/// The same session protocol, plus the host's platform in its desktop acceptance. Negotiating it
/// in TLS keeps that field away from older peers, whose admission frames reject unknown fields.
pub(crate) const PLATFORM_ALPN: &[u8] = b"rdx-lan-session/4+platform";
/// The platform protocol, plus the joining computer's own name in its final acknowledgement.
/// An older host's admission frames reject unknown fields too, so this is negotiated the same
/// way.
pub(crate) const NAME_ALPN: &[u8] = b"rdx-lan-session/4+platform+name";
/// Session ALPNs, most preferred first.
pub(crate) const ALPNS: &[&[u8]] = &[NAME_ALPN, PLATFORM_ALPN, ALPN];
/// What a helper offers when it says nothing about its name either way.
const WITHOUT_NAME: &[&[u8]] = &[PLATFORM_ALPN, ALPN];
/// The maintenance exchange alone ([`crate::maintenance`]), which every host accepts whatever
/// its session protocol: it carries no session number, and neither it, the pairing proof
/// over it nor its frames ever change. A connection that negotiates it carries nothing else.
pub(crate) const MAINT_ALPN: &[u8] = b"rdx-lan-maint/1";

/// What the negotiated session ALPN lets the two sides add to their admission frames.
#[derive(Clone, Copy)]
pub(crate) struct Capabilities {
    /// The host reports its platform in its desktop acceptance.
    pub has_platform: bool,
    /// The helper may report its own name in its final acknowledgement.
    pub has_viewer_name: bool,
    /// The connection carries the maintenance exchange and nothing else. Only a host reads
    /// it: a helper that negotiated it asks maintenance alone.
    #[cfg(feature = "host")]
    pub is_maintenance_only: bool,
}
impl Capabilities {
    /// Each protocol carries everything the one before it does, so its place in this list,
    /// oldest first, says what it has. Comparing with one protocol alone would take the
    /// platform away from every connection that negotiated a later one.
    fn of(alpn: &[u8]) -> Self {
        let protocols = [ALPN, PLATFORM_ALPN, NAME_ALPN];
        let generation = protocols.iter().position(|known| *known == alpn);
        Self {
            has_platform: generation >= Some(1),
            has_viewer_name: generation >= Some(2),
            #[cfg(feature = "host")]
            is_maintenance_only: alpn == MAINT_ALPN,
        }
    }
}

/// What a helper does about its own name on a desktop request: the session ALPNs it offers,
/// and the name it sends to a host that negotiates one. Both come from one decision, because
/// a host drops the name it kept when the name protocol brings it none. Only a choice to
/// withhold may do that, so a helper with no name to send leaves the name protocol out, and
/// the host learns nothing.
fn announced(sharing: &Sharing) -> (&'static [&'static [u8]], Option<String>) {
    match sharing {
        Sharing::Share(name) => match peer_name::accept(name) {
            Some(name) => (ALPNS, Some(name.to_owned())),
            // The host takes a name as it stands or not at all, so this one is not sent.
            None => (WITHOUT_NAME, None),
        },
        Sharing::Withhold => (ALPNS, None),
        Sharing::Unavailable => (WITHOUT_NAME, None),
    }
}
const MAX_PROOF: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanTarget {
    peer: Ed25519Spki,
    instance: HostInstance,
    route: SocketAddr,
}
impl LanTarget {
    pub fn peer(&self) -> &Ed25519Spki {
        &self.peer
    }
    pub fn instance(&self) -> &HostInstance {
        &self.instance
    }
    pub fn route(&self) -> SocketAddr {
        self.route
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanObservation {
    target: LanTarget,
    status: HostStatus,
}
impl LanObservation {
    pub fn target(&self) -> &LanTarget {
        &self.target
    }
    pub fn status(&self) -> &HostStatus {
        &self.status
    }
}
pub(crate) struct ProvenConnection {
    channel: Channel,
    identity: ConnectionIdentity,
    lease: Lease,
}
/// What a proven connection is made of, for the connection that a session uses.
pub(crate) struct ProvenParts {
    pub stream: tokio_rustls::TlsStream<TcpStream>,
    pub identity: ConnectionIdentity,
    pub lease: Lease,
    pub capabilities: Capabilities,
    /// The TLS connection's `EXPORTER-Channel-Binding` value, which both ends hold alike and
    /// no other connection does.
    pub exporter: [u8; 32],
}
impl ProvenConnection {
    pub(crate) fn into_parts(self) -> ProvenParts {
        ProvenParts {
            capabilities: Capabilities::of(self.channel.alpn),
            stream: self.channel.stream,
            identity: self.identity,
            lease: self.lease,
            exporter: self.channel.exporter,
        }
    }
    fn seal(
        channel: Channel,
        local: &[u8; 44],
        lease: Lease,
    ) -> Result<AuthorizedConnection, Error> {
        lease.check()?;
        let identity = ConnectionIdentity {
            local_node: PeerIdentity::Lan(Ed25519Spki::parse(local)?),
            remote_node: PeerIdentity::Lan(Ed25519Spki::parse(&channel.peer_key)?),
            tailscale: None,
        };
        AuthorizedConnection::lan(Self {
            channel,
            identity,
            lease,
        })
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    receipt: Receipt,
    nonce: [u8; 32],
    binding: [u8; 32],
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Finish {
    nonce: [u8; 32],
    binding: [u8; 32],
}
fn binding(
    channel: &Channel,
    receipt: &Receipt,
    nonce: &[u8; 32],
    response: Option<&[u8; 32]>,
) -> Result<[u8; 32], Error> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(channel.alpn);
    hash.update(if response.is_some() {
        b"response"
    } else {
        b"request"
    });
    hash.update(&channel.exporter);
    hash.update(&receipt.tuple.host_key.0);
    hash.update(&receipt.tuple.helper_key.0);
    hash.update(&serde_json::to_vec(receipt).map_err(|_| Error::InvalidProtocol)?);
    hash.update(nonce);
    if let Some(response) = response {
        hash.update(response);
    }
    Ok(hash.finish().as_ref().try_into().expect("SHA256 length"))
}
async fn send(channel: &mut Channel, frame: &impl Serialize) -> Result<(), Error> {
    let bytes = serde_json::to_vec(frame).map_err(|_| Error::InvalidProtocol)?;
    if bytes.is_empty() || bytes.len() > MAX_PROOF {
        return Err(Error::LimitExceeded);
    }
    channel
        .stream
        .write_u32(bytes.len() as u32)
        .await
        .map_err(|_| Error::Io)?;
    channel
        .stream
        .write_all(&bytes)
        .await
        .map_err(|_| Error::Io)?;
    channel.stream.flush().await.map_err(|_| Error::Io)
}
#[cfg(feature = "host")]
async fn receive<T: serde::de::DeserializeOwned>(channel: &mut Channel) -> Result<T, Error> {
    let size = channel.stream.read_u32().await.map_err(|_| Error::Io)?;
    receive_sized(channel, size).await
}
/// The host's answer to this computer's proof. A host that holds no pairing for the proof
/// ends its TLS stream in place of the answer (`admit_channel`), so the stream's own end
/// before the first byte of the answer is [`Error::PairingNotAccepted`]. That end is a TLS
/// record of the session with the pinned host, which nobody on the path can make. A
/// connection that merely stops is not it: TLS reports a close without that record as an
/// error, and anybody on the path can cause one. That, every other failure and an end after
/// the first byte are a failed connection as everywhere else.
async fn receive_finish(channel: &mut Channel) -> Result<Finish, Error> {
    let mut size = [0; 4];
    match channel.stream.read(&mut size[..1]).await {
        Ok(1) => {}
        Ok(_) => return Err(Error::PairingNotAccepted),
        Err(_) => return Err(Error::Io),
    }
    let rest = channel.stream.read_exact(&mut size[1..]).await;
    rest.map_err(|_| Error::Io)?;
    receive_sized(channel, u32::from_be_bytes(size)).await
}
async fn receive_sized<T: serde::de::DeserializeOwned>(
    channel: &mut Channel,
    size: u32,
) -> Result<T, Error> {
    let size = size as usize;
    if size == 0 || size > MAX_PROOF {
        return Err(Error::LimitExceeded);
    }
    let mut bytes = vec![0; size];
    channel
        .stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| Error::Io)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::InvalidProtocol)
}
pub(super) fn exchange(error: super::ExchangeError) -> Error {
    match error {
        super::ExchangeError::Timeout | super::ExchangeError::ConnectTimeout => {
            Error::HandshakeTimeout
        }
        super::ExchangeError::Transport
        | super::ExchangeError::ConnectRefused
        | super::ExchangeError::Tls => Error::Io,
        super::ExchangeError::PeerMismatch => Error::TargetMismatch,
        super::ExchangeError::Busy => Error::Busy,
        super::ExchangeError::Protocol => Error::InvalidProtocol,
        _ => Error::Unauthorized,
    }
}
fn store(error: StoreError) -> Error {
    match error {
        StoreError::Timeout => Error::Timeout,
        StoreError::Busy | StoreError::Exhausted => Error::Busy,
        StoreError::Io => Error::Io,
        StoreError::Unsupported
        | StoreError::UnsafePath
        | StoreError::Corrupt
        | StoreError::Rejected => Error::Unauthorized,
    }
}
impl ExperimentalLanHelper {
    /// Uses an already approved saved handle. This never starts pairing or activation.
    /// A status request says nothing of this computer's name.
    pub async fn query_status(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        until: Instant,
    ) -> Result<LanObservation, Error> {
        // The proof keeps its own deadlines, so that its connect is the one timer then due.
        let stream = self
            .authorize_session(handle, route, WITHOUT_NAME, until)
            .await?;
        timeout_at(until, async {
            let PeerIdentity::Lan(peer) = stream.identity().remote_node.clone() else {
                return Err(Error::Unauthorized);
            };
            let prepared = admission::prepare_verified(
                stream,
                Some(&PeerIdentity::Lan(peer.clone())),
                None,
                until,
            )
            .await?;
            let (instance, status) = prepared.request(Operation::Status, until).await?.status()?;
            let record = self.record(handle, until).await.map_err(store)?;
            let OutboundState::Approved(receipt) = record.state else {
                return Err(Error::Unauthorized);
            };
            if receipt.tuple.host_key.0.as_slice() != peer.as_bytes() {
                return Err(Error::Unauthorized);
            }
            self.owner
                .request(
                    super::activation::OutboundCommand::Route {
                        handle,
                        receipt,
                        route,
                    },
                    until,
                )
                .await
                .map_err(store)?;
            Ok(LanObservation {
                target: LanTarget {
                    peer,
                    instance,
                    route,
                },
                status,
            })
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)?
    }
    /// A small picture of the main display of the host of the saved pairing `handle`, asked at
    /// `route` as [`Self::query_status`] asks, and saving nothing: unlike a status answer, a
    /// picture does not move the address the pairing is joined at. A host that sends none
    /// answers [`ThumbnailAnswer::Unsupported`].
    pub async fn query_thumbnail(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        until: Instant,
    ) -> Result<ThumbnailAnswer, Error> {
        // The proof keeps its own deadlines, so that its connect is the one timer then due.
        let stream = self
            .authorize_session(handle, route, WITHOUT_NAME, until)
            .await?;
        timeout_at(until, async {
            let PeerIdentity::Lan(peer) = stream.identity().remote_node.clone() else {
                return Err(Error::Unauthorized);
            };
            let expected = PeerIdentity::Lan(peer.clone());
            let prepared = admission::prepare_verified(stream, Some(&expected), None, until);
            let answer = prepared.await?.thumbnail(until).await?;
            // The pairing is still the host's that answered, as for a status answer.
            let record = self.record(handle, until).await.map_err(store)?;
            let OutboundState::Approved(receipt) = record.state else {
                return Err(Error::Unauthorized);
            };
            if receipt.tuple.host_key.0.as_slice() != peer.as_bytes() {
                return Err(Error::Unauthorized);
            }
            Ok(answer)
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)?
    }
    /// `sharing` is what this computer does about its own name. The name goes out last, in
    /// the acknowledgement of the host's acceptance, and only to a host that negotiated it.
    pub async fn connect_desktop(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        observed: Option<&LanTarget>,
        sharing: &Sharing,
        until: Instant,
    ) -> Result<Session, Error> {
        let request = crate::DesktopRequest::default();
        self.connect_desktop_with(handle, route, observed, sharing, request, until)
            .await
    }
    /// [`Self::connect_desktop`] with what is asked of the session, as for
    /// [`Session::connect_desktop_with`]: a host that let this computer in and cannot run a
    /// `direct` session answers [`Error::DirectUnavailable`].
    pub async fn connect_desktop_with(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        observed: Option<&LanTarget>,
        sharing: &Sharing,
        request: crate::DesktopRequest,
        until: Instant,
    ) -> Result<Session, Error> {
        let (alpns, name) = announced(sharing);
        // The proof keeps its own deadlines, so that its connect is the one timer then due.
        let stream = self.authorize_session(handle, route, alpns, until).await?;
        timeout_at(until, async {
            let expected = observed.map(|target| PeerIdentity::Lan(target.peer.clone()));
            let prepared = admission::prepare_verified(
                stream,
                expected.as_ref(),
                observed.map(|target| &target.instance),
                until,
            )
            .await?;
            prepared
                .asking(request)
                .request(Operation::Desktop, until)
                .await?
                .with_viewer_name(name)
                .desktop()
                .await
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)?
    }
    /// Which build the host of the saved pairing `handle` runs, asked at `route` over the
    /// maintenance ALPN with the pairing's proof, as a status is. A host from before the
    /// exchange has no such ALPN and answers [`BuildAnswer::Unsupported`], and so does one
    /// whose hosting mode has no maintenance.
    pub async fn query_build(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        until: Instant,
    ) -> Result<BuildAnswer, Error> {
        match self.maintain(handle, route, Ask::Build, until).await? {
            Some((instance, session, heard)) => {
                maintenance::build_answer(&instance, session, heard)
            }
            None => Ok(BuildAnswer::Unsupported),
        }
    }

    /// Asks the host of the saved pairing `handle` at `route` to update itself, as
    /// [`Session::request_update`] does over Tailscale. Unsupported as for
    /// [`Self::query_build`].
    pub async fn request_update(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        until: Instant,
    ) -> Result<UpdateAnswer, Error> {
        match self.maintain(handle, route, Ask::Update, until).await? {
            Some((instance, session, heard)) => {
                maintenance::update_answer(&instance, session, heard)
            }
            None => Ok(UpdateAnswer::Unsupported),
        }
    }

    /// Asks `ask` over the maintenance ALPN. None where the host has no such ALPN.
    async fn maintain(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        ask: Ask,
        until: Instant,
    ) -> Result<Option<(HostInstance, [u8; 32], Heard)>, Error> {
        let alpns = &[MAINT_ALPN];
        // The proof keeps its own deadlines, so that its connect is the one timer then due.
        let Some(stream) = self.authorize_offering(handle, route, alpns, until).await? else {
            return Ok(None);
        };
        timeout_at(until, async {
            let greeted = Greeted::ForMaintenance;
            let prepared = admission::prepare_verified_as(stream, None, None, until, greeted);
            prepared.await?.maintenance(ask, until).await.map(Some)
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)?
    }

    async fn authorize_session(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        alpns: &[&'static [u8]],
        until: Instant,
    ) -> Result<AuthorizedConnection, Error> {
        // A host with none of these ALPNs fails the connection, as it always has.
        let offered = self.authorize_offering(handle, route, alpns, until).await?;
        offered.ok_or(Error::Io)
    }

    /// The connection the saved pairing `handle` proves at `route` over one of `alpns`, or
    /// None where the host turned all of them away in the TLS handshake.
    ///
    /// Every step ends by `until` on a deadline of its own, and its callers start theirs only
    /// after it, so the connect's is the one deadline running while it waits: a SYN that
    /// nothing answers ends as [`Error::ConnectionTimeout`], never as a handshake, a
    /// connection that was made and not proven in time as [`Error::HandshakeTimeout`], and
    /// this computer's store that did not answer in time as [`Error::Timeout`], as the store's
    /// own steps say it.
    async fn authorize_offering(
        &self,
        handle: PendingHandle,
        route: SocketAddr,
        alpns: &[&'static [u8]],
        until: Instant,
    ) -> Result<Option<AuthorizedConnection>, Error> {
        let approved = timeout_at(until, async {
            let record = self.record(handle, until).await.map_err(store)?;
            let OutboundState::Approved(receipt) = record.state else {
                return Err(Error::Unauthorized);
            };
            if receipt.tuple.helper_key.0 != self.public_key() {
                return Err(Error::Unauthorized);
            }
            let pin = receipt
                .tuple
                .host_key
                .array()
                .map_err(|_| Error::Unauthorized)?;
            let lease = Lease::authorize(
                lease::Owner::Helper(self.owner.weak()),
                receipt.clone(),
                until,
            )
            .await
            .map_err(store)?;
            Ok((receipt, pin, lease))
        });
        let (receipt, pin, lease) = approved.await.map_err(|_| Error::Timeout)??;
        let result = tokio::select! {
            biased;
            _ = lease.cancelled() => Err(Error::Unauthorized),
            result = async {
                let socket = match dial::connect(route, until, Syn::AsTheSystemSends).await {
                    Ok(socket) => socket,
                    Err(Unconnected::Silent) => return Err(Error::ConnectionTimeout),
                    Err(Unconnected::Refused | Unconnected::Failed) => return Err(Error::Io),
                };
                timeout_at(until, async {
                    socket.set_nodelay(true).map_err(|_| Error::Io)?;
                    let mut channel = match Channel::session_client(socket, &self.identity, pin, alpns).await {
                        Ok(channel) => channel,
                        Err(Handshake::NoCommonProtocol) => return Ok(None),
                        Err(Handshake::Failed(error)) => return Err(exchange(error)),
                    };
                    if channel.peer_key != pin { return Err(Error::Unauthorized); }
                    let nonce = super::random().map_err(exchange)?;
                    let proof = Proof { binding: binding(&channel, &receipt, &nonce, None)?, receipt: receipt.clone(), nonce };
                    send(&mut channel, &proof).await?;
                    let finish = receive_finish(&mut channel).await?;
                    if finish.nonce == [0;32] || finish.binding != binding(&channel, &receipt, &nonce, Some(&finish.nonce))? { return Err(Error::Unauthorized); }
                    Ok(Some(channel))
                })
                .await
                .map_err(|_| Error::HandshakeTimeout)?
            } => result,
        }?;
        let Some(channel) = result else {
            return Ok(None);
        };
        ProvenConnection::seal(channel, self.public_key(), lease).map(Some)
    }
}
#[cfg(feature = "host")]
impl ExperimentalLanHost {
    pub(super) async fn admit_channel(
        &self,
        mut channel: Channel,
        instance: &HostInstance,
        claim: &super::SlotClaim<'_>,
        proof_by: Instant,
        until: Instant,
    ) -> Result<AuthenticatedIntent, Error> {
        let proof: Proof = tokio::time::timeout_at(proof_by, receive(&mut channel))
            .await
            .map_err(|_| Error::HandshakeTimeout)??;
        if proof.nonce == [0; 32]
            || proof.receipt.tuple.host_key.0 != self.public_key()
            || proof.receipt.tuple.helper_key.0 != channel.peer_key
            || proof.binding != binding(&channel, &proof.receipt, &proof.nonce, None)?
        {
            return Err(Error::Unauthorized);
        }
        // A key the store holds no pairing for is told so without the store, whose thread
        // also renews every open session's approval. What the owner thread last read is as
        // true as what the store would read now, so the viewer hears what the store's
        // refusal would have it hear: that this host holds no pairing for it.
        if self.budget.certainly_unpaired(&channel.peer_key) {
            let _ = tokio::time::timeout_at(until, channel.stream.shutdown()).await;
            return Err(store(StoreError::Rejected));
        }
        let _slot = claim.take().map_err(store)?;
        let authorized = Lease::authorize(
            lease::Owner::Host(self.budget.weak()),
            proof.receipt.clone(),
            until,
        );
        let lease = match authorized.await {
            Ok(lease) => lease,
            Err(refusal) => {
                if refusal == StoreError::Rejected {
                    self.end_unless_paired(&mut channel, &proof.receipt, until)
                        .await;
                }
                return Err(store(refusal));
            }
        };
        let nonce = super::random().map_err(exchange)?;
        let finish = Finish {
            binding: binding(&channel, &proof.receipt, &proof.nonce, Some(&nonce))?,
            nonce,
        };
        tokio::select! {
            biased;
            _ = lease.cancelled() => return Err(Error::Unauthorized),
            result = send(&mut channel, &finish) => result?,
        }
        let stream = ProvenConnection::seal(channel, self.public_key(), lease)?;
        admission::authenticate_verified(stream, instance.clone(), until).await
    }
    /// Tells a viewer that was refused an approval whether the reason is that this host
    /// holds no pairing for its proof, by ending the TLS stream where the host's own proof
    /// was due: the one thing the viewer reads as [`Error::PairingNotAccepted`], and has a
    /// person forget a pairing for. Nothing is sent and nobody is let in.
    ///
    /// The refusal of the approval does not say that by itself. The store also rejects an
    /// approval that ran out of time or was taken back meanwhile, as when LAN hosting is
    /// turned off. So the store is asked the one question whose rejection means only that:
    /// whether the viewer is paired at the generation its receipt names. Any other answer,
    /// a busy or failed store and a late one included, leaves the stream as it is, and the
    /// viewer reads a failed connection. A key the store certainly holds no pairing for never
    /// comes here: [`Self::admit_channel`] ends its stream so without asking.
    async fn end_unless_paired(&self, channel: &mut Channel, receipt: &Receipt, until: Instant) {
        let generation = receipt.tuple.host_generation;
        let paired = self.check_current(&channel.peer_key, generation, until);
        if paired.await == Err(StoreError::Rejected) {
            let _ = tokio::time::timeout_at(until, channel.stream.shutdown()).await;
        }
    }
}

/// Sends, as a helper does, the proof of the pairing `receipt` names, and reads what the
/// host answers as a helper reads it.
#[cfg(test)]
pub(in crate::lan) async fn prove_fixture(
    channel: &mut Channel,
    receipt: Receipt,
) -> Result<(), Error> {
    let nonce = super::random().map_err(exchange)?;
    let binding = binding(channel, &receipt, &nonce, None)?;
    let proof = Proof {
        receipt,
        nonce,
        binding,
    };
    send(channel, &proof).await?;
    receive_finish(channel).await.map(drop)
}

#[cfg(test)]
pub(crate) struct AuthorizedPairFixture {
    pub host: AuthorizedConnection,
    pub helper: AuthorizedConnection,
    pub cancel_host: Box<dyn Fn() + Send>,
    pub cancel_helper: Box<dyn Fn() + Send>,
}
#[cfg(test)]
pub(crate) async fn authorized_pair_fixture() -> AuthorizedPairFixture {
    authorized_pair_fixture_offering(ALPNS, ALPNS).await
}
/// A pair whose host and helper support only the given session ALPNs, as older peers do.
#[cfg(test)]
pub(crate) async fn authorized_pair_fixture_offering(
    host: &[&'static [u8]],
    helper: &[&'static [u8]],
) -> AuthorizedPairFixture {
    let lifetime = std::time::Duration::from_secs(2);
    authorized_pair_fixture_lasting(host, helper, [lifetime; 2]).await
}
/// A pair whose host's approval and whose helper's hold for the two `lifetimes`, which
/// nothing renews.
#[cfg(test)]
pub(crate) async fn authorized_pair_fixture_lasting(
    host: &[&'static [u8]],
    helper: &[&'static [u8]],
    lifetimes: [std::time::Duration; 2],
) -> AuthorizedPairFixture {
    let (host, helper, host_identity, helper_identity) =
        tests::channels_offering(host, helper).await;
    let (host_lease, cancel_host) = Lease::fixture(lifetimes[0]);
    let (helper_lease, cancel_helper) = Lease::fixture(lifetimes[1]);
    AuthorizedPairFixture {
        host: ProvenConnection::seal(host, host_identity.public_key(), host_lease).unwrap(),
        helper: ProvenConnection::seal(helper, helper_identity.public_key(), helper_lease).unwrap(),
        cancel_host: Box::new(cancel_host),
        cancel_helper: Box::new(cancel_helper),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A peer of another session protocol is turned away in the TLS handshake only while every
    /// session ALPN names the protocol's own number. One that kept an older number would let
    /// such a peer through to admission frames it cannot read.
    #[test]
    fn every_session_alpn_names_the_session_protocol() {
        let named = format!("rdx-lan-session/{}", rdx_protocol::SESSION_PROTOCOL);
        for alpn in [ALPN, PLATFORM_ALPN, NAME_ALPN] {
            let alpn = std::str::from_utf8(alpn).unwrap();
            let rest = alpn.strip_prefix(&named);
            assert!(
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('+')),
                "{alpn}"
            );
        }
    }

    #[test]
    fn store_failures_keep_retryable_and_rejected_states_distinct() {
        for (source, expected) in [
            (StoreError::Timeout, Error::Timeout),
            (StoreError::Busy, Error::Busy),
            (StoreError::Exhausted, Error::Busy),
            (StoreError::Io, Error::Io),
            (StoreError::Unsupported, Error::Unauthorized),
            (StoreError::UnsafePath, Error::Unauthorized),
            (StoreError::Corrupt, Error::Unauthorized),
            (StoreError::Rejected, Error::Unauthorized),
        ] {
            assert_eq!(store(source), expected, "{source:?}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn timed_out_helper_owner_request_remains_retryable() {
        use std::os::unix::fs::DirBuilderExt;

        struct TestRoot(std::path::PathBuf);
        impl Drop for TestRoot {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let nonce: [u8; 16] = super::super::random().unwrap();
        let name = u128::from_le_bytes(nonce);
        let path = super::super::store::test_root().join(format!("rdx-lan-session-{name:032x}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let root = TestRoot(path);
        let helper = ExperimentalLanHelper::open(
            root.0.clone(),
            super::super::ExperimentalStoreChannel::Development,
            Instant::now() + Duration::from_secs(3),
        )
        .await
        .unwrap();
        let deadline = Instant::now() - Duration::from_millis(1);
        let handle = PendingHandle([0; 16]);
        assert!(matches!(
            helper.record(handle, deadline).await,
            Err(StoreError::Timeout)
        ));
        let route = "127.0.0.1:1".parse().unwrap();
        assert!(matches!(
            helper
                .authorize_session(handle, route, ALPNS, deadline)
                .await,
            Err(Error::Timeout)
        ));
    }

    pub(super) async fn channels() -> (
        Channel,
        Channel,
        super::super::DeviceIdentity,
        super::super::DeviceIdentity,
    ) {
        channels_offering(ALPNS, ALPNS).await
    }
    pub(super) async fn channels_offering(
        host_alpns: &[&'static [u8]],
        helper_alpns: &[&'static [u8]],
    ) -> (
        Channel,
        Channel,
        super::super::DeviceIdentity,
        super::super::DeviceIdentity,
    ) {
        let host = super::super::DeviceIdentity::generate_ephemeral().unwrap();
        let helper = super::super::DeviceIdentity::generate_ephemeral().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, server) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (client, server) = tokio::join!(
            Channel::session_client_offering(
                client.unwrap(),
                &helper,
                *host.public_key(),
                helper_alpns
            ),
            Channel::session_host_offering(server.unwrap().0, &host, host_alpns)
        );
        (server.unwrap(), client.unwrap(), host, helper)
    }
    async fn pending_pair(
        lifetime: Duration,
    ) -> (
        crate::PendingRequest,
        tokio::task::JoinHandle<Result<admission::AdmissionResponse, Error>>,
        impl Fn(),
    ) {
        let (server, client, host, helper) = channels().await;
        let (host_lease, cancel) = Lease::fixture(Duration::from_secs(2));
        let (helper_lease, _cancel_helper) = Lease::fixture(Duration::from_secs(2));
        let server = ProvenConnection::seal(server, host.public_key(), host_lease).unwrap();
        let client = ProvenConnection::seal(client, helper.public_key(), helper_lease).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let connecting = tokio::spawn(async move {
            let direct = crate::DesktopRequest {
                transport: crate::Transport::Direct,
                features: crate::Features::default(),
            };
            admission::prepare_verified(client, None, None, deadline)
                .await?
                .asking(direct)
                .request(Operation::Desktop, deadline)
                .await
        });
        let AuthenticatedIntent::Desktop(pending) = admission::authenticate_verified(
            server,
            "a".repeat(64).parse().unwrap(),
            Instant::now() + lifetime,
        )
        .await
        .unwrap() else {
            panic!("expected desktop");
        };
        (pending, connecting, cancel)
    }
    #[tokio::test]
    async fn retained_pending_request_closes_exact_tls_socket_on_revocation() {
        let (pending, connecting, cancel) = pending_pair(Duration::from_secs(5)).await;
        cancel();
        let result = tokio::time::timeout(Duration::from_secs(1), connecting)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(Error::Io)));
        let service = crate::DesktopService::with_direct(crate::Features::default());
        assert!(matches!(
            pending.desktop(&service).await,
            Err(Error::Unauthorized)
        ));
    }
    #[tokio::test]
    async fn retained_pending_request_closes_at_absolute_admission_deadline() {
        let (pending, connecting, _cancel) = pending_pair(Duration::from_millis(200)).await;
        let result = tokio::time::timeout(Duration::from_secs(1), connecting)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(Error::Io)));
        let service = crate::DesktopService::with_direct(crate::Features::default());
        assert!(matches!(
            pending.desktop(&service).await,
            Err(Error::HandshakeTimeout)
        ));
    }
    #[tokio::test]
    async fn accepted_session_disarms_pending_deadline_watch() {
        let (pending, connecting, _cancel) = pending_pair(Duration::from_millis(200)).await;
        let service = crate::DesktopService::with_direct(crate::Features::default());
        let (host, helper) = tokio::join!(pending.desktop(&service), async {
            connecting.await.unwrap()?.desktop().await
        });
        let mut host = host.unwrap();
        let mut helper = helper.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        host.send(crate::Signal::Disconnect).await.unwrap();
        assert!(matches!(
            helper.receive(Duration::from_secs(1)).await,
            Ok(Some(crate::Signal::Disconnect))
        ));
        host.close().await.unwrap();
        helper.close().await.unwrap();
    }
    #[tokio::test]
    async fn session_alpn_rejects_evidence_and_pairing_connections() {
        for durable in [false, true] {
            let host = super::super::DeviceIdentity::generate_ephemeral().unwrap();
            let helper = super::super::DeviceIdentity::generate_ephemeral().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (client, server) = tokio::join!(
                TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept()
            );
            let server = Channel::session_host(server.unwrap().0, &host);
            let client = async {
                if durable {
                    Channel::durable_client(client.unwrap(), &helper, Some(*host.public_key()))
                        .await
                } else {
                    Channel::client(client.unwrap(), &helper).await
                }
            };
            let (server, client) = tokio::join!(server, client);
            assert!(server.is_err());
            assert!(client.is_err());
        }
    }
    #[tokio::test]
    async fn wrong_host_key_is_rejected_during_tls_handshake() {
        let host = super::super::DeviceIdentity::generate_ephemeral().unwrap();
        let helper = super::super::DeviceIdentity::generate_ephemeral().unwrap();
        let wrong = super::super::DeviceIdentity::generate_ephemeral().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, server) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (server, client) = tokio::join!(
            Channel::session_host(server.unwrap().0, &host),
            Channel::session_client_offering(client.unwrap(), &helper, *wrong.public_key(), ALPNS)
        );
        assert!(server.is_err());
        assert!(matches!(
            client,
            Err(super::super::ExchangeError::PeerMismatch)
        ));
    }
}
