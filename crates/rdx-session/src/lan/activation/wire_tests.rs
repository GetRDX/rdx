use super::*;
use crate::{lan::LanIngress, HostInstance};
use std::{os::unix::fs::DirBuilderExt, sync::Arc, time::Duration};
struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let name: String = crate::lan::random::<16>()
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let path = super::super::store::test_root().join(format!("rdx-lan-activation-test-{name}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
    fn read(&self, role: &str) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(self.0.join(role)).unwrap()).unwrap()
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(15)
}
fn code() -> PairingCode {
    PairingCode::parse(b"ABCD2345").unwrap()
}
struct Fixture {
    host: Arc<ExperimentalLanHost>,
    helper: ExperimentalLanHelper,
    target: SocketAddr,
    server: tokio::task::JoinHandle<()>,
    host_root: Root,
    _helper_root: Root,
}
impl Fixture {
    async fn new() -> Self {
        let host_root = Root::new();
        let helper_root = Root::new();
        let host = Arc::new(
            crate::lan::tests::retry_busy(|| {
                ExperimentalLanHost::open(
                    host_root.0.clone(),
                    ExperimentalStoreChannel::Development,
                    deadline(),
                )
            })
            .await
            .unwrap(),
        );
        let helper = crate::lan::tests::retry_busy(|| {
            ExperimentalLanHelper::open(
                helper_root.0.clone(),
                ExperimentalStoreChannel::Development,
                deadline(),
            )
        })
        .await
        .unwrap();
        host.open_invitation(code()).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        let serving = host.clone();
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                if let Ok(outcome) = serving.ingress(socket, &instance, deadline()).await {
                    assert!(matches!(outcome, LanIngress::PairingHandled(_)));
                }
            }
        });
        Self {
            host,
            helper,
            target,
            server,
            host_root,
            _helper_root: helper_root,
        }
    }
    async fn prepared(&self) -> OutboundRecord {
        enroll(&self.helper, self.target, code(), None, deadline())
            .await
            .unwrap()
    }
    async fn attack(&self, mode: Mode, identity: &DeviceIdentity) -> bool {
        let mut channel = Channel::durable_client(
            TcpStream::connect(self.target).await.unwrap(),
            identity,
            Some(*self.host.public_key()),
        )
        .await
        .unwrap();
        open_client(&mut channel, mode, identity).await.unwrap();
        receive::<Response>(&mut channel, RESPONSE).await.is_err()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
#[tokio::test]
async fn both_local_approvals_require_real_fresh_activation_and_live_owner() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    assert!(matches!(record.state, OutboundState::Receipt(_)));
    assert_eq!(f.helper.pending(deadline()).await.unwrap().len(), 1);
    assert_eq!(
        f.host
            .check_current(f.helper.public_key(), 0, deadline())
            .await,
        Err(StoreError::Rejected)
    );
    let approval = f
        .helper
        .resume(record.handle, f.target, deadline())
        .await
        .unwrap();
    approval.check_current(deadline()).await.unwrap();
    f.host
        .check_current(f.helper.public_key(), 0, deadline())
        .await
        .unwrap();
    assert!(f.helper.pending(deadline()).await.unwrap().is_empty());
    let revision = f.host_root.read("inbound.json")["revision"].clone();
    let discovered = f.helper.saved_pairings(deadline()).await.unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].state(), SavedPairingState::Approved);
    let again = f
        .helper
        .resume(discovered[0].handle(), f.target, deadline())
        .await
        .unwrap();
    assert_eq!(again.receipt_digest(), approval.receipt_digest());
    assert_eq!(f.host_root.read("inbound.json")["revision"], revision);
    f.helper
        .revoke(f.host.public_key(), 0, deadline())
        .await
        .unwrap();
    assert_eq!(
        approval.check_current(deadline()).await,
        Err(StoreError::Rejected)
    );
    assert!(f
        .helper
        .resume(approval.handle(), f.target, deadline())
        .await
        .is_err());
}
#[tokio::test]
async fn every_receipt_field_and_actual_client_key_fail_closed_without_mutation() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    let receipt = record.state.receipt().unwrap().clone();
    let before = f.host_root.read("inbound.json");
    for field in 0..14 {
        let mut wrong = receipt.clone();
        match field {
            0 => wrong.id[0] ^= 1,
            1 => wrong.tuple.version = 1,
            2 => wrong.tuple.suite = 2,
            3 => wrong.tuple.scope = 1,
            4 => wrong.tuple.context[0] ^= 1,
            5 => wrong.tuple.instance[0] ^= 1,
            6 => wrong.tuple.pairing[0] ^= 1,
            7 => wrong.tuple.transaction[0] ^= 1,
            8 => wrong.tuple.host_generation += 1,
            9 => wrong.tuple.helper_generation += 1,
            10 => wrong.tuple.remaining_ms -= 1,
            11 => wrong.tuple.host_key.0[20] ^= 1,
            12 => wrong.tuple.helper_key.0[20] ^= 1,
            13 => wrong.tuple.remaining_ms = 0,
            _ => unreachable!(),
        }
        assert!(
            f.attack(Mode::Activate(wrong), &f.helper.identity).await,
            "field {field}"
        );
    }
    let stranger = DeviceIdentity::generate_ephemeral().unwrap();
    assert!(
        f.attack(Mode::Recover(receipt.tuple.clone()), &stranger)
            .await
    );
    assert!(f.attack(Mode::Activate(receipt), &stranger).await);
    assert_eq!(f.host_root.read("inbound.json"), before);
}
#[tokio::test]
async fn explicit_repair_grant_still_repairs_each_revoked_role() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let approved = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    assert_eq!(
        f.host.revoke(f.helper.public_key(), 1, deadline()).await,
        Err(StoreError::Rejected)
    );
    assert_eq!(
        f.host
            .revoke(f.helper.public_key(), 0, deadline())
            .await
            .unwrap(),
        1
    );
    assert!(f
        .helper
        .resume(approved.handle(), f.target, deadline())
        .await
        .is_err());
    assert_eq!(
        f.helper
            .revoke(f.host.public_key(), 0, deadline())
            .await
            .unwrap(),
        1
    );
    let grant = f
        .host
        .authorize_repair(f.helper.public_key(), 1, deadline())
        .await
        .unwrap();
    f.host.open_repair_invitation(code(), grant).await.unwrap();
    f.helper
        .authorize_repair(f.host.public_key(), 1, deadline())
        .await
        .unwrap();
    let next = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    assert_eq!(next.generation(), 2);
    assert_ne!(next.receipt_digest(), approved.receipt_digest());
    next.check_current(deadline()).await.unwrap();
    assert_eq!(
        approved.check_current(deadline()).await,
        Err(StoreError::Rejected)
    );
    f.host
        .check_current(f.helper.public_key(), 2, deadline())
        .await
        .unwrap();
}
#[tokio::test]
async fn fresh_code_repairs_forgotten_peer_without_reviving_old_credentials() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let approved = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    f.host
        .revoke(f.helper.public_key(), 0, deadline())
        .await
        .unwrap();
    f.helper
        .revoke(f.host.public_key(), 0, deadline())
        .await
        .unwrap();
    // Without a fresh code the forgotten peer stays locked out.
    assert!(f
        .helper
        .resume(approved.handle(), f.target, deadline())
        .await
        .is_err());
    f.host.open_invitation(code()).await.unwrap();
    let next = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    assert_eq!(next.generation(), 2);
    next.check_current(deadline()).await.unwrap();
    assert_eq!(
        approved.check_current(deadline()).await,
        Err(StoreError::Rejected)
    );
    f.host
        .check_current(f.helper.public_key(), 2, deadline())
        .await
        .unwrap();
    for old in [0, 1] {
        assert_eq!(
            f.host
                .check_current(f.helper.public_key(), old, deadline())
                .await,
            Err(StoreError::Rejected)
        );
    }
    let saved = f.helper.saved_pairings(deadline()).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].handle(), next.handle());
}
#[tokio::test]
async fn fresh_code_supersedes_a_pairing_only_one_side_forgot() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let approved = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    // The viewer forgot the host; the host still trusts the viewer at generation 0.
    f.helper
        .revoke(f.host.public_key(), 0, deadline())
        .await
        .unwrap();
    f.host.open_invitation(code()).await.unwrap();
    let viewer_forgot = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    assert_eq!(viewer_forgot.generation(), 2);
    assert_eq!(
        f.host
            .check_current(f.helper.public_key(), 0, deadline())
            .await,
        Err(StoreError::Rejected)
    );
    f.host
        .check_current(f.helper.public_key(), 1, deadline())
        .await
        .unwrap();
    // The host forgot the viewer; the viewer still holds its approval.
    f.host
        .revoke(f.helper.public_key(), 1, deadline())
        .await
        .unwrap();
    f.host.open_invitation(code()).await.unwrap();
    let host_forgot = f.helper.pair(f.target, code(), deadline()).await.unwrap();
    assert_eq!(host_forgot.generation(), 3);
    for stale in [&approved, &viewer_forgot] {
        assert_eq!(
            stale.check_current(deadline()).await,
            Err(StoreError::Rejected)
        );
    }
    host_forgot.check_current(deadline()).await.unwrap();
    f.host
        .check_current(f.helper.public_key(), 3, deadline())
        .await
        .unwrap();
    let saved = f.helper.saved_pairings(deadline()).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].handle(), host_forgot.handle());
}
#[tokio::test]
async fn invitation_replacement_preserves_existing_prepared_deadline() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    f.host.open_invitation(code()).await.unwrap();
    f.helper
        .resume(record.handle, f.target, deadline())
        .await
        .unwrap();
}
#[tokio::test]
async fn host_revocation_rejects_pending_receipt_and_absent_peer_tombstone_is_explicit() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    f.host
        .revoke(f.helper.public_key(), 0, deadline())
        .await
        .unwrap();
    assert!(f
        .helper
        .resume(record.handle, f.target, deadline())
        .await
        .is_err());
    let unknown = DeviceIdentity::generate_ephemeral().unwrap();
    assert_eq!(
        f.host
            .revoke(unknown.public_key(), 0, deadline())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        f.host
            .authorize_repair(unknown.public_key(), 0, deadline())
            .await,
        Err(StoreError::Rejected)
    );
}
#[tokio::test]
async fn helper_saved_receipt_cannot_be_promoted_by_an_old_ack_after_local_revocation() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    let receipt = record.state.receipt().unwrap().clone();
    f.helper
        .revoke(f.host.public_key(), 0, deadline())
        .await
        .unwrap();
    assert!(matches!(
        f.helper
            .owner
            .request(
                OutboundCommand::Approve {
                    handle: record.handle,
                    verified: VerifiedActivationAck(receipt)
                },
                deadline()
            )
            .await,
        Err(StoreError::Rejected)
    ));
}
#[tokio::test]
async fn cancel_pending_tombstones_its_peer_and_keeps_repair_explicit() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    let pending = f.helper.pending(deadline()).await.unwrap();
    assert_eq!(pending[0].handle(), record.handle);
    assert_eq!(pending[0].peer_key(), f.host.public_key());
    f.helper
        .cancel_pending(record.handle, deadline())
        .await
        .unwrap();
    assert!(f.helper.pending(deadline()).await.unwrap().is_empty());
    assert!(f
        .helper
        .resume(record.handle, f.target, deadline())
        .await
        .is_err());
    f.helper
        .authorize_repair(f.host.public_key(), 1, deadline())
        .await
        .unwrap();
}
#[tokio::test]
async fn durable_listener_rejects_v1_and_client_pin_rejects_other_host() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    assert!(Channel::client(
        TcpStream::connect(f.target).await.unwrap(),
        &f.helper.identity
    )
    .await
    .is_err());
    let other = DeviceIdentity::generate_ephemeral().unwrap();
    assert!(Channel::durable_client(
        TcpStream::connect(f.target).await.unwrap(),
        &f.helper.identity,
        Some(*other.public_key())
    )
    .await
    .is_err());
}

/// A pairing by a scanned invitation pins the host key and the host run (its LAN instance) it
/// carries. A host that proves another key, or answers for another run, is never sent anything of
/// the code: however often that happens, none of the window's starts is spent and nothing is
/// saved, and the host that showed the code is paired with by it afterwards.
#[tokio::test]
async fn a_pairing_expecting_another_host_spends_no_try_and_saves_nothing() {
    // Starts one pairing window allows (`PairingWindow::debit`). Each refusal below runs this
    // often, so a check that let a refused pairing spend a start would exhaust the window and
    // the final pairing would fail.
    const STARTS_PER_WINDOW: usize = 5;
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let key = *f.host.public_key();
    let instance = *f.host.host_instance();
    let other_key = *DeviceIdentity::generate_ephemeral().unwrap().public_key();
    let mut other_instance = instance;
    other_instance[0] ^= 1;
    for _ in 0..STARTS_PER_WINDOW {
        for (expected_key, expected_instance, refusal) in [
            (other_key, instance, ExchangeError::Tls),
            (key, other_instance, ExchangeError::PeerMismatch),
        ] {
            let paired = f
                .helper
                .pair_expecting(
                    f.target,
                    code(),
                    expected_key,
                    expected_instance,
                    deadline(),
                )
                .await;
            assert_eq!(paired.err(), Some(refusal));
        }
    }
    assert!(f.helper.pending(deadline()).await.unwrap().is_empty());
    assert!(f
        .helper
        .saved_pairings(deadline())
        .await
        .unwrap()
        .is_empty());

    let approved = f
        .helper
        .pair_expecting(f.target, code(), key, instance, deadline())
        .await
        .unwrap();
    assert_eq!(approved.peer_key(), key.as_slice());
}

#[tokio::test]
async fn explicit_close_preserves_committed_receipt_recovery_and_approved_session_authority() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    f.host.close_invitation().await.unwrap();
    assert!(!f.host.invitation_available().await);
    let approval = f
        .helper
        .resume(record.handle, f.target, deadline())
        .await
        .unwrap();
    approval.check_current(deadline()).await.unwrap();
    f.host.close_invitation().await.unwrap();
    approval.check_current(deadline()).await.unwrap();
    f.host
        .check_current(f.helper.public_key(), 0, deadline())
        .await
        .unwrap();
}

#[tokio::test]
async fn explicit_close_survives_failed_reconciliation_without_reviving_the_window() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let path = f.host_root.0.join("inbound.json");
    let original = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"invalid synthetic store").unwrap();
    assert!(f
        .host
        .check_current(f.helper.public_key(), 0, deadline())
        .await
        .is_err());
    f.host.close_invitation().await.unwrap();
    std::fs::write(&path, original).unwrap();
    assert!(!f.host.invitation_available().await);
    assert!(f.helper.pair(f.target, code(), deadline()).await.is_err());
    assert!(f.host_root.read("inbound.json")["records"]
        .as_array()
        .unwrap()
        .is_empty());
}

/// Drives one inbound connection through the real host ingress and returns its outcome.
async fn ingress_once(
    host: &ExperimentalLanHost,
    attack: impl std::future::Future<Output = ()>,
    listener: &tokio::net::TcpListener,
) -> Result<LanIngress, crate::lan::LanIngressError> {
    let instance: HostInstance = "a".repeat(64).parse().unwrap();
    let serve = async {
        let (socket, _) = listener.accept().await.unwrap();
        host.ingress(socket, &instance, deadline()).await
    };
    let (result, ()) = tokio::join!(serve, attack);
    result
}

#[tokio::test]
async fn malformed_peer_proofs_are_connection_rejections_not_local_storage_failures() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let record = f.prepared().await;
    let receipt = record.state.receipt().unwrap().clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap();
    let host_key = *f.host.public_key();
    let stranger = DeviceIdentity::generate_ephemeral().unwrap();
    let mut malformed = Vec::new();
    for version in [0, 1, 3, u16::MAX] {
        let mut tuple = receipt.tuple.clone();
        tuple.version = version;
        malformed.push(Mode::Recover(tuple.clone()));
        malformed.push(Mode::Activate(Receipt {
            tuple,
            id: receipt.id,
        }));
    }
    let mut unsupported = receipt.tuple.clone();
    unsupported.suite = 9;
    malformed.push(Mode::Recover(unsupported));
    let mut invalid_key = receipt.tuple.clone();
    invalid_key.helper_key = Key(vec![0; 3]);
    malformed.push(Mode::Recover(invalid_key));
    let mut expired = receipt.tuple.clone();
    expired.remaining_ms = u32::MAX;
    malformed.push(Mode::Recover(expired));
    for mode in malformed {
        for identity in [&stranger, &f.helper.identity] {
            let attack = async {
                let mut channel = Channel::durable_client(
                    TcpStream::connect(target).await.unwrap(),
                    identity,
                    Some(host_key),
                )
                .await
                .unwrap();
                open_client(&mut channel, mode.clone(), identity)
                    .await
                    .unwrap();
                assert!(receive::<Response>(&mut channel, RESPONSE).await.is_err());
            };
            let Err(error) = ingress_once(&f.host, attack, &listener).await else {
                panic!("malformed proof was accepted");
            };
            assert_eq!(error.local_storage_failure(), None, "{error:?}");
            assert!(
                !matches!(
                    error,
                    crate::lan::LanIngressError::Pairing(ExchangeError::Storage(_))
                ),
                "{error:?}"
            );
        }
    }
    // The owner keeps serving legitimate peers after every rejected connection.
    let approval = f
        .helper
        .resume(record.handle, f.target, deadline())
        .await
        .unwrap();
    approval.check_current(deadline()).await.unwrap();
    f.host
        .check_current(f.helper.public_key(), 0, deadline())
        .await
        .unwrap();
}

/// A viewer's whole pairing exchange with a code, as `enroll` makes it, but with a transaction
/// id the viewer chose, and with nothing saved on the viewer's side.
async fn enroll_with_transaction(
    target: SocketAddr,
    identity: &DeviceIdentity,
    host_key: [u8; 44],
    transaction: [u8; 16],
) -> Result<Receipt, ExchangeError> {
    let socket = TcpStream::connect(target).await.unwrap();
    let mut channel = Channel::durable_client(socket, identity, Some(host_key)).await?;
    let open = open_client(&mut channel, Mode::Enroll, identity).await?;
    let hello: Hello = receive(&mut channel, HELLO).await?;
    let client = ClientHello {
        transaction,
        generation: 0,
    };
    send(&mut channel, CLIENT, &client).await?;
    let tuple = tuple(
        &hello,
        &client,
        &channel.peer_key,
        identity.public_key(),
        &open,
    )?;
    let code = code();
    let start = ClientLogin::<Suite>::start(&mut OsRng, code.0.as_ref())
        .map_err(|_| ExchangeError::Crypto)?;
    write(&mut channel, 3, &start.message.serialize()).await?;
    let response = CredentialResponse::<Suite>::deserialize(&read(&mut channel, 4).await?)
        .map_err(|_| ExchangeError::Protocol)?;
    let context = tuple.context;
    let finish = password_work(move || {
        start
            .state
            .finish(
                &mut OsRng,
                code.0.as_ref(),
                response,
                ClientLoginFinishParameters::new(Some(&context), Default::default(), Some(&ksf())),
            )
            .map_err(|_| ExchangeError::Authentication)
    })
    .await?;
    write(&mut channel, 5, &finish.message.serialize()).await?;
    receive(&mut channel, RECEIPT).await
}

#[tokio::test]
async fn a_transaction_another_viewer_used_is_refused_and_leaves_the_code_open() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let first = f.prepared().await;
    let used = first.state.tuple().transaction;
    f.host.open_invitation(code()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap();
    let host_key = *f.host.public_key();
    let other = DeviceIdentity::generate_ephemeral().unwrap();
    let reuse = async {
        assert!(enroll_with_transaction(target, &other, host_key, used)
            .await
            .is_err());
    };
    let Err(error) = ingress_once(&f.host, reuse, &listener).await else {
        panic!("a transaction id another viewer holds was accepted");
    };
    assert_eq!(error.local_storage_failure(), None, "{error:?}");
    assert!(
        matches!(
            error,
            crate::lan::LanIngressError::Pairing(ExchangeError::Storage(StoreError::Rejected))
        ),
        "{error:?}"
    );
    // The refusal costs one of the code's starts and leaves it open: the viewer pairs next.
    let fresh = async {
        let fresh = random().unwrap();
        enroll_with_transaction(target, &other, host_key, fresh)
            .await
            .unwrap();
    };
    assert!(matches!(
        ingress_once(&f.host, fresh, &listener).await,
        Ok(LanIngress::PairingHandled(_))
    ));
    // The first viewer's pairing is untouched.
    f.helper
        .resume(first.handle, f.target, deadline())
        .await
        .unwrap()
        .check_current(deadline())
        .await
        .unwrap();
}

#[test]
fn only_genuine_local_store_failures_are_fatal_to_lan_hosting() {
    use crate::lan::LanIngressError;
    for fatal in [
        StoreError::Unsupported,
        StoreError::UnsafePath,
        StoreError::Corrupt,
        StoreError::Io,
    ] {
        assert_eq!(
            LanIngressError::Pairing(ExchangeError::Storage(fatal)).local_storage_failure(),
            Some(fatal)
        );
    }
    for transient in [
        StoreError::Timeout,
        StoreError::Busy,
        StoreError::Exhausted,
        StoreError::Rejected,
    ] {
        assert_eq!(
            LanIngressError::Pairing(ExchangeError::Storage(transient)).local_storage_failure(),
            None
        );
    }
    assert_eq!(
        LanIngressError::Pairing(ExchangeError::Protocol).local_storage_failure(),
        None
    );
    assert_eq!(
        LanIngressError::Session(crate::Error::Io).local_storage_failure(),
        None
    );
}

/// A device that knows no code uses up a code's five starts with five guesses. The host then
/// says the code is used up, for the surfaces that would otherwise open the next code by
/// themselves, and still says so once the code has run out; a code opened on purpose afterwards
/// pairs.
#[tokio::test]
async fn a_code_whose_starts_were_guessed_away_says_so_until_a_new_code_is_opened() {
    use crate::lan::StartLimit;
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    let guess = || PairingCode::parse(b"ZZZZ2345").unwrap();
    assert_eq!(f.host.invitation_limit().await, None);
    for _ in 0..5 {
        let guessed = f.helper.pair(f.target, guess(), deadline()).await;
        assert!(guessed.is_err());
    }
    assert_eq!(f.host.invitation_limit().await, Some(StartLimit::Code));
    assert!(!f.host.invitation_available().await);

    f.host.open_invitation(code()).await.unwrap();
    assert_eq!(f.host.invitation_limit().await, None);
    assert!(f.host.invitation_available().await);
    f.helper.pair(f.target, code(), deadline()).await.unwrap();
    // A code that paired is not used up: it did what it was for.
    assert_eq!(f.host.invitation_limit().await, None);
}

/// Once the host's daily starts are spent, a start of the open code is refused and the code
/// says that the daily budget is used up. The owner's reset forgives the starts counted: the
/// open code takes starts again and pairs, and only its own start is counted again.
#[tokio::test]
async fn the_owners_reset_restores_the_daily_starts_a_spent_budget_refused() {
    use crate::lan::StartLimit;
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;
    for _ in 0..100 {
        f.host.budget.charge(deadline()).await.unwrap();
    }
    assert!(f.helper.pair(f.target, code(), deadline()).await.is_err());
    assert_eq!(f.host.invitation_limit().await, Some(StartLimit::Daily));
    assert!(!f.host.invitation_available().await);
    // A new code alone does not bring the starts back.
    f.host.open_invitation(code()).await.unwrap();
    assert!(f.helper.pair(f.target, code(), deadline()).await.is_err());
    assert_eq!(f.host.invitation_limit().await, Some(StartLimit::Daily));

    f.host.reset_starts(deadline()).await.unwrap();
    let counted = |root: &Root| root.read("inbound.json")["debits"].as_array().map(Vec::len);
    assert_eq!(counted(&f.host_root), Some(0));
    // The code on screen takes starts again, and one that paired is used up by nothing.
    assert_eq!(f.host.invitation_limit().await, None);
    assert!(f.host.invitation_available().await);
    f.helper.pair(f.target, code(), deadline()).await.unwrap();
    assert_eq!(counted(&f.host_root), Some(1));
    assert_eq!(f.host.invitation_limit().await, None);
}

#[tokio::test]
async fn pairing_distinguishes_refused_tls_and_connect_timeout() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let f = Fixture::new().await;

    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_target = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let refused = f.helper.pair(closed_target, code(), deadline()).await;
    assert_eq!(refused.err(), Some(ExchangeError::ConnectRefused));

    let bad_tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_tls_target = bad_tls_listener.local_addr().unwrap();
    let bad_tls_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = bad_tls_listener.accept().await {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        }
    });
    let tls_err = f.helper.pair(bad_tls_target, code(), deadline()).await;
    let _ = bad_tls_task.await;
    assert_eq!(tls_err.err(), Some(ExchangeError::Tls));

    assert!(LAN_CONNECT_WITHIN < crate::lan::DEADLINE);
    assert!(INVITED_CONNECT_WITHIN < LAN_CONNECT_WITHIN);
    assert_eq!(
        classify_connect_error(&std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
        ExchangeError::ConnectRefused
    );
    assert_eq!(
        classify_connect_error(&std::io::Error::from(std::io::ErrorKind::TimedOut)),
        ExchangeError::ConnectTimeout
    );
    assert_eq!(
        classify_connect_error(&std::io::Error::from(
            std::io::ErrorKind::NetworkUnreachable
        )),
        ExchangeError::Transport
    );
    let expired_deadline = f.helper.pair(f.target, code(), Instant::now()).await;
    assert_eq!(expired_deadline.err(), Some(ExchangeError::Timeout));
    assert_eq!(
        connect_timeout_error(Duration::from_secs(1), LAN_CONNECT_WITHIN),
        ExchangeError::Timeout
    );
    assert_eq!(
        connect_timeout_error(Duration::from_secs(5), LAN_CONNECT_WITHIN),
        ExchangeError::ConnectTimeout
    );
}
