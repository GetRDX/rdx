use super::*;
#[cfg(feature = "host")]
use crate::lan::AcceptedAttempt;
use crate::lan::{ksf, password_work, random, tls::Channel, Suite};
use opaque_ke::{ClientLogin, ClientLoginFinishParameters, CredentialResponse};
#[cfg(feature = "host")]
use opaque_ke::{CredentialFinalization, CredentialRequest, ServerLogin, ServerLoginParameters};
use rand08::rngs::OsRng;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )),
    allow(dead_code)
)]
pub(in crate::lan) struct VerifiedServerFinish(Tuple);
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl VerifiedServerFinish {
    pub(crate) fn into_tuple(self) -> Tuple {
        self.0
    }
}
#[cfg(feature = "host")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
pub(in crate::lan) struct VerifiedKe3 {
    tuple: Tuple,
    attempt: AcceptedAttempt,
}
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl VerifiedKe3 {
    pub(crate) fn into_parts(self) -> (Tuple, AcceptedAttempt) {
        (self.tuple, self.attempt)
    }
}
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )),
    allow(dead_code)
)]
pub(in crate::lan) struct VerifiedReceipt(Receipt);
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl VerifiedReceipt {
    pub(crate) fn into_receipt(self) -> Receipt {
        self.0
    }
}
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )),
    allow(dead_code)
)]
pub(in crate::lan) struct VerifiedActivationAck(Receipt);
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl VerifiedActivationAck {
    pub(crate) fn into_receipt(self) -> Receipt {
        self.0
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(
    tag = "mode",
    content = "proof",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Mode {
    Enroll,
    Recover(Tuple),
    Activate(Receipt),
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    version: u16,
    scope: u8,
    mode: Mode,
    nonce: [u8; 32],
    binding: [u8; 32],
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    instance: [u8; 16],
    pairing: [u8; 16],
    remaining_ms: u32,
    generation: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientHello {
    transaction: [u8; 16],
    generation: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    receipt: Receipt,
    binding: [u8; 32],
}
const CHALLENGE: u8 = 20;
const OPEN: u8 = 21;
const HELLO: u8 = 22;
const CLIENT: u8 = 23;
const RECEIPT: u8 = 24;
const RESPONSE: u8 = 25;
async fn write(channel: &mut Channel, tag: u8, payload: &[u8]) -> Result<(), ExchangeError> {
    if payload.len() > 4096 {
        return Err(ExchangeError::Protocol);
    }
    channel
        .stream
        .write_u8(tag)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    channel
        .stream
        .write_u16(payload.len() as u16)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    channel
        .stream
        .write_all(payload)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    channel
        .stream
        .flush()
        .await
        .map_err(|_| ExchangeError::Transport)
}
async fn read(channel: &mut Channel, tag: u8) -> Result<Zeroizing<Vec<u8>>, ExchangeError> {
    let actual = channel
        .stream
        .read_u8()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    let length = channel
        .stream
        .read_u16()
        .await
        .map_err(|_| ExchangeError::Transport)? as usize;
    if actual != tag || length > 4096 {
        return Err(ExchangeError::Protocol);
    }
    let mut bytes = Zeroizing::new(vec![0; length]);
    channel
        .stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    Ok(bytes)
}
fn encode(value: &impl Serialize) -> Result<Vec<u8>, ExchangeError> {
    serde_json::to_vec(value).map_err(|_| ExchangeError::Protocol)
}
async fn send(channel: &mut Channel, tag: u8, value: &impl Serialize) -> Result<(), ExchangeError> {
    write(channel, tag, &encode(value)?).await
}
async fn receive<T: DeserializeOwned>(channel: &mut Channel, tag: u8) -> Result<T, ExchangeError> {
    serde_json::from_slice(&read(channel, tag).await?).map_err(|_| ExchangeError::Protocol)
}
fn binding(
    mode: &Mode,
    nonce: &[u8; 32],
    challenge: &[u8],
    host: &[u8; 44],
    helper: &[u8; 44],
    exporter: &[u8; 32],
) -> Result<[u8; 32], ExchangeError> {
    let mut hash = Sha256::new();
    hash.update(b"RDX-LAN-PAIR-2-REQUEST\0rdx-lan-pair/2\0");
    hash.update([2, 2]);
    hash.update(encode(mode)?);
    hash.update(nonce);
    hash.update(challenge);
    hash.update(host);
    hash.update(helper);
    hash.update(exporter);
    Ok(hash.finalize().into())
}
fn response_binding(receipt: &Receipt, request: &[u8; 32]) -> Result<[u8; 32], ExchangeError> {
    let mut h = Sha256::new();
    h.update(b"RDX-LAN-PAIR-2-RESPONSE\0");
    h.update(request);
    h.update(encode(receipt)?);
    Ok(h.finalize().into())
}
pub(super) fn digest_receipt(receipt: &Receipt) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(receipt).expect("receipt encoding")).into()
}
fn tuple(
    hello: &Hello,
    client: &ClientHello,
    host: &[u8; 44],
    helper: &[u8; 44],
    open: &Open,
) -> Result<Tuple, ExchangeError> {
    let mut tuple = Tuple {
        version: 2,
        suite: 1,
        scope: 2,
        host_key: Key::new(host),
        helper_key: Key::new(helper),
        instance: hello.instance,
        pairing: hello.pairing,
        transaction: client.transaction,
        context: [0; 32],
        remaining_ms: hello.remaining_ms,
        host_generation: hello.generation,
        helper_generation: client.generation,
    };
    tuple.validate().map_err(|_| ExchangeError::Protocol)?;
    let mut h = Sha256::new();
    h.update(b"RDX-LAN-PAIR-2-OPAQUE\0host\0helper\0");
    h.update(encode(&tuple)?);
    h.update(open.binding);
    tuple.context = h.finalize().into();
    Ok(tuple)
}
async fn open_client(
    channel: &mut Channel,
    mode: Mode,
    identity: &DeviceIdentity,
) -> Result<Open, ExchangeError> {
    let challenge = read(channel, CHALLENGE).await?;
    if challenge.len() != 32 {
        return Err(ExchangeError::Protocol);
    }
    let nonce = random()?;
    let binding = binding(
        &mode,
        &nonce,
        &challenge,
        &channel.peer_key,
        identity.public_key(),
        &channel.exporter,
    )?;
    let open = Open {
        version: 2,
        scope: 2,
        mode,
        nonce,
        binding,
    };
    send(channel, OPEN, &open).await?;
    Ok(open)
}
#[cfg(feature = "host")]
pub(in crate::lan) async fn host(
    host: &ExperimentalLanHost,
    mut channel: Channel,
    claim: &crate::lan::SlotClaim<'_>,
    open_by: Instant,
    until: Instant,
) -> Result<HostHandled, ExchangeError> {
    let challenge: [u8; 32] = random()?;
    write(&mut channel, CHALLENGE, &challenge).await?;
    let open: Open = tokio::time::timeout_at(open_by, receive(&mut channel, OPEN))
        .await
        .map_err(|_| ExchangeError::Timeout)??;
    if open.version != 2
        || open.scope != 2
        || open.binding
            != binding(
                &open.mode,
                &open.nonce,
                &challenge,
                host.public_key(),
                &channel.peer_key,
                &channel.exporter,
            )?
    {
        return Err(ExchangeError::Authentication);
    }
    match &open.mode {
        Mode::Enroll => enroll_host(host, &mut channel, &open, claim, until).await,
        Mode::Recover(tuple) | Mode::Activate(Receipt { tuple, .. }) => {
            tuple.validate().map_err(|_| ExchangeError::Protocol)?;
            // Only a key the store holds may resume a pairing: one it certainly does not
            // hold gets the store's answer without the store.
            if host.budget.certainly_unpaired(&channel.peer_key) {
                return Err(StoreError::Rejected.into());
            }
            let _slot = claim.take()?;
            let activate = matches!(open.mode, Mode::Activate(_));
            let receipt = match &open.mode {
                Mode::Activate(r) => Some(r.clone()),
                _ => None,
            };
            let result = host
                .budget
                .request(
                    InboundCommand::Resume {
                        tuple: tuple.clone(),
                        receipt,
                        actual_key: Key::new(&channel.peer_key),
                        activate,
                    },
                    until,
                )
                .await?;
            let InboundReply::Resumed { receipt, expires } = result else {
                return Err(ExchangeError::Protocol);
            };
            if activate {
                boundary("host_approved");
                fault("activation_ack")?;
            }
            let response = Response {
                binding: response_binding(&receipt, &open.binding)?,
                receipt,
            };
            let response_until = expires.map_or(until, |expires| std::cmp::min(until, expires));
            tokio::time::timeout_at(response_until, send(&mut channel, RESPONSE, &response))
                .await
                .map_err(|_| ExchangeError::Timeout)??;
            Ok(if activate {
                HostHandled::Approved
            } else {
                HostHandled::Recovered
            })
        }
    }
}
#[cfg(feature = "host")]
async fn enroll_host(
    host: &ExperimentalLanHost,
    channel: &mut Channel,
    open: &Open,
    claim: &crate::lan::SlotClaim<'_>,
    until: Instant,
) -> Result<HostHandled, ExchangeError> {
    // With no invitation open the store would decline: so does this, without asking it.
    if host.budget.certainly_without_invitation() {
        return Err(StoreError::Rejected.into());
    }
    let InboundReply::Enrollment { window, generation } = host
        .budget
        .request(
            InboundCommand::Enrollment(Key::new(&channel.peer_key)),
            until,
        )
        .await?
    else {
        return Err(ExchangeError::Protocol);
    };
    let until = std::cmp::min(until, window.0.expires);
    tokio::time::timeout_at(until, async {
        let hello = Hello {
            instance: window.0.instance,
            pairing: window.0.pairing,
            remaining_ms: window.remaining_ms()?,
            generation,
        };
        send(channel, HELLO, &hello).await?;
        let client: ClientHello = receive(channel, CLIENT).await?;
        let tuple = tuple(&hello, &client, host.public_key(), &channel.peer_key, open)?;
        let request = CredentialRequest::<Suite>::deserialize(&read(channel, 3).await?)
            .map_err(|_| ExchangeError::Protocol)?;
        let attempt = window.accepted_start().await?;
        // The store's slot is taken at the message that spends a start. A pairing that finds
        // every slot taken waits for one rather than end here, where its viewer could only
        // read that the code was wrong.
        let _slot = claim.take_by(until).await?;
        let context = tuple.context;
        let parameters = ServerLoginParameters {
            context: Some(&context),
            identifiers: Default::default(),
        };
        let start = ServerLogin::start(
            &mut OsRng,
            &window.0.registration.setup,
            Some(window.0.registration.record.clone()),
            request,
            &hello.pairing,
            parameters.clone(),
        )
        .map_err(|_| ExchangeError::Authentication)?;
        write(channel, 4, &start.message.serialize()).await?;
        let finalization = CredentialFinalization::<Suite>::deserialize(&read(channel, 5).await?)
            .map_err(|_| ExchangeError::Protocol)?;
        let _finish = start
            .state
            .finish(finalization, parameters)
            .map_err(|_| ExchangeError::Authentication)?;
        boundary("ke3_verified");
        let InboundReply::Receipt(receipt) = host
            .budget
            .request(
                InboundCommand::Prepare(VerifiedKe3 { tuple, attempt }),
                until,
            )
            .await?
        else {
            return Err(ExchangeError::Protocol);
        };
        boundary("prepared_saved");
        fault("receipt_ack")?;
        send(channel, RECEIPT, &receipt).await?;
        Ok(HostHandled::Prepared)
    })
    .await
    .map_err(|_| ExchangeError::Timeout)?
}
/// How long the pairing of a scanned invitation waits for its TCP connection to the LAN
/// address (the QR Tailscale design, §2).
const INVITED_CONNECT_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);
const LAN_CONNECT_WITHIN: std::time::Duration = std::time::Duration::from_secs(4);

fn classify_connect_error(error: &std::io::Error) -> ExchangeError {
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => ExchangeError::ConnectRefused,
        std::io::ErrorKind::TimedOut => ExchangeError::ConnectTimeout,
        _ => ExchangeError::Transport,
    }
}

fn connect_timeout_error(
    remaining: std::time::Duration,
    limit: std::time::Duration,
) -> ExchangeError {
    if remaining < limit {
        ExchangeError::Timeout
    } else {
        ExchangeError::ConnectTimeout
    }
}

async fn connect_tcp(
    target: SocketAddr,
    limit: std::time::Duration,
    until: Instant,
) -> Result<TcpStream, ExchangeError> {
    let remaining = until.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ExchangeError::Timeout);
    }
    let wait = std::cmp::min(limit, remaining);
    match tokio::time::timeout(wait, TcpStream::connect(target)).await {
        Ok(Ok(socket)) => Ok(socket),
        Ok(Err(error)) => Err(classify_connect_error(&error)),
        Err(_) => Err(connect_timeout_error(remaining, limit)),
    }
}

/// The host a scanned invitation names: its key and the pairing window its code belongs to.
#[derive(Clone, Copy)]
pub(super) struct Expected {
    pub(super) host_key: [u8; 44],
    pub(super) pairing_instance: [u8; 16],
}
pub(super) async fn enroll(
    helper: &ExperimentalLanHelper,
    target: SocketAddr,
    code: PairingCode,
    expected: Option<Expected>,
    until: Instant,
) -> Result<OutboundRecord, ExchangeError> {
    let connect_within = match expected {
        Some(_) => INVITED_CONNECT_WITHIN,
        None => LAN_CONNECT_WITHIN,
    };
    let socket = connect_tcp(target, connect_within, until).await?;
    let pin = expected.map(|expected| expected.host_key);
    let mut channel = Channel::durable_client(socket, &helper.identity, pin).await?;
    let open = open_client(&mut channel, Mode::Enroll, &helper.identity).await?;
    let hello: Hello = receive(&mut channel, HELLO).await.map_err(declined)?;
    // Before anything of the code is sent: the host counts a start only once it has the
    // first login message.
    if expected.is_some_and(|expected| expected.pairing_instance != hello.instance) {
        return Err(ExchangeError::PeerMismatch);
    }
    if hello.remaining_ms == 0 || hello.remaining_ms > 120_000 {
        return Err(ExchangeError::Protocol);
    }
    let until = std::cmp::min(
        until,
        Instant::now() + std::time::Duration::from_millis(u64::from(hello.remaining_ms)),
    );
    tokio::time::timeout_at(until, async {
        let OutboundReply::Generation(generation) = helper
            .owner
            .request(
                OutboundCommand::Generation(Key::new(&channel.peer_key)),
                until,
            )
            .await?
        else {
            return Err(ExchangeError::Protocol);
        };
        let client = ClientHello {
            transaction: random()?,
            generation,
        };
        send(&mut channel, CLIENT, &client).await?;
        let tuple = tuple(
            &hello,
            &client,
            &channel.peer_key,
            helper.public_key(),
            &open,
        )?;
        let start = ClientLogin::<Suite>::start(&mut OsRng, code.0.as_ref())
            .map_err(|_| ExchangeError::Crypto)?;
        write(&mut channel, 3, &start.message.serialize()).await?;
        let answer = read(&mut channel, 4).await.map_err(declined)?;
        let response = CredentialResponse::<Suite>::deserialize(&answer)
            .map_err(|_| ExchangeError::Protocol)?;
        let context = tuple.context;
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
                        Some(&ksf()),
                    ),
                )
                .map_err(|_| ExchangeError::Authentication)
        })
        .await?;
        let OutboundReply::Record(record) = helper
            .owner
            .request(
                OutboundCommand::Intent(VerifiedServerFinish(tuple.clone()), target),
                until,
            )
            .await?
        else {
            return Err(ExchangeError::Protocol);
        };
        boundary("intent_saved");
        write(&mut channel, 5, &finish.message.serialize()).await?;
        let receipt: Receipt = receive(&mut channel, RECEIPT).await?;
        if receipt.tuple != tuple {
            return Err(ExchangeError::Authentication);
        }
        let OutboundReply::Record(record) = helper
            .owner
            .request(
                OutboundCommand::Receipt {
                    handle: record.handle,
                    verified: VerifiedReceipt(receipt),
                },
                until,
            )
            .await?
        else {
            return Err(ExchangeError::Protocol);
        };
        boundary("receipt_saved");
        Ok(record)
    })
    .await
    .map_err(|_| ExchangeError::Timeout)?
}
/// A host closes the channel without a word at two points: instead of its hello when it has no
/// code open, and instead of its answer to the first login message when the code's starts are
/// used up. A channel that closes there is the host's answer. One that closes anywhere else is
/// a lost connection: the code may have been right, and the host may already have taken it.
fn declined(error: ExchangeError) -> ExchangeError {
    match error {
        ExchangeError::Transport => ExchangeError::Declined,
        other => other,
    }
}
pub(super) async fn resume(
    helper: &ExperimentalLanHelper,
    record: &OutboundRecord,
    target: SocketAddr,
    until: Instant,
) -> Result<Option<Receipt>, ExchangeError> {
    let tuple = record.state.tuple();
    let mode = match record.state.receipt() {
        Some(r) => Mode::Activate(r.clone()),
        None => Mode::Recover(tuple.clone()),
    };
    let activate = matches!(mode, Mode::Activate(_));
    if activate {
        boundary("activation_dial");
    }
    let socket = connect_tcp(target, LAN_CONNECT_WITHIN, until).await?;
    let mut channel =
        Channel::durable_client(socket, &helper.identity, Some(tuple.host_key.array()?)).await?;
    let open = open_client(&mut channel, mode, &helper.identity).await?;
    let response: Response = receive(&mut channel, RESPONSE).await?;
    if response.receipt.tuple != *tuple
        || record
            .state
            .receipt()
            .is_some_and(|r| *r != response.receipt)
        || response.binding != response_binding(&response.receipt, &open.binding)?
    {
        return Err(ExchangeError::Authentication);
    }
    if activate {
        helper
            .owner
            .request(
                OutboundCommand::Approve {
                    handle: record.handle,
                    verified: VerifiedActivationAck(response.receipt.clone()),
                },
                until,
            )
            .await?;
        boundary("helper_approved");
        Ok(Some(response.receipt))
    } else {
        helper
            .owner
            .request(
                OutboundCommand::Receipt {
                    handle: record.handle,
                    verified: VerifiedReceipt(response.receipt),
                },
                until,
            )
            .await?;
        boundary("receipt_saved");
        Ok(None)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "wire_tests.rs"]
mod tests;

#[cfg(test)]
mod connect_tests {
    use super::*;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn connect_tcp_distinguishes_refused_and_timeout() {
        let unused = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let closed = unused.local_addr().unwrap();
        drop(unused);

        let refused = connect_tcp(
            closed,
            LAN_CONNECT_WITHIN,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .await;
        assert_eq!(refused.err(), Some(ExchangeError::ConnectRefused));

        let expired = connect_tcp(closed, LAN_CONNECT_WITHIN, Instant::now()).await;
        assert_eq!(expired.err(), Some(ExchangeError::Timeout));
        assert_eq!(
            connect_timeout_error(std::time::Duration::from_secs(1), LAN_CONNECT_WITHIN),
            ExchangeError::Timeout
        );
        assert_eq!(
            connect_timeout_error(std::time::Duration::from_secs(5), LAN_CONNECT_WITHIN),
            ExchangeError::ConnectTimeout
        );

        assert_eq!(
            classify_connect_error(&io::Error::from(io::ErrorKind::ConnectionRefused)),
            ExchangeError::ConnectRefused
        );
        assert_eq!(
            classify_connect_error(&io::Error::from(io::ErrorKind::TimedOut)),
            ExchangeError::ConnectTimeout
        );
        assert_eq!(
            classify_connect_error(&io::Error::from(io::ErrorKind::ConnectionReset)),
            ExchangeError::Transport
        );
    }
}
