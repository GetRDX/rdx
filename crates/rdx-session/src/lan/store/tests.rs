use super::*;
use serde_json::json;
use std::io::{BufRead, Read, Write};

fn event(value: serde_json::Value) {
    println!("RDX_STORE {value}");
    std::io::stdout().flush().unwrap();
}
fn status(error: StoreError) -> &'static str {
    match error {
        StoreError::Rejected => "rejected",
        StoreError::Unsupported => "unsupported",
        StoreError::UnsafePath => "unsafe_path",
        StoreError::Corrupt => "corrupt",
        StoreError::Io => "io",
        StoreError::Timeout => "timeout",
        StoreError::Busy => "busy",
        StoreError::Exhausted => "exhausted",
    }
}
fn wait_line() {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(4097)
        .read_line(&mut line)
        .unwrap();
    assert!(line.len() <= 4096);
}
fn injected_fault(name: &str) -> Fault {
    let name = name.to_owned();
    let mut used = false;
    Fault {
        transition: None,
        action: Some(Box::new(move |phase| {
            if used {
                return Ok(());
            }
            if name == "fail_after_rename" && phase == Phase::AfterRename {
                used = true;
                return Err(StoreError::Io);
            }
            let label = match phase {
                Phase::BeforePublish => "before_publish",
                Phase::AfterRename => "after_rename",
            };
            if name == label {
                used = true;
                event(json!({"event":"phase", "phase":label}));
                wait_line();
            }
            Ok(())
        })),
    }
}

#[test]
#[ignore = "bounded synthetic subprocess role for scripts/verify_lan_store.py"]
fn durable_process_role() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        root: PathBuf,
        action: String,
        timeout_ms: Option<u64>,
        count: Option<u8>,
        fault: Option<String>,
    }
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(4097)
        .read_line(&mut line)
        .unwrap();
    assert!(line.len() <= 4096);
    let input: Input = serde_json::from_str(&line).unwrap();
    assert!(matches!(
        input.action.as_str(),
        "inspect" | "debit" | "hold"
    ));
    let timeout = input.timeout_ms.unwrap_or(1000);
    assert!((1..=10_000).contains(&timeout));
    let mut owner = match Owner::open(
        &input.root,
        ExperimentalStoreChannel::Development,
        std::time::Instant::now() + Duration::from_millis(timeout),
    ) {
        Ok(owner) => owner,
        Err(error) => {
            event(json!({"event":"error", "status":status(error)}));
            return;
        }
    };
    let snapshot = owner.snapshot().unwrap();
    event(
        json!({"event":"opened", "status":"ok", "public_key":owner.identity.public_key().as_slice(), "instance":owner.instance, "count":snapshot.debits.len(), "revision":snapshot.revision}),
    );
    if let Some(fault) = input.fault {
        assert!(matches!(
            fault.as_str(),
            "before_publish" | "after_rename" | "fail_after_rename"
        ));
        owner.fault = injected_fault(&fault);
    }
    if input.action == "hold" {
        wait_line();
    }
    if input.action == "debit" {
        let count = input.count.unwrap_or(1);
        assert!((1..=100).contains(&count));
        for _ in 0..count {
            let result = owner.charge(std::time::Instant::now() + Duration::from_millis(timeout));
            let snapshot = owner.snapshot().unwrap();
            event(
                json!({"event":"debit", "status":result.err().map(status).unwrap_or("ok"), "count":snapshot.debits.len(), "revision":snapshot.revision}),
            );
        }
    }
}

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let nonce = random_id().unwrap();
        let name: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = super::test_root().join(format!("rdx-lan-store-{name}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
    fn open(&self) -> Owner {
        Owner::open(
            &self.0,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_secs(3),
        )
        .unwrap()
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn charge(owner: &mut Owner) -> Result<()> {
    owner.charge(std::time::Instant::now() + Duration::from_secs(3))
}

#[test]
fn debit_survives_restart_and_runtime_uses_one_fixed_baseline() {
    let root = Root::new();
    let mut owner = root.open();
    let key = *owner.identity.public_key();
    let instance = owner.instance;
    owner.test_elapsed = Some(Duration::from_secs(20));
    charge(&mut owner).unwrap();
    owner.test_elapsed = Some(Duration::from_secs(30));
    charge(&mut owner).unwrap();
    assert_eq!(owner.snapshot().unwrap().runtime_seconds, 30);
    drop(owner);
    let mut owner = root.open();
    assert_eq!(*owner.identity.public_key(), key);
    assert_ne!(owner.instance, instance);
    assert_eq!(owner.snapshot().unwrap().debits.len(), 2);
    owner.test_elapsed = Some(Duration::ZERO);
    charge(&mut owner).unwrap();
    assert_eq!(owner.snapshot().unwrap().runtime_seconds, 30);
}

#[test]
fn hundred_debits_require_a_full_accumulated_runtime_period() {
    let root = Root::new();
    let mut owner = root.open();
    owner.test_elapsed = Some(Duration::ZERO);
    for _ in 0..100 {
        charge(&mut owner).unwrap();
    }
    assert_eq!(charge(&mut owner), Err(StoreError::Exhausted));
    drop(owner);
    let mut owner = root.open();
    owner.test_elapsed = Some(Duration::ZERO);
    assert_eq!(charge(&mut owner), Err(StoreError::Exhausted));
    owner.test_elapsed = Some(Duration::from_secs(86_399));
    assert_eq!(charge(&mut owner), Err(StoreError::Exhausted));
    owner.test_elapsed = Some(Duration::from_secs(86_400));
    charge(&mut owner).unwrap();
    assert_eq!(owner.snapshot().unwrap().debits.len(), 1);
}

#[test]
fn exhausted_host_persists_runtime_across_restarts_until_budget_recovers() {
    let root = Root::new();
    let mut owner = root.open();
    owner.test_elapsed = Some(Duration::ZERO);
    for _ in 0..100 {
        charge(&mut owner).unwrap();
    }
    assert_eq!(charge(&mut owner), Err(StoreError::Exhausted));
    // Advancing time while exhausted persists runtime_seconds before returning Exhausted.
    owner.test_elapsed = Some(Duration::from_secs(43_200));
    assert_eq!(charge(&mut owner), Err(StoreError::Exhausted));
    assert_eq!(owner.snapshot().unwrap().runtime_seconds, 43_200);
    drop(owner);

    // After restart, accrued uptime is retained and periodic/shutdown flushes advance it further.
    let mut owner = root.open();
    assert_eq!(owner.snapshot().unwrap().runtime_seconds, 43_200);
    owner.test_elapsed = Some(Duration::from_secs(43_199));
    owner
        .flush_runtime(std::time::Instant::now() + Duration::from_secs(3))
        .unwrap();
    assert_eq!(owner.snapshot().unwrap().runtime_seconds, 86_399);
    assert_eq!(charge(&mut owner), Err(StoreError::Exhausted));
    drop(owner);

    // One more second of host uptime in a third run reaches 24 cumulative hours and recovers.
    let mut owner = root.open();
    assert_eq!(owner.snapshot().unwrap().runtime_seconds, 86_399);
    owner.test_elapsed = Some(Duration::from_secs(1));
    charge(&mut owner).unwrap();
    let snapshot = owner.snapshot().unwrap();
    assert_eq!(snapshot.runtime_seconds, 86_400);
    assert_eq!(snapshot.debits.len(), 1);
}

#[test]
fn flush_runtime_skips_empty_debits_and_prunes_expired_debits_cleanly() {
    let root = Root::new();
    let mut owner = root.open();
    owner.test_elapsed = Some(Duration::from_secs(100));
    owner
        .flush_runtime(std::time::Instant::now() + Duration::from_secs(3))
        .unwrap();
    let snapshot = owner.snapshot().unwrap();
    assert_eq!(snapshot.revision, 0);
    assert_eq!(snapshot.runtime_seconds, 0);

    owner.test_elapsed = Some(Duration::from_secs(10));
    charge(&mut owner).unwrap();
    owner.test_elapsed = Some(Duration::from_secs(10 + 86_400));
    owner
        .flush_runtime(std::time::Instant::now() + Duration::from_secs(3))
        .unwrap();
    drop(owner);

    // Reopening validates schema invariants including latest_operation == None once debits clear.
    let reopened = root.open();
    let snapshot = reopened.snapshot().unwrap();
    assert_eq!(snapshot.runtime_seconds, 10 + 86_400);
    assert!(snapshot.debits.is_empty());
    assert_eq!(snapshot.latest_operation, None);
}

#[test]
fn uncertain_replacement_is_adopted_before_next_debit() {
    let root = Root::new();
    let mut owner = root.open();
    owner.fault = injected_fault("fail_after_rename");
    assert_eq!(charge(&mut owner), Err(StoreError::Io));
    assert_eq!(owner.snapshot().unwrap().debits.len(), 1);
    charge(&mut owner).unwrap();
    assert_eq!(owner.snapshot().unwrap().debits.len(), 2);
    drop(owner);
    assert_eq!(root.open().snapshot().unwrap().revision, 2);
}

#[test]
fn incomplete_identity_and_hostile_files_are_preserved() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for attack in [
        "missing_identity",
        "mode",
        "symlink",
        "hardlink",
        "fifo",
        "corrupt",
        "oversize",
        "unknown",
    ] {
        let root = Root::new();
        drop(root.open());
        let file = root.0.join("inbound.json");
        let original = std::fs::read(&file).unwrap();
        let saved = root.0.with_extension("saved");
        match attack {
            "missing_identity" => std::fs::remove_file(root.0.join("identity.json")).unwrap(),
            "mode" => {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap()
            }
            "symlink" => {
                std::fs::rename(&file, &saved).unwrap();
                symlink(&saved, &file).unwrap();
            }
            "hardlink" => std::fs::hard_link(&file, &saved).unwrap(),
            "fifo" => {
                std::fs::remove_file(&file).unwrap();
                let name = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }
            "corrupt" => std::fs::write(&file, b"{").unwrap(),
            "oversize" => std::fs::write(&file, vec![b' '; 16 * 1024 + 1]).unwrap(),
            "unknown" => std::fs::write(root.0.join("unexpected"), b"synthetic").unwrap(),
            _ => unreachable!(),
        }
        assert!(
            Owner::open(
                &root.0,
                ExperimentalStoreChannel::Development,
                std::time::Instant::now() + Duration::from_millis(100)
            )
            .is_err(),
            "{attack}"
        );
        if matches!(attack, "symlink" | "hardlink") {
            assert_eq!(std::fs::read(&saved).unwrap(), original);
            std::fs::remove_file(saved).unwrap();
        }
    }
}

async fn test_host(
    root: &Root,
    mut make_fault: impl FnMut() -> Fault,
) -> super::super::ExperimentalLanHost {
    let (identity, instance, budget) = crate::lan::tests::retry_busy(|| {
        open_with_fault(
            root.0.clone(),
            ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(3),
            make_fault(),
        )
    })
    .await
    .unwrap();
    super::super::ExperimentalLanHost {
        identity,
        instance,
        budget,
        invitation: tokio::sync::Mutex::new(None),
        // These stores sit straight in the shared scratch directory, with no place beside.
        viewer_names: None,
    }
}

#[tokio::test]
async fn loaded_identity_confirms_real_tls_and_renewals_keep_one_instance() {
    use super::super::*;
    use tokio::net::{TcpListener, TcpStream};
    let _serial = tests::PASSWORD_TESTS.lock().await;
    let root = Root::new();
    let host = test_host(&root, Fault::default).await;
    let first = host
        .open_invitation(PairingCode::generate().unwrap())
        .await
        .unwrap();
    first.accepted_start().await.unwrap();
    let code = PairingCode::generate().unwrap();
    let invitation = host
        .open_invitation(code.expose(|bytes| PairingCode::parse(bytes).unwrap()))
        .await
        .unwrap();
    assert_eq!(first.0.instance, invitation.0.instance);
    assert!(matches!(first.debit(), Err(ExchangeError::Consumed)));
    let host_key = *host.public_key();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let serving = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        host.enroll(socket, &invitation).await
    });
    drop(first);
    let result = enroll_client(
        TcpStream::connect(address).await.unwrap(),
        &DeviceIdentity::generate_ephemeral().unwrap(),
        code,
    )
    .await
    .unwrap();
    assert_eq!(result.peer_key(), &host_key);
    assert_eq!(
        result.context_digest(),
        serving.await.unwrap().unwrap().context_digest()
    );
    let path = root.0.clone();
    let owner = tokio::task::spawn_blocking(move || {
        Owner::open(
            &path,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_secs(3),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(owner.identity.public_key(), &host_key);
    assert_eq!(owner.snapshot().unwrap().debits.len(), 2);
}

#[tokio::test]
async fn failed_durable_debit_sends_no_ke2_and_retains_the_visible_debit() {
    use super::super::*;
    use opaque_ke::ClientLogin;
    use tokio::net::{TcpListener, TcpStream};
    let _serial = tests::PASSWORD_TESTS.lock().await;
    let root = Root::new();
    let host = test_host(&root, || injected_fault("fail_after_rename")).await;
    let code = PairingCode::generate().unwrap();
    let invitation = host
        .open_invitation(code.expose(|bytes| PairingCode::parse(bytes).unwrap()))
        .await
        .unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let serving = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let result = host.enroll(socket, &invitation).await;
        (result, host, invitation)
    });
    let mut channel = tls::Channel::client(
        TcpStream::connect(address).await.unwrap(),
        &DeviceIdentity::generate_ephemeral().unwrap(),
    )
    .await
    .unwrap();
    protocol::HostHello::read(&mut channel.stream)
        .await
        .unwrap();
    protocol::ClientHello::fresh()
        .unwrap()
        .write(&mut channel.stream)
        .await
        .unwrap();
    let start = ClientLogin::<Suite>::start(&mut OsRng, code.0.as_ref()).unwrap();
    protocol::write_frame(
        &mut channel.stream,
        protocol::KE1,
        &start.message.serialize(),
    )
    .await
    .unwrap();
    assert!(protocol::read_frame(&mut channel.stream, protocol::KE2)
        .await
        .is_err());
    let (result, host, invitation) = serving.await.unwrap();
    assert_eq!(result, Err(ExchangeError::Storage(StoreError::Io)));
    host.budget
        .charge(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
    drop(invitation);
    drop(host);
    let path = root.0.clone();
    let owner = tokio::task::spawn_blocking(move || {
        Owner::open(
            &path,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_secs(3),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(owner.snapshot().unwrap().debits.len(), 2);
}

#[tokio::test]
async fn timed_out_started_write_keeps_lease_until_its_syscall_path_finishes() {
    let root = Root::new();
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let gate = Arc::new(std::sync::Mutex::new((Some(entered), blocked)));
    let (_, _, budget) = crate::lan::tests::retry_busy(|| {
        let gate = Arc::clone(&gate);
        let fault = Fault {
            transition: None,
            action: Some(Box::new(move |phase| {
                if phase == Phase::BeforePublish {
                    let mut guard = gate.lock().unwrap();
                    if let Some(entered) = guard.0.take() {
                        let _ = entered.send(());
                        guard.1.recv().unwrap();
                    }
                }
                Ok(())
            })),
        };
        open_with_fault(
            root.0.clone(),
            ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(3),
            fault,
        )
    })
    .await
    .unwrap();
    let request = tokio::spawn(async move {
        budget
            .charge(tokio::time::Instant::now() + Duration::from_millis(100))
            .await
    });
    observed.await.unwrap();
    assert_eq!(request.await.unwrap(), Err(StoreError::Timeout));
    let path = root.0.clone();
    let contention = tokio::task::spawn_blocking(move || {
        Owner::open(
            &path,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_millis(50),
        )
    })
    .await
    .unwrap();
    assert!(matches!(contention, Err(StoreError::Timeout)));
    release.send(()).unwrap();
    let path = root.0.clone();
    let owner = tokio::task::spawn_blocking(move || {
        Owner::open(
            &path,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_secs(3),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(owner.snapshot().unwrap().debits.len(), 1);
}

#[tokio::test]
async fn retained_invitation_does_not_keep_a_dropped_host_lease_alive() {
    use super::super::*;
    let _serial = tests::PASSWORD_TESTS.lock().await;
    let root = Root::new();
    let host = test_host(&root, Fault::default).await;
    let invitation = host
        .open_invitation(PairingCode::generate().unwrap())
        .await
        .unwrap();
    let old_instance = *host.host_instance();
    drop(host);
    let next = test_host(&root, Fault::default).await;
    assert_ne!(*next.host_instance(), old_instance);
    assert!(matches!(
        invitation.accepted_start().await,
        Err(ExchangeError::Storage(StoreError::Io))
    ));
    assert!(!invitation
        .0
        .budget
        .as_ref()
        .unwrap()
        .belongs_to(&next.budget));
}

/// The temporary files in a store's folder, by name.
fn temporaries(root: &Root) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&root.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(".pending-"))
        .collect();
    names.sort();
    names
}

#[test]
fn a_publish_that_fails_leaves_no_temporary_file_behind() {
    let root = Root::new();
    let mut owner = root.open();
    owner.fault = Fault {
        transition: None,
        action: Some(Box::new(|phase| match phase {
            Phase::BeforePublish => Err(StoreError::Io),
            Phase::AfterRename => Ok(()),
        })),
    };
    // More failed writes than the store's folder could once hold stray files for.
    for _ in 0..9 {
        assert_eq!(
            owner.charge(std::time::Instant::now() + Duration::from_secs(3)),
            Err(StoreError::Io)
        );
    }
    assert_eq!(temporaries(&root), Vec::<String>::new());
    owner.fault = Fault::default();
    owner
        .charge(std::time::Instant::now() + Duration::from_secs(3))
        .unwrap();
    drop(owner);
    root.open();
}

#[test]
fn a_folder_with_more_temporary_files_than_its_bound_is_refused() {
    use std::os::unix::fs::OpenOptionsExt;
    let root = Root::new();
    drop(root.open());
    // Role-free names, which no open removes, so the bound itself decides.
    let temporary = |index: u8| {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(root.0.join(format!(".pending-{index:032x}")))
            .unwrap();
    };
    (0..64).for_each(temporary);
    drop(root.open());
    temporary(64);
    assert!(matches!(
        Owner::open(
            &root.0,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_secs(3),
        ),
        Err(StoreError::Corrupt)
    ));
}

#[test]
fn stale_temporaries_from_a_crash_are_removed_by_the_role_that_wrote_them() {
    use std::os::unix::fs::OpenOptionsExt;
    let root = Root::new();
    drop(root.open());
    let stale = |prefix: &str, count: u8| {
        for index in 0..count {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(root.0.join(format!("{prefix}{index:032x}")))
                .unwrap()
                .write_all(b"unpublished")
                .unwrap();
        }
    };
    // Ten left by an earlier build, more than the folder once held. They named no role, so no
    // one lock says that their writer is gone, and they stay.
    stale(".pending-", 10);
    drop(root.open());
    let legacy: Vec<String> = (0..10u8)
        .map(|index| format!(".pending-{index:032x}"))
        .collect();
    assert_eq!(temporaries(&root), legacy);
    // A role's owner removes only its own role's files: the other role may be writing one.
    stale(".pending-identity-", 1);
    stale(".pending-inbound-", 9);
    stale(".pending-outbound-", 2);
    drop(root.open());
    let outbound: Vec<String> = (0..2u8)
        .map(|index| format!(".pending-outbound-{index:032x}"))
        .collect();
    assert_eq!(temporaries(&root), [legacy.clone(), outbound].concat());
    drop(
        OutboundOwner::open(
            &root.0,
            ExperimentalStoreChannel::Development,
            std::time::Instant::now() + Duration::from_secs(3),
            Contention::Waits,
        )
        .unwrap(),
    );
    assert_eq!(temporaries(&root), legacy);
}

/// A host whose store's thread, at the first write it makes, says so on `entered` and holds
/// there until `release` is sent or dropped.
async fn held_at_first_write(
    root: &Root,
) -> (
    Arc<super::super::ExperimentalLanHost>,
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let gate = Arc::new(std::sync::Mutex::new((Some(entered), held)));
    let host = test_host(root, || {
        let gate = Arc::clone(&gate);
        Fault {
            transition: None,
            action: Some(Box::new(move |phase| {
                if phase == Phase::BeforePublish {
                    let mut guard = gate.lock().unwrap();
                    if let Some(entered) = guard.0.take() {
                        let _ = entered.send(());
                        let _ = guard.1.recv();
                    }
                }
                Ok(())
            })),
        }
    })
    .await;
    (Arc::new(host), observed, release)
}

/// A store whose thread is held inside a write until `release` is sent or dropped: whatever
/// else is asked of the store meanwhile waits behind that write.
async fn wedged_host(
    root: &Root,
) -> (
    Arc<super::super::ExperimentalLanHost>,
    std::sync::mpsc::Sender<()>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (host, observed, release) = held_at_first_write(root).await;
    let budget = host.budget.clone();
    let writing = tokio::spawn(async move {
        budget
            .charge(tokio::time::Instant::now() + Duration::from_secs(15))
            .await
    });
    observed.await.unwrap();
    (host, release, writing)
}

/// Serves one connection as a host's listener serves it, and gives what it ended with.
async fn serve_one(
    host: &Arc<super::super::ExperimentalLanHost>,
) -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<Option<super::super::LanIngressError>>,
) {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let serving = Arc::clone(host);
    let instance: crate::HostInstance = "a".repeat(64).parse().unwrap();
    let served = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let until = tokio::time::Instant::now() + Duration::from_secs(4);
        serving.ingress(socket, &instance, until).await.err()
    });
    (address, served)
}

/// A device that proves a key this host never paired with is refused without the store being
/// asked: that thread also renews every open session's approval, and asking it would have it
/// read, and flush, the store for anybody on the network. It hears what the store's refusal
/// would have it hear: that this host holds no pairing for it.
#[tokio::test]
async fn a_proof_for_a_key_this_host_never_paired_is_refused_without_the_store() {
    use super::super::activation::model::{Key, Receipt, Tuple};
    let root = Root::new();
    let (host, release, writing) = wedged_host(&root).await;
    let (address, served) = serve_one(&host).await;
    let stranger = DeviceIdentity::generate_ephemeral().unwrap();
    let socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let pin = *host.public_key();
    let alpns = super::super::session::ALPNS;
    let channel = super::super::tls::Channel::session_client(socket, &stranger, pin, alpns);
    let mut channel = channel.await.ok().unwrap();
    let receipt = Receipt {
        tuple: Tuple {
            version: 2,
            suite: 1,
            scope: 2,
            host_key: Key::new(host.public_key()),
            helper_key: Key::new(stranger.public_key()),
            instance: *host.host_instance(),
            pairing: [1; 16],
            transaction: [2; 16],
            context: [3; 32],
            remaining_ms: 120_000,
            host_generation: 0,
            helper_generation: 0,
        },
        id: [4; 16],
    };
    let answer = super::super::session::prove_fixture(&mut channel, receipt).await;
    let served = served.await.unwrap();
    // Let the write finish before anything is checked, so that a failure leaves no write
    // going on in the directory that is removed.
    release.send(()).unwrap();
    assert_eq!(writing.await.unwrap(), Ok(()));
    assert_eq!(answer, Err(crate::Error::PairingNotAccepted));
    let refusal = super::super::LanIngressError::Session(crate::Error::Unauthorized);
    assert_eq!(served, Some(refusal));
}

/// A host with no invitation open declines an enrollment as the store would, without asking
/// the store.
#[tokio::test]
async fn an_enrollment_with_no_invitation_open_is_declined_without_the_store() {
    let root = Root::new();
    let viewer_root = Root::new();
    let (host, release, writing) = wedged_host(&root).await;
    let (address, served) = serve_one(&host).await;
    let viewer = super::super::ExperimentalLanHelper::open(
        viewer_root.0.clone(),
        ExperimentalStoreChannel::Development,
        tokio::time::Instant::now() + Duration::from_secs(3),
    )
    .await
    .unwrap();
    let code = super::super::PairingCode::generate().unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    let pairing = viewer.pair(address, code, until).await;
    let served = served.await.unwrap();
    release.send(()).unwrap();
    assert_eq!(writing.await.unwrap(), Ok(()));
    assert_eq!(pairing.err(), Some(ExchangeError::Declined));
    let refusal = ExchangeError::Storage(StoreError::Rejected);
    assert_eq!(
        served,
        Some(super::super::LanIngressError::Pairing(refusal))
    );
}

/// A pairing with the right code that finds all four of the store's slots taken, past its
/// first login message, waits for one to be given back and pairs, where ending it would tell
/// the person that the code was wrong. The start it spent is the store's first write, which
/// the host makes only once the exchange got that far.
#[tokio::test]
async fn a_pairing_that_finds_every_store_slot_taken_waits_for_one() {
    use std::net::{IpAddr, Ipv4Addr};
    let _serial = super::super::tests::PASSWORD_TESTS.lock().await;
    let (root, viewer_root) = (Root::new(), Root::new());
    let (host, mut written, release) = held_at_first_write(&root).await;
    let code = super::super::PairingCode::generate().unwrap();
    let typed = super::super::PairingCode::parse(&code.expose(|code| *code)).unwrap();
    host.open_invitation(code).await.unwrap();
    let device = |n| IpAddr::from(Ipv4Addr::new(192, 0, 2, n));
    let mut held: Vec<_> = (1..=4)
        .map(|n| host.budget.connection(device(n)).unwrap())
        .collect();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let serving = Arc::clone(&host);
    let server = tokio::spawn(async move {
        let mut admitting = tokio::task::JoinSet::new();
        let instance: crate::HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (host, instance) = (Arc::clone(&serving), instance.clone());
            admitting.spawn(async move {
                let until = tokio::time::Instant::now() + Duration::from_secs(15);
                let _ = host.ingress(socket, &instance, until).await;
            });
        }
    });
    let viewer = super::super::ExperimentalLanHelper::open(
        viewer_root.0.clone(),
        ExperimentalStoreChannel::Development,
        tokio::time::Instant::now() + Duration::from_secs(3),
    )
    .await
    .unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    let pairing = viewer.pair(address, typed, until);
    let mut pairing = std::pin::pin!(pairing);
    let ended_early = tokio::select! {
        biased;
        _ = &mut written => None,
        paired = &mut pairing => Some(paired.err()),
    };
    // One holder ends while the pairing waits, and the start's write goes through.
    drop(held.pop());
    release.send(()).unwrap();
    let paired = match ended_early {
        Some(error) => Err(error),
        None => pairing.await.map(drop).map_err(Some),
    };
    server.abort();
    let _ = server.await;
    assert_eq!(
        paired,
        Ok(()),
        "the host ended a pairing whose code was right"
    );
    drop(held);
}
