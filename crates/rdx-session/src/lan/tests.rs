use std::{
    io::{BufRead, Read, Write},
    net::SocketAddr,
};

use opaque_ke::{ClientLogin, ClientLoginFinishParameters, CredentialResponse};
use rand08::rngs::OsRng;
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::TcpListener, task::JoinHandle};

use super::{
    protocol::{self, ClientHello, HostHello},
    tls::Channel,
    *,
};

type HostTask = JoinHandle<Result<EnrollmentEvidence, ExchangeError>>;

pub(super) static PASSWORD_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Retries an opening while the process-wide 4-store cap returns `StoreError::Busy`, so
/// parallel in-process tests do not flake on transient permit contention.
#[allow(dead_code)]
pub(super) async fn retry_busy<T, F, Fut>(mut op: F) -> Result<T, StoreError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, StoreError>>,
{
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match op().await {
            Err(StoreError::Busy) if tokio::time::Instant::now() < give_up => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            other => return other,
        }
    }
}

fn copy_code(code: &PairingCode) -> PairingCode {
    code.expose(|bytes| PairingCode::parse(bytes).unwrap())
}

async fn invitation() -> (PairingCode, PairingWindow) {
    let code = PairingCode::generate().unwrap();
    let window = PairingWindow::open_ephemeral(copy_code(&code))
        .await
        .unwrap();
    (code, window)
}

async fn host(window: &PairingWindow, identity: &DeviceIdentity) -> (SocketAddr, HostTask) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let window = window.clone();
    let identity = identity.clone();
    let task = tokio::spawn(async move {
        let (socket, _) = listener
            .accept()
            .await
            .map_err(|_| ExchangeError::Transport)?;
        enroll_host(socket, &identity, &window).await
    });
    (address, task)
}

async fn connect(address: SocketAddr) -> TcpStream {
    TcpStream::connect(address).await.unwrap()
}

struct PendingClient {
    channel: Channel,
    context: Vec<u8>,
    start: opaque_ke::ClientLogin<Suite>,
    response: CredentialResponse<Suite>,
}
async fn pending(
    address: SocketAddr,
    identity: &DeviceIdentity,
    code: &PairingCode,
) -> PendingClient {
    let mut channel = Channel::client(connect(address).await, identity)
        .await
        .unwrap();
    let hello = HostHello::read(&mut channel.stream).await.unwrap();
    let client = ClientHello::fresh().unwrap();
    client.write(&mut channel.stream).await.unwrap();
    let start = ClientLogin::<Suite>::start(&mut OsRng, code.0.as_ref()).unwrap();
    protocol::write_frame(
        &mut channel.stream,
        protocol::KE1,
        &start.message.serialize(),
    )
    .await
    .unwrap();
    let response = CredentialResponse::<Suite>::deserialize(
        &protocol::read_frame(&mut channel.stream, protocol::KE2)
            .await
            .unwrap(),
    )
    .unwrap();
    let context = protocol::context(
        &hello,
        &client,
        &channel.peer_key,
        identity.public_key(),
        &channel.exporter,
    );
    PendingClient {
        channel,
        context,
        start: start.state,
        response,
    }
}
async fn finish(
    pending: PendingClient,
    code: PairingCode,
) -> Result<(Channel, Vec<u8>), ExchangeError> {
    let PendingClient {
        channel,
        context,
        start,
        response,
    } = pending;
    let message = password_work(move || {
        start
            .finish(
                &mut OsRng,
                code.0.as_ref(),
                response,
                ClientLoginFinishParameters::new(Some(&context), Default::default(), Some(&ksf())),
            )
            .map(|finish| finish.message.serialize().to_vec())
            .map_err(|_| ExchangeError::Authentication)
    })
    .await?;
    Ok((channel, message))
}

#[tokio::test]
async fn first_contact_confirms_both_keys_and_identical_context() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
    let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
    let (address, task) = host(&window, &host_identity).await;
    let client = enroll_client(connect(address).await, &client_identity, code)
        .await
        .unwrap();
    let host = task.await.unwrap().unwrap();
    assert_eq!(client.peer_key(), host_identity.public_key());
    assert_eq!(host.peer_key(), client_identity.public_key());
    assert_eq!(client.local_key(), host.peer_key());
    assert_eq!(client.context_digest(), host.context_digest());
    assert_eq!(client.pairing_id(), host.pairing_id());
    assert_eq!(client.transaction_id(), host.transaction_id());
    assert_eq!(client.host_instance(), host.host_instance());
    assert!(matches!(
        *window.0.state.lock().unwrap(),
        WindowState::Consumed
    ));
}

#[tokio::test]
async fn wrong_code_never_confirms_either_role() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let mut wrong = copy_code(&code);
    wrong.0[0] = if wrong.0[0] == ALPHABET[0] {
        ALPHABET[1]
    } else {
        ALPHABET[0]
    };
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    let (address, task) = host(&window, &identity).await;
    let result = enroll_client(
        connect(address).await,
        &DeviceIdentity::generate_ephemeral().unwrap(),
        wrong,
    )
    .await;
    assert_eq!(result, Err(ExchangeError::Authentication));
    assert!(task.await.unwrap().is_err());
    assert!(matches!(
        *window.0.state.lock().unwrap(),
        WindowState::Open { starts: 1 }
    ));
}

#[tokio::test]
async fn changed_exporter_key_role_instance_and_scope_reject_confirmation() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    for field in ["exporter", "key", "role", "instance", "scope"] {
        let (address, task) = host(&window, &identity).await;
        let mut pending = pending(
            address,
            &DeviceIdentity::generate_ephemeral().unwrap(),
            &code,
        )
        .await;
        let magic = b"RDX-LAN-OPAQUE-CONTEXT\0".len();
        let offset = match field {
            "exporter" => pending.context.len() - 32,
            "key" => magic + 4 + b"host\0client\0".len(),
            "role" => magic + 4,
            "instance" => magic + 4 + b"host\0client\0".len() + 88,
            "scope" => pending.context.len() - 34,
            _ => unreachable!(),
        };
        pending.context[offset] ^= 1;
        assert!(
            matches!(
                finish(pending, copy_code(&code)).await,
                Err(ExchangeError::Authentication)
            ),
            "{field}"
        );
        assert!(task.await.unwrap().is_err(), "{field}");
    }
    assert!(matches!(
        *window.0.state.lock().unwrap(),
        WindowState::Open { starts: 5 }
    ));
}

#[tokio::test]
async fn corrupted_ke3_is_rejected_and_disconnects_keep_all_five_debits() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    for attempt in 0..5 {
        let (address, task) = host(&window, &identity).await;
        let client = pending(
            address,
            &DeviceIdentity::generate_ephemeral().unwrap(),
            &code,
        )
        .await;
        if attempt == 0 {
            let (mut channel, mut message) = finish(client, copy_code(&code)).await.unwrap();
            message[0] ^= 1;
            protocol::write_frame(&mut channel.stream, protocol::KE3, &message)
                .await
                .unwrap();
            assert!(protocol::read_frame(&mut channel.stream, 6).await.is_err());
        } else {
            drop(client);
        }
        assert!(task.await.unwrap().is_err());
        assert!(
            matches!(*window.0.state.lock().unwrap(), WindowState::Open { starts } if starts == attempt + 1)
        );
    }
    let (address, task) = host(&window, &identity).await;
    assert!(enroll_client(
        connect(address).await,
        &DeviceIdentity::generate_ephemeral().unwrap(),
        code
    )
    .await
    .is_err());
    assert_eq!(task.await.unwrap(), Err(ExchangeError::Exhausted));
}

#[tokio::test]
async fn valid_ke3_from_abandoned_exchange_cannot_be_replayed_on_a_fresh_channel() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
    let client_identity = DeviceIdentity::generate_ephemeral().unwrap();

    let (address, first_host) = host(&window, &host_identity).await;
    let first = pending(address, &client_identity, &code).await;
    let first_context = first.context.clone();
    let (first_channel, valid_ke3) = finish(first, copy_code(&code)).await.unwrap();
    let first_exporter = first_channel.exporter;
    drop(first_channel);
    assert_eq!(first_host.await.unwrap(), Err(ExchangeError::Transport));
    assert!(matches!(
        *window.0.state.lock().unwrap(),
        WindowState::Open { starts: 1 }
    ));

    let (address, second_host) = host(&window, &host_identity).await;
    let mut second = pending(address, &client_identity, &code).await;
    assert_ne!(second.channel.exporter, first_exporter);
    assert_ne!(second.context, first_context);
    protocol::write_frame(&mut second.channel.stream, protocol::KE3, &valid_ke3)
        .await
        .unwrap();
    assert!(protocol::read_frame(&mut second.channel.stream, 6)
        .await
        .is_err());
    assert_eq!(
        second_host.await.unwrap(),
        Err(ExchangeError::Authentication)
    );
    assert!(matches!(
        *window.0.state.lock().unwrap(),
        WindowState::Open { starts: 2 }
    ));
}

#[tokio::test]
async fn successful_window_cannot_enroll_a_second_peer() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    let (address, task) = host(&window, &identity).await;
    enroll_client(
        connect(address).await,
        &DeviceIdentity::generate_ephemeral().unwrap(),
        copy_code(&code),
    )
    .await
    .unwrap();
    task.await.unwrap().unwrap();
    let (address, task) = host(&window, &identity).await;
    assert!(enroll_client(
        connect(address).await,
        &DeviceIdentity::generate_ephemeral().unwrap(),
        code
    )
    .await
    .is_err());
    assert_eq!(task.await.unwrap(), Err(ExchangeError::Consumed));
}

#[tokio::test]
async fn bounded_frames_reject_wrong_tags_oversize_truncation_and_invalid_ke1() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (_, window) = invitation().await;
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    for attack in 0..4 {
        let (address, task) = host(&window, &identity).await;
        let mut channel = Channel::client(
            connect(address).await,
            &DeviceIdentity::generate_ephemeral().unwrap(),
        )
        .await
        .unwrap();
        HostHello::read(&mut channel.stream).await.unwrap();
        match attack {
            0 => {
                protocol::write_frame(&mut channel.stream, protocol::KE3, &[0; 32])
                    .await
                    .unwrap();
            }
            1 => {
                channel.stream.write_all(&[2, 0xff, 0xff]).await.unwrap();
                channel.stream.flush().await.unwrap();
            }
            2 => {
                channel.stream.write_all(&[2, 0, 49, 0]).await.unwrap();
                channel.stream.shutdown().await.unwrap();
            }
            3 => {
                ClientHello::fresh()
                    .unwrap()
                    .write(&mut channel.stream)
                    .await
                    .unwrap();
                protocol::write_frame(&mut channel.stream, protocol::KE1, &[0; 7])
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        drop(channel);
        assert!(task.await.unwrap().is_err());
        assert!(matches!(
            *window.0.state.lock().unwrap(),
            WindowState::Open { starts: 0 }
        ));
    }
}

#[tokio::test]
async fn expiration_and_stalled_handshake_are_bounded() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    let (address, task) = host(&window, &identity).await;
    let socket = connect(address).await;
    tokio::time::pause();
    tokio::time::advance(DEADLINE + Duration::from_secs(1)).await;
    assert_eq!(task.await.unwrap(), Err(ExchangeError::Timeout));
    drop(socket);
    tokio::time::advance(LIFETIME).await;
    let (address, task) = host(&window, &identity).await;
    let socket = connect(address).await;
    assert_eq!(task.await.unwrap(), Err(ExchangeError::Expired));
    drop(socket);
    drop(code);
}

#[tokio::test]
async fn expiry_after_ke2_rejects_valid_finalization() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let identity = DeviceIdentity::generate_ephemeral().unwrap();
    let (address, task) = host(&window, &identity).await;
    let client = pending(
        address,
        &DeviceIdentity::generate_ephemeral().unwrap(),
        &code,
    )
    .await;
    let (mut channel, message) = finish(client, code).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(LIFETIME + Duration::from_secs(1)).await;
    let _ = protocol::write_frame(&mut channel.stream, protocol::KE3, &message).await;
    assert!(protocol::read_frame(&mut channel.stream, 6).await.is_err());
    assert_eq!(task.await.unwrap(), Err(ExchangeError::Timeout));
    assert!(matches!(
        *window.0.state.lock().unwrap(),
        WindowState::Open { starts: 1 }
    ));
}

#[tokio::test]
async fn finalization_is_single_use_and_rechecks_monotonic_expiry() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (_, window) = invitation().await;
    let first = window.debit().unwrap();
    let second = window.debit().unwrap();
    first.finalize().unwrap();
    assert_eq!(second.finalize(), Err(ExchangeError::Consumed));
    let (_, window) = invitation().await;
    let attempt = window.debit().unwrap();
    tokio::time::pause();
    tokio::time::advance(LIFETIME + Duration::from_secs(1)).await;
    assert_eq!(attempt.finalize(), Err(ExchangeError::Expired));
}

#[tokio::test]
async fn tls_terminating_relay_cannot_copy_opaque_between_channels() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (code, window) = invitation().await;
    let host_identity = DeviceIdentity::generate_ephemeral().unwrap();
    let (host_address, host_task) = host(&window, &host_identity).await;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let relay_address = listener.local_addr().unwrap();
    let client_identity = DeviceIdentity::generate_ephemeral().unwrap();
    let relay_client_identity = client_identity.clone();
    // Reuse throwaway endpoint keys to isolate the exporter as the only changed context field.
    let relay_host_identity = host_identity.clone();
    let relay = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut incoming = Channel::host(socket, &relay_host_identity).await.unwrap();
        let mut outgoing = Channel::client(connect(host_address).await, &relay_client_identity)
            .await
            .unwrap();
        assert_ne!(incoming.exporter, outgoing.exporter);
        for (from_host, tag) in [(true, 1), (false, 2), (false, 3), (true, 4)] {
            let (source, destination) = if from_host {
                (&mut outgoing.stream, &mut incoming.stream)
            } else {
                (&mut incoming.stream, &mut outgoing.stream)
            };
            let frame = protocol::read_frame(source, tag).await.unwrap();
            protocol::write_frame(destination, tag, &frame)
                .await
                .unwrap();
        }
        assert!(protocol::read_frame(&mut incoming.stream, 5).await.is_err());
    });
    let result = enroll_client(connect(relay_address).await, &client_identity, code).await;
    assert_eq!(result, Err(ExchangeError::Authentication));
    relay.await.unwrap();
    assert!(host_task.await.unwrap().is_err());
}

#[tokio::test]
async fn cancellation_retains_password_work_permit_until_computation_exits() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let baseline = work_slots().available_permits();
    let task = tokio::spawn(password_work(move || {
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        Ok(())
    }));
    entered_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    assert_eq!(work_slots().available_permits(), baseline - 1);
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while work_slots().available_permits() != baseline {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connection_slots_are_bounded_per_window_and_source_and_released_on_drop() {
    let _serial = PASSWORD_TESTS.lock().await;
    let (_, window) = invitation().await;
    let addresses = [1, 2, 3, 4].map(|last| IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, last)));
    let mut slots = Vec::new();
    for address in addresses {
        slots.push(window.connection(address).unwrap());
    }
    assert!(matches!(
        window.connection(addresses[0]),
        Err(ExchangeError::Busy)
    ));
    assert!(matches!(
        window.connection(IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 5))),
        Err(ExchangeError::Busy)
    ));
    drop(slots.pop());
    window.connection(addresses[3]).unwrap();
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn event(value: serde_json::Value) {
    println!("RDX_LAN_EVENT {value}");
    std::io::stdout().flush().unwrap();
}
fn process_input() -> (PairingCode, Option<u16>) {
    let mut line = Zeroizing::new(String::new());
    std::io::stdin()
        .lock()
        .take(1025)
        .read_line(&mut line)
        .unwrap();
    assert!(line.len() <= 1024);
    let mut value: serde_json::Value = serde_json::from_str(&line).unwrap();
    let mut code = value["code"].take();
    let parsed = PairingCode::parse(code.as_str().unwrap().as_bytes()).unwrap();
    if let serde_json::Value::String(ref mut secret) = code {
        use zeroize::Zeroize;
        secret.zeroize();
    }
    let port = value
        .get("port")
        .and_then(|port| port.as_u64())
        .map(|port| u16::try_from(port).unwrap());
    (parsed, port)
}
fn process_result(result: Result<EnrollmentEvidence, ExchangeError>) {
    match result {
        Ok(evidence) => event(
            json!({"event":"result", "outcome":"confirmed", "local_key":hex(evidence.local_key()), "peer_key":hex(evidence.peer_key()), "pairing_id":hex(evidence.pairing_id()), "transaction_id":hex(evidence.transaction_id()), "host_instance":hex(evidence.host_instance()), "context_digest":hex(evidence.context_digest())}),
        ),
        Err(error) => {
            let classification = match error {
                ExchangeError::Authentication => "authentication",
                ExchangeError::PeerMismatch => "peer_mismatch",
                ExchangeError::Transport
                | ExchangeError::Declined
                | ExchangeError::ConnectTimeout
                | ExchangeError::ConnectRefused
                | ExchangeError::Tls => "transport",
                ExchangeError::Protocol => "protocol",
                ExchangeError::Timeout => "timeout",
                ExchangeError::Expired => "expired",
                ExchangeError::Exhausted => "exhausted",
                ExchangeError::Consumed => "consumed",
                ExchangeError::Busy => "busy",
                ExchangeError::Crypto => "crypto",
                ExchangeError::InvalidCode => "invalid_code",
                ExchangeError::Storage(_) => "storage",
            };
            let outcome = if matches!(
                error,
                ExchangeError::Authentication | ExchangeError::Transport
            ) {
                "authentication_failed"
            } else {
                "error"
            };
            event(json!({"event":"result", "outcome":outcome, "error":classification}));
        }
    }
}

#[test]
#[ignore = "isolated synthetic stdin role for scripts/verify_lan_pairing.py"]
fn process_host() {
    let (code, _) = process_input();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let identity = DeviceIdentity::generate_ephemeral().unwrap();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let window = PairingWindow::open_ephemeral(code).await.unwrap();
        event(json!({"event":"listening", "port":listener.local_addr().unwrap().port(), "local_key":hex(identity.public_key())}));
        let (socket, _) = tokio::time::timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
        process_result(enroll_host(socket, &identity, &window).await);
    });
}

#[test]
#[ignore = "isolated synthetic stdin role for scripts/verify_lan_pairing.py"]
fn process_client() {
    let (code, port) = process_input();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let identity = DeviceIdentity::generate_ephemeral().unwrap();
        let socket = tokio::time::timeout(
            DEADLINE,
            TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port.unwrap())),
        )
        .await
        .unwrap()
        .unwrap();
        process_result(enroll_client(socket, &identity, code).await);
    });
}

#[test]
fn code_parser_normalizes_only_ascii_case_outer_whitespace_and_grouping() {
    let expected = PairingCode::parse(b"abcdefgh").unwrap();
    let grouped = PairingCode::parse(b" \tabcd-EFGH\r\n").unwrap();
    expected.expose(|a| grouped.expose(|b| assert_eq!(a, b)));
    for invalid in [
        b"abc-defgh".as_slice(),
        b"abcd efgh",
        b"0BCDEFGH",
        b"1BCDEFGH",
        b"IBCDEFGH",
        b"OBCDEFGH",
        b"ABCDEFG",
        b"ABCDEFGHI",
        b"abcd--efgh",
        b"\xffBCDEFGH",
    ] {
        assert!(matches!(
            PairingCode::parse(invalid),
            Err(ExchangeError::InvalidCode)
        ));
    }
    for _ in 0..32 {
        PairingCode::generate().unwrap().expose(|bytes| {
            assert_eq!(bytes.len(), 8);
            assert!(bytes.iter().all(|byte| ALPHABET.contains(byte)));
        });
    }
}
