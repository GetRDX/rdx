use opaque_ke::{ClientLogin, ClientLoginFinishParameters, CredentialResponse};
#[cfg(feature = "host")]
use opaque_ke::{CredentialFinalization, CredentialRequest, ServerLogin, ServerLoginParameters};
use rand08::rngs::OsRng;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use zeroize::Zeroizing;

#[cfg(feature = "host")]
use super::PairingWindow;
use super::{
    password_work, random, tls::Channel, DeviceIdentity, EnrollmentEvidence, ExchangeError,
    PairingCode, Suite,
};

const VERSION: u16 = 1;
const SUITE: u16 = 1;
const EVIDENCE_SCOPE: u8 = 1;
pub(super) const MAX_FRAME: usize = 1024;
const HOST_HELLO: u8 = 1;
const CLIENT_HELLO: u8 = 2;
pub(super) const KE1: u8 = 3;
pub(super) const KE2: u8 = 4;
pub(super) const KE3: u8 = 5;
const ACK: u8 = 6;

pub(super) async fn write_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    tag: u8,
    payload: &[u8],
) -> Result<(), ExchangeError> {
    if payload.len() > MAX_FRAME {
        return Err(ExchangeError::Protocol);
    }
    stream
        .write_u8(tag)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    stream
        .write_u16(payload.len() as u16)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    stream
        .write_all(payload)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    stream.flush().await.map_err(|_| ExchangeError::Transport)
}

pub(super) async fn read_frame(
    stream: &mut (impl AsyncRead + Unpin),
    expected_tag: u8,
) -> Result<Zeroizing<Vec<u8>>, ExchangeError> {
    let tag = stream
        .read_u8()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    let len = usize::from(
        stream
            .read_u16()
            .await
            .map_err(|_| ExchangeError::Transport)?,
    );
    if tag != expected_tag || len > MAX_FRAME {
        return Err(ExchangeError::Protocol);
    }
    let mut payload = Zeroizing::new(vec![0; len]);
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    Ok(payload)
}

pub(super) struct HostHello {
    pub instance: [u8; 16],
    pub pairing: [u8; 16],
    pub nonce: [u8; 32],
    pub remaining_ms: u32,
}
impl HostHello {
    #[cfg(feature = "host")]
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(73);
        out.extend_from_slice(&VERSION.to_be_bytes());
        out.extend_from_slice(&SUITE.to_be_bytes());
        out.extend_from_slice(&self.instance);
        out.extend_from_slice(&self.pairing);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.remaining_ms.to_be_bytes());
        out.push(EVIDENCE_SCOPE);
        out
    }
    pub async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Result<Self, ExchangeError> {
        let p = read_frame(stream, HOST_HELLO).await?;
        if p.len() != 73
            || p[..2] != VERSION.to_be_bytes()
            || p[2..4] != SUITE.to_be_bytes()
            || p[72] != EVIDENCE_SCOPE
        {
            return Err(ExchangeError::Protocol);
        }
        let remaining_ms =
            u32::from_be_bytes(p[68..72].try_into().map_err(|_| ExchangeError::Protocol)?);
        if remaining_ms == 0 || remaining_ms > 120_000 {
            return Err(ExchangeError::Protocol);
        }
        Ok(Self {
            instance: p[4..20].try_into().map_err(|_| ExchangeError::Protocol)?,
            pairing: p[20..36].try_into().map_err(|_| ExchangeError::Protocol)?,
            nonce: p[36..68].try_into().map_err(|_| ExchangeError::Protocol)?,
            remaining_ms,
        })
    }
}

pub(super) struct ClientHello {
    pub transaction: [u8; 16],
    pub nonce: [u8; 32],
}
impl ClientHello {
    pub fn fresh() -> Result<Self, ExchangeError> {
        Ok(Self {
            transaction: random()?,
            nonce: random()?,
        })
    }
    pub async fn write(&self, stream: &mut (impl AsyncWrite + Unpin)) -> Result<(), ExchangeError> {
        let mut p = Vec::with_capacity(49);
        p.extend_from_slice(&self.transaction);
        p.extend_from_slice(&self.nonce);
        p.push(EVIDENCE_SCOPE);
        write_frame(stream, CLIENT_HELLO, &p).await
    }
    #[cfg(feature = "host")]
    async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Result<Self, ExchangeError> {
        let p = read_frame(stream, CLIENT_HELLO).await?;
        if p.len() != 49 || p[48] != EVIDENCE_SCOPE {
            return Err(ExchangeError::Protocol);
        }
        Ok(Self {
            transaction: p[..16].try_into().map_err(|_| ExchangeError::Protocol)?,
            nonce: p[16..48].try_into().map_err(|_| ExchangeError::Protocol)?,
        })
    }
}

pub(super) fn context(
    host: &HostHello,
    client: &ClientHello,
    host_key: &[u8; 44],
    client_key: &[u8; 44],
    exporter: &[u8; 32],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(300);
    out.extend_from_slice(b"RDX-LAN-OPAQUE-CONTEXT\0");
    out.extend_from_slice(&VERSION.to_be_bytes());
    out.extend_from_slice(&SUITE.to_be_bytes());
    out.extend_from_slice(b"host\0client\0");
    out.extend_from_slice(host_key);
    out.extend_from_slice(client_key);
    out.extend_from_slice(&host.instance);
    out.extend_from_slice(&host.pairing);
    out.extend_from_slice(&client.transaction);
    out.extend_from_slice(&host.nonce);
    out.extend_from_slice(&client.nonce);
    out.extend_from_slice(b"monotonic-remaining-ms\0");
    out.extend_from_slice(&host.remaining_ms.to_be_bytes());
    out.extend_from_slice(&[EVIDENCE_SCOPE, EVIDENCE_SCOPE]);
    out.extend_from_slice(exporter);
    out
}

fn evidence(
    identity: &DeviceIdentity,
    channel: &Channel,
    host: &HostHello,
    client: &ClientHello,
    context: &[u8],
) -> EnrollmentEvidence {
    EnrollmentEvidence {
        local_key: *identity.public_key(),
        peer_key: channel.peer_key,
        host_instance: host.instance,
        pairing_id: host.pairing,
        transaction_id: client.transaction,
        context_digest: Sha256::digest(context).into(),
    }
}

#[cfg(feature = "host")]
pub(super) async fn host(
    socket: TcpStream,
    identity: &DeviceIdentity,
    window: &PairingWindow,
) -> Result<EnrollmentEvidence, ExchangeError> {
    let mut channel = Channel::host(socket, identity).await?;
    let host = HostHello {
        instance: window.0.instance,
        pairing: window.0.pairing,
        nonce: random()?,
        remaining_ms: window.remaining_ms()?,
    };
    write_frame(&mut channel.stream, HOST_HELLO, &host.encode()).await?;
    let client = ClientHello::read(&mut channel.stream).await?;
    let request =
        CredentialRequest::<Suite>::deserialize(&read_frame(&mut channel.stream, KE1).await?)
            .map_err(|_| ExchangeError::Protocol)?;
    let attempt = window.accepted_start().await?;
    let context = context(
        &host,
        &client,
        identity.public_key(),
        &channel.peer_key,
        &channel.exporter,
    );
    let parameters = ServerLoginParameters {
        context: Some(&context),
        identifiers: Default::default(),
    };
    let start = ServerLogin::start(
        &mut OsRng,
        &window.0.registration.setup,
        Some(window.0.registration.record.clone()),
        request,
        &host.pairing,
        parameters.clone(),
    )
    .map_err(|_| ExchangeError::Authentication)?;
    write_frame(&mut channel.stream, KE2, &start.message.serialize()).await?;
    let finalization =
        CredentialFinalization::<Suite>::deserialize(&read_frame(&mut channel.stream, KE3).await?)
            .map_err(|_| ExchangeError::Protocol)?;
    let _finish = start
        .state
        .finish(finalization, parameters)
        .map_err(|_| ExchangeError::Authentication)?;
    attempt.finalize()?;
    let result = evidence(identity, &channel, &host, &client, &context);
    write_frame(&mut channel.stream, ACK, result.context_digest()).await?;
    channel
        .stream
        .shutdown()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    Ok(result)
}

pub(super) async fn client(
    socket: TcpStream,
    identity: &DeviceIdentity,
    code: PairingCode,
) -> Result<EnrollmentEvidence, ExchangeError> {
    let mut channel = Channel::client(socket, identity).await?;
    let host = HostHello::read(&mut channel.stream).await?;
    let client = ClientHello::fresh()?;
    client.write(&mut channel.stream).await?;
    let start = ClientLogin::<Suite>::start(&mut OsRng, code.0.as_ref())
        .map_err(|_| ExchangeError::Crypto)?;
    write_frame(&mut channel.stream, KE1, &start.message.serialize()).await?;
    let response =
        CredentialResponse::<Suite>::deserialize(&read_frame(&mut channel.stream, KE2).await?)
            .map_err(|_| ExchangeError::Protocol)?;
    let context = context(
        &host,
        &client,
        &channel.peer_key,
        identity.public_key(),
        &channel.exporter,
    );
    let result = evidence(identity, &channel, &host, &client, &context);
    let finish = password_work(move || {
        start
            .state
            .finish(
                &mut OsRng,
                code.0.as_ref(),
                response,
                ClientLoginFinishParameters::new(
                    Some(&context),
                    Default::default(),
                    Some(&super::ksf()),
                ),
            )
            .map_err(|_| ExchangeError::Authentication)
    })
    .await?;
    write_frame(&mut channel.stream, KE3, &finish.message.serialize()).await?;
    let acknowledgement = read_frame(&mut channel.stream, ACK).await?;
    if acknowledgement.as_slice() != result.context_digest {
        return Err(ExchangeError::Authentication);
    }
    channel
        .stream
        .shutdown()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    Ok(result)
}
