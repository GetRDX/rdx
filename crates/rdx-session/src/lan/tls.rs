use std::sync::Arc;

use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use rustls::{
    client::{
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        AlwaysResolvesClientRawPublicKeys, Resumption,
    },
    crypto::{ring as provider, verify_tls13_signature_with_raw_key},
    pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer,
        UnixTime,
    },
    server::danger::{ClientCertVerified, ClientCertVerifier},
    sign::CertifiedKey,
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error,
    SignatureScheme,
};
#[cfg(feature = "host")]
use rustls::{
    server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage},
    ServerConfig,
};
use tokio::net::TcpStream;
#[cfg(feature = "host")]
use tokio_rustls::TlsAcceptor;
use tokio_rustls::{TlsConnector, TlsStream};

use super::ExchangeError;

const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const ALPN: &[u8] = b"rdx-lan/1";
const DURABLE_ALPN: &[u8] = b"rdx-lan-pair/2";

/// An Ed25519 TLS identity. Loaded identities grant no peer authorization.
#[derive(Clone)]
pub struct DeviceIdentity {
    certified: Arc<CertifiedKey>,
    spki: [u8; 44],
}

impl DeviceIdentity {
    pub fn generate_ephemeral() -> Result<Self, ExchangeError> {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| ExchangeError::Crypto)?;
        Self::from_pkcs8(pkcs8.as_ref())
    }

    pub(super) fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, ExchangeError> {
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|_| ExchangeError::Crypto)?;
        let mut spki = [0; 44];
        spki[..12].copy_from_slice(&SPKI_PREFIX);
        spki[12..].copy_from_slice(pair.public_key().as_ref());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.to_vec()));
        let signing =
            provider::sign::any_supported_type(&key).map_err(|_| ExchangeError::Crypto)?;
        Ok(Self {
            certified: Arc::new(CertifiedKey::new(
                vec![CertificateDer::from(spki.to_vec())],
                signing,
            )),
            spki,
        })
    }

    pub fn public_key(&self) -> &[u8; 44] {
        &self.spki
    }

    /// This key's Ed25519 signature over [`labelled`]: `label`, a zero byte and then
    /// `body`. Nothing is signed without a label, or under one that begins with a space: a
    /// TLS 1.3 handshake signature by the same key is made over bytes that begin with 64
    /// spaces, and what is signed here must never stand for one. A label that holds a zero
    /// byte is refused too, since the first zero byte is where the label ends.
    #[cfg(feature = "host")]
    pub(super) fn sign(&self, label: &[u8], body: &[u8]) -> Result<[u8; 64], ExchangeError> {
        if label.is_empty() || label[0] == b' ' || label.contains(&0) {
            return Err(ExchangeError::Crypto);
        }
        let message = labelled(label, body);
        let signer = self
            .certified
            .key
            .choose_scheme(&[SignatureScheme::ED25519])
            .ok_or(ExchangeError::Crypto)?;
        let signature = signer.sign(&message).map_err(|_| ExchangeError::Crypto)?;
        signature.try_into().map_err(|_| ExchangeError::Crypto)
    }
}

/// The message a key signs for `body` under `label`: the label, a zero byte that ends it,
/// and the body. Whoever verifies such a signature puts the message together here too.
pub(super) fn labelled(label: &[u8], body: &[u8]) -> Vec<u8> {
    [label, &[0], body].concat()
}

/// Whether `signature` is the Ed25519 signature of the key with the SPKI `key` over `message`.
pub(super) fn verify(key: &[u8; 44], message: &[u8], signature: &[u8; 64]) -> bool {
    valid_key(key)
        && ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key[12..])
            .verify(message, signature)
            .is_ok()
}

#[derive(Debug)]
struct ProvisionalKey;

#[derive(Debug)]
struct PinnedKey([u8; 44]);
impl ServerCertVerifier for PinnedKey {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        canonical_key(cert, chain)?;
        if cert.as_ref() != self.0 {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

pub(super) fn valid_key(key: &[u8]) -> bool {
    key.len() == 44 && key[..12] == SPKI_PREFIX
}

fn canonical_key(cert: &CertificateDer<'_>, chain: &[CertificateDer<'_>]) -> Result<(), Error> {
    if !chain.is_empty() || cert.len() != 44 || cert.as_ref()[..12] != SPKI_PREFIX {
        return Err(Error::General("invalid Ed25519 raw public key".into()));
    }
    Ok(())
}

fn signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, Error> {
    canonical_key(cert, &[])?;
    if dss.scheme != SignatureScheme::ED25519 {
        return Err(Error::General("Ed25519 required".into()));
    }
    verify_tls13_signature_with_raw_key(
        message,
        &SubjectPublicKeyInfoDer::from(cert.as_ref()),
        dss,
        &provider::default_provider().signature_verification_algorithms,
    )
}

impl ServerCertVerifier for ProvisionalKey {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        canonical_key(cert, chain)?;
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for ProvisionalKey {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        canonical_key(cert, chain)?;
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn client_config(identity: &DeviceIdentity) -> Result<Arc<ClientConfig>, ExchangeError> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| ExchangeError::Crypto)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ProvisionalKey))
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(
            identity.certified.clone(),
        )));
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.resumption = Resumption::disabled();
    config.enable_early_data = false;
    config.key_log = Arc::new(rustls::NoKeyLog);
    Ok(Arc::new(config))
}

#[cfg(feature = "host")]
fn server_config(identity: &DeviceIdentity) -> Result<Arc<ServerConfig>, ExchangeError> {
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| ExchangeError::Crypto)?
        .with_client_cert_verifier(Arc::new(ProvisionalKey))
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(
            identity.certified.clone(),
        )));
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
    config.key_log = Arc::new(rustls::NoKeyLog);
    Ok(Arc::new(config))
}

pub(super) struct Channel {
    pub stream: TlsStream<TcpStream>,
    pub peer_key: [u8; 44],
    pub exporter: [u8; 32],
    /// The authenticated ALPN both sides agreed on, which selects optional session capabilities.
    pub alpn: &'static [u8],
}

/// How a helper's session handshake failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Handshake {
    /// The host offers none of the ALPNs the helper offered, as a host from before one does.
    NoCommonProtocol,
    Failed(ExchangeError),
}
impl From<ExchangeError> for Handshake {
    fn from(error: ExchangeError) -> Self {
        Self::Failed(error)
    }
}
impl From<Handshake> for ExchangeError {
    fn from(handshake: Handshake) -> Self {
        match handshake {
            Handshake::NoCommonProtocol => Self::Transport,
            Handshake::Failed(error) => error,
        }
    }
}

#[cfg(feature = "host")]
pub(super) enum NegotiatedChannel {
    Pairing(Channel),
    Session(Channel),
}

impl Channel {
    #[cfg(feature = "host")]
    pub async fn ingress(
        socket: TcpStream,
        identity: &DeviceIdentity,
    ) -> Result<NegotiatedChannel, ExchangeError> {
        // Every session ALPN, and last the frozen maintenance one, which a helper offers
        // alone: it never takes the place of a session ALPN a helper also offers.
        let sessions: Vec<&'static [u8]> = super::session::ALPNS
            .iter()
            .copied()
            .chain([super::session::MAINT_ALPN])
            .collect();
        let mut config = (*server_config(identity)?).clone();
        config.alpn_protocols = std::iter::once(DURABLE_ALPN)
            .chain(sessions.iter().copied())
            .map(<[u8]>::to_vec)
            .collect();
        let stream = TlsAcceptor::from(Arc::new(config))
            .accept(socket)
            .await
            .map_err(|_| ExchangeError::Transport)?;
        match stream.get_ref().1.alpn_protocol() {
            Some(DURABLE_ALPN) => Ok(NegotiatedChannel::Pairing(Self::observe_alpn(
                TlsStream::Server(stream),
                &[DURABLE_ALPN],
            )?)),
            Some(alpn) if sessions.contains(&alpn) => Ok(NegotiatedChannel::Session(
                Self::observe_alpn(TlsStream::Server(stream), &sessions)?,
            )),
            _ => Err(ExchangeError::Protocol),
        }
    }

    fn observe(stream: TlsStream<TcpStream>) -> Result<Self, ExchangeError> {
        Self::observe_alpn(stream, &[ALPN])
    }
    /// Accepts only a full TLS 1.3 handshake that negotiated one of `allowed`.
    fn observe_alpn(
        stream: TlsStream<TcpStream>,
        allowed: &[&'static [u8]],
    ) -> Result<Self, ExchangeError> {
        let (_, connection) = stream.get_ref();
        let alpn = allowed
            .iter()
            .copied()
            .find(|alpn| connection.alpn_protocol() == Some(*alpn))
            .ok_or(ExchangeError::Protocol)?;
        if connection.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3)
            || connection.handshake_kind() != Some(rustls::HandshakeKind::Full)
        {
            return Err(ExchangeError::Protocol);
        }
        let certs = connection
            .peer_certificates()
            .ok_or(ExchangeError::Protocol)?;
        if certs.len() != 1 {
            return Err(ExchangeError::Protocol);
        }
        canonical_key(&certs[0], &[]).map_err(|_| ExchangeError::Protocol)?;
        let peer_key = certs[0]
            .as_ref()
            .try_into()
            .map_err(|_| ExchangeError::Protocol)?;
        let exporter = match &stream {
            TlsStream::Client(stream) => stream.get_ref().1.export_keying_material(
                [0u8; 32],
                b"EXPORTER-Channel-Binding",
                Some(&[]),
            ),
            TlsStream::Server(stream) => stream.get_ref().1.export_keying_material(
                [0u8; 32],
                b"EXPORTER-Channel-Binding",
                Some(&[]),
            ),
        }
        .map_err(|_| ExchangeError::Crypto)?;
        Ok(Self {
            stream,
            peer_key,
            exporter,
            alpn,
        })
    }

    pub async fn durable_client(
        socket: TcpStream,
        identity: &DeviceIdentity,
        pin: Option<[u8; 44]>,
    ) -> Result<Self, ExchangeError> {
        let mut config = (*client_config(identity)?).clone();
        config.alpn_protocols = vec![DURABLE_ALPN.to_vec()];
        if let Some(pin) = pin {
            config
                .dangerous()
                .set_certificate_verifier(Arc::new(PinnedKey(pin)));
        }
        let stream = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from("pairing.invalid").map_err(|_| ExchangeError::Protocol)?,
                socket,
            )
            .await
            .map_err(|_| ExchangeError::Transport)?;
        Self::observe_alpn(TlsStream::Client(stream), &[DURABLE_ALPN])
    }
    /// [`Self::session_client`] with its failure as every other exchange reports one, for
    /// tests that act as a helper, an older one among them.
    #[cfg(test)]
    pub(super) async fn session_client_offering(
        socket: TcpStream,
        identity: &DeviceIdentity,
        pin: [u8; 44],
        offered: &[&'static [u8]],
    ) -> Result<Self, ExchangeError> {
        Self::session_client(socket, identity, pin, offered)
            .await
            .map_err(ExchangeError::from)
    }
    /// A helper offers the session ALPNs its request needs, and tells a host that has none
    /// of them apart ([`Handshake::NoCommonProtocol`]). That is the host's TLS alert, which is
    /// not authenticated: it can only turn a request away, never let anybody in.
    pub(super) async fn session_client(
        socket: TcpStream,
        identity: &DeviceIdentity,
        pin: [u8; 44],
        offered: &[&'static [u8]],
    ) -> Result<Self, Handshake> {
        let mut config = (*client_config(identity)?).clone();
        config.alpn_protocols = offered.iter().map(|alpn| alpn.to_vec()).collect();
        config
            .dangerous()
            .set_certificate_verifier(Arc::new(PinnedKey(pin)));
        let stream = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from("session.invalid").map_err(|_| ExchangeError::Protocol)?,
                socket,
            )
            .await
            .map_err(|error| {
                match error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<Error>())
                {
                    Some(Error::InvalidCertificate(
                        CertificateError::ApplicationVerificationFailure,
                    )) => Handshake::Failed(ExchangeError::PeerMismatch),
                    Some(Error::AlertReceived(rustls::AlertDescription::NoApplicationProtocol)) => {
                        Handshake::NoCommonProtocol
                    }
                    _ => Handshake::Failed(ExchangeError::Transport),
                }
            })?;
        Self::observe_alpn(TlsStream::Client(stream), offered).map_err(Handshake::Failed)
    }
    #[cfg(test)]
    pub async fn session_host(
        socket: TcpStream,
        identity: &DeviceIdentity,
    ) -> Result<Self, ExchangeError> {
        Self::session_host_offering(socket, identity, super::session::ALPNS).await
    }
    /// Acts as a host that supports only `offered`, such as an older host.
    #[cfg(test)]
    pub(super) async fn session_host_offering(
        socket: TcpStream,
        identity: &DeviceIdentity,
        offered: &[&'static [u8]],
    ) -> Result<Self, ExchangeError> {
        let mut config = (*server_config(identity)?).clone();
        config.alpn_protocols = offered.iter().map(|alpn| alpn.to_vec()).collect();
        let stream = TlsAcceptor::from(Arc::new(config))
            .accept(socket)
            .await
            .map_err(|_| ExchangeError::Transport)?;
        Self::observe_alpn(TlsStream::Server(stream), offered)
    }

    pub async fn client(
        socket: TcpStream,
        identity: &DeviceIdentity,
    ) -> Result<Self, ExchangeError> {
        let stream = TlsConnector::from(client_config(identity)?)
            .connect(
                ServerName::try_from("enrollment.invalid").map_err(|_| ExchangeError::Protocol)?,
                socket,
            )
            .await
            .map_err(|_| ExchangeError::Transport)?;
        Self::observe(TlsStream::Client(stream))
    }

    #[cfg(feature = "host")]
    pub async fn host(socket: TcpStream, identity: &DeviceIdentity) -> Result<Self, ExchangeError> {
        let stream = TlsAcceptor::from(server_config(identity)?)
            .accept(socket)
            .await
            .map_err(|_| ExchangeError::Transport)?;
        Self::observe(TlsStream::Server(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisional_key_parser_requires_canonical_spki_and_ed25519_scheme() {
        let identity = DeviceIdentity::generate_ephemeral().unwrap();
        let cert = CertificateDer::from(identity.spki.to_vec());
        assert!(canonical_key(&cert, &[]).is_ok());
        assert!(canonical_key(&cert, std::slice::from_ref(&cert)).is_err());
        let mut malformed = identity.spki.to_vec();
        malformed[5] ^= 1;
        assert!(canonical_key(&CertificateDer::from(malformed), &[]).is_err());
        assert_eq!(
            ServerCertVerifier::supported_verify_schemes(&ProvisionalKey),
            vec![SignatureScheme::ED25519]
        );
    }
    /// The key that signs here is the one a TLS handshake proves. Bytes that a caller could
    /// choose freely, or that could begin as a handshake's do, are signed for nobody.
    #[test]
    fn nothing_is_signed_without_a_label_that_no_handshake_signature_begins_with() {
        let identity = DeviceIdentity::generate_ephemeral().unwrap();
        let signed = identity.sign(b"RDX-FIXTURE/1", b"body").unwrap();
        // The zero byte that ends the label is this function's own to write.
        assert!(verify(
            identity.public_key(),
            b"RDX-FIXTURE/1\0body",
            &signed
        ));
        for label in [&b""[..], b" RDX-FIXTURE/1", &[b' '; 64], b"RDX\0FIXTURE"] {
            assert_eq!(identity.sign(label, b"body"), Err(ExchangeError::Crypto));
        }
    }

    #[tokio::test]
    async fn both_roles_reject_a_certificate_verify_from_the_wrong_signing_key() {
        for corrupt_host in [true, false] {
            let mut host_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let mut client_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let unrelated = DeviceIdentity::generate_ephemeral().unwrap();
            let corrupt = if corrupt_host {
                &mut host_identity
            } else {
                &mut client_identity
            };
            corrupt.certified = Arc::new(CertifiedKey::new(
                vec![CertificateDer::from(corrupt.spki.to_vec())],
                unrelated.certified.key.clone(),
            ));
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let host = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                Channel::host(socket, &host_identity).await
            });
            let client =
                Channel::client(TcpStream::connect(address).await.unwrap(), &client_identity).await;
            if corrupt_host {
                assert!(client.is_err());
            } else {
                // TLS clients can finish locally before the server rejects client CertificateVerify.
                if let Ok(mut channel) = client {
                    use tokio::io::AsyncReadExt;
                    assert!(channel.stream.read_u8().await.is_err());
                }
            }
            assert!(host.await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn missing_alpn_is_rejected_before_any_enrollment_frame() {
        let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            Channel::host(socket, &host_identity).await
        });
        let mut config = (*client_config(&client_identity).unwrap()).clone();
        config.alpn_protocols.clear();
        let client = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from("enrollment.invalid").unwrap(),
                TcpStream::connect(address).await.unwrap(),
            )
            .await;
        if let Ok(stream) = client {
            assert!(Channel::observe(TlsStream::Client(stream)).is_err());
        }
        assert!(host.await.unwrap().is_err());
    }
    #[tokio::test]
    async fn remembered_session_v1_alpn_is_rejected_by_v2_listener() {
        let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            Channel::session_host(socket, &host_identity).await
        });
        let mut config = (*client_config(&client_identity).unwrap()).clone();
        config.alpn_protocols = vec![b"rdx-lan-session/1".to_vec()];
        let client = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from("session.invalid").unwrap(),
                TcpStream::connect(address).await.unwrap(),
            )
            .await;
        assert!(client.is_err());
        assert!(host.await.unwrap().is_err());
    }
    /// A development build once let a device in without a pairing under a protocol name of
    /// its own, which was never released. A listener has no protocol of that name, so a
    /// helper that offers only that is turned away in the handshake exactly as one that
    /// offers a name no listener ever had, before a frame of either is read.
    #[tokio::test]
    async fn a_helper_that_offers_only_the_removed_protocol_is_refused_as_any_unknown_one_is() {
        use rustls::AlertDescription::NoApplicationProtocol;
        let mut refusals = Vec::new();
        for offered in [&b"rdx-lan-open/1"[..], b"rdx-lan-unknown/9"] {
            let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let host = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                Channel::ingress(socket, &host_identity).await.map(|_| ())
            });
            let mut config = (*client_config(&client_identity).unwrap()).clone();
            config.alpn_protocols = vec![offered.to_vec()];
            let name = ServerName::try_from("session.invalid").unwrap();
            let socket = TcpStream::connect(address).await.unwrap();
            let connected = TlsConnector::from(Arc::new(config)).connect(name, socket);
            let failure = connected.await.expect_err("no protocol in common");
            let alert = failure
                .get_ref()
                .and_then(|source| source.downcast_ref::<Error>());
            refusals.push((alert.cloned(), host.await.unwrap()));
        }
        let unknown = (
            Some(Error::AlertReceived(NoApplicationProtocol)),
            Err(ExchangeError::Transport),
        );
        assert_eq!(refusals, [unknown.clone(), unknown]);
    }
    /// Session protocols 3 and 4 share no admission frame, so a peer of one must not get as
    /// far as a frame of the other. A helper of protocol 3 finds no protocol in common with
    /// this listener, and this helper finds none with a host of protocol 3: both are turned
    /// away in the TLS handshake. The pairing protocol is untouched, so the pairing stays.
    #[tokio::test]
    async fn a_peer_of_session_protocol_3_is_turned_away_in_the_handshake_whichever_end_it_is() {
        const PROTOCOL_3: &[&[u8]] = &[
            b"rdx-lan-session/3+platform+name",
            b"rdx-lan-session/3+platform",
            b"rdx-lan-session/3",
        ];
        for is_host_older in [false, true] {
            let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let pin = *host_identity.public_key();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let host = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                if is_host_older {
                    let older = Channel::session_host_offering(socket, &host_identity, PROTOCOL_3);
                    older.await.map(|_| ())
                } else {
                    Channel::ingress(socket, &host_identity).await.map(|_| ())
                }
            });
            let offered = if is_host_older {
                super::super::session::ALPNS
            } else {
                PROTOCOL_3
            };
            let socket = TcpStream::connect(address).await.unwrap();
            let helper =
                Channel::session_client_offering(socket, &client_identity, pin, offered).await;
            let ends = (helper.map(|_| ()), host.await.unwrap());
            let no_protocol = Err(ExchangeError::Transport);
            assert_eq!(ends, (no_protocol, no_protocol), "{is_host_older}");
        }
    }
    #[tokio::test]
    async fn listener_prefers_the_newest_session_alpn_it_has_and_still_serves_older_peers() {
        use super::super::session::{ALPN as SESSION, ALPNS, NAME_ALPN, PLATFORM_ALPN};
        for (offered, expected) in [
            (ALPNS, NAME_ALPN),
            (&[NAME_ALPN, PLATFORM_ALPN, SESSION][..], NAME_ALPN),
            (&[SESSION, PLATFORM_ALPN, NAME_ALPN][..], NAME_ALPN),
            (&[PLATFORM_ALPN, SESSION][..], PLATFORM_ALPN),
            (&[SESSION, PLATFORM_ALPN][..], PLATFORM_ALPN),
            (&[SESSION][..], SESSION),
        ] {
            let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let pin = *host_identity.public_key();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let host = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                Channel::ingress(socket, &host_identity).await
            });
            let client = Channel::session_client_offering(
                TcpStream::connect(address).await.unwrap(),
                &client_identity,
                pin,
                offered,
            )
            .await
            .unwrap();
            let Ok(NegotiatedChannel::Session(host)) = host.await.unwrap() else {
                panic!("expected a session channel");
            };
            assert_eq!(client.alpn, expected);
            assert_eq!(host.alpn, expected);
            assert_eq!(client.exporter, host.exporter);
        }
    }
    #[tokio::test]
    async fn each_side_falls_back_to_the_newest_session_alpn_the_other_has() {
        use super::super::session::{ALPN as SESSION, ALPNS, NAME_ALPN, PLATFORM_ALPN};
        // Every generation of host and helper, by the list each one offers.
        let base = &[SESSION][..];
        let platform = &[PLATFORM_ALPN, SESSION][..];
        let name = &[NAME_ALPN, PLATFORM_ALPN, SESSION][..];
        for (host_alpns, helper_alpns, expected) in [
            (name, name, NAME_ALPN),
            (platform, name, PLATFORM_ALPN),
            (base, name, SESSION),
            (name, platform, PLATFORM_ALPN),
            (name, base, SESSION),
            (base, ALPNS, SESSION),
        ] {
            let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let pin = *host_identity.public_key();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let host = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                Channel::session_host_offering(socket, &host_identity, host_alpns).await
            });
            let client = Channel::session_client_offering(
                TcpStream::connect(address).await.unwrap(),
                &client_identity,
                pin,
                helper_alpns,
            )
            .await
            .unwrap();
            assert_eq!(client.alpn, expected);
            assert_eq!(host.await.unwrap().unwrap().alpn, expected);
        }
    }
    /// The maintenance ALPN is frozen: its name never changes, every listener takes it as a
    /// session channel, and it never takes the place of a session ALPN a helper offers too.
    /// A helper that offers it to a host from before it is told apart from a failed
    /// connection.
    #[tokio::test]
    async fn every_listener_takes_the_frozen_maintenance_alpn_and_never_prefers_it() {
        use super::super::session::{ALPNS, MAINT_ALPN};
        assert_eq!(MAINT_ALPN, b"rdx-lan-maint/1");
        let with_maintenance: Vec<&'static [u8]> =
            ALPNS.iter().copied().chain([MAINT_ALPN]).collect();
        for (offered, expected) in [
            (&[MAINT_ALPN][..], MAINT_ALPN),
            (&with_maintenance[..], ALPNS[0]),
        ] {
            let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
            let pin = *host_identity.public_key();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let host = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                Channel::ingress(socket, &host_identity).await
            });
            let socket = TcpStream::connect(address).await.unwrap();
            let client = Channel::session_client(socket, &client_identity, pin, offered);
            assert_eq!(client.await.unwrap().alpn, expected);
            let Ok(NegotiatedChannel::Session(host)) = host.await.unwrap() else {
                panic!("expected a session channel");
            };
            assert_eq!(host.alpn, expected);
        }
        let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let pin = *host_identity.public_key();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let older = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            Channel::session_host_offering(socket, &host_identity, ALPNS)
                .await
                .map(|_| ())
        });
        let socket = TcpStream::connect(address).await.unwrap();
        let client = Channel::session_client(socket, &client_identity, pin, &[MAINT_ALPN]);
        assert_eq!(client.await.err(), Some(Handshake::NoCommonProtocol));
        assert_eq!(older.await.unwrap(), Err(ExchangeError::Transport));
    }
    #[tokio::test]
    async fn listener_still_routes_pairing_connections_to_pairing() {
        let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
        let pin = *host_identity.public_key();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            Channel::ingress(socket, &host_identity).await
        });
        let client = Channel::durable_client(
            TcpStream::connect(address).await.unwrap(),
            &client_identity,
            Some(pin),
        )
        .await
        .unwrap();
        assert_eq!(client.alpn, DURABLE_ALPN);
        let Ok(NegotiatedChannel::Pairing(host)) = host.await.unwrap() else {
            panic!("expected a pairing channel");
        };
        assert_eq!(host.alpn, DURABLE_ALPN);
    }
}
