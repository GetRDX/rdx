#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyInbound {
    schema: u8,
    channel: ExperimentalStoreChannel,
    public_key: Vec<u8>,
    runtime_seconds: u64,
    revision: u64,
    debits: Vec<Debit>,
    latest_operation: Option<[u8; 16]>,
}
fn parse_inbound(bytes: &[u8], channel: ExperimentalStoreChannel, key: &[u8]) -> Result<Inbound> {
    let schema = serde_json::from_slice::<serde_json::Value>(bytes)
        .map_err(|_| StoreError::Corrupt)?["schema"]
        .as_u64()
        .ok_or(StoreError::Corrupt)?;
    let value = match schema {
        1 => {
            let old: LegacyInbound =
                serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
            if old.schema != 1
                || old.revision < old.debits.len() as u64
                || (old.revision == 0) != old.debits.is_empty()
            {
                return Err(StoreError::Corrupt);
            }
            Inbound {
                schema: 2,
                channel: old.channel,
                public_key: old.public_key,
                runtime_seconds: old.runtime_seconds,
                revision: old.revision.checked_add(1).ok_or(StoreError::Corrupt)?,
                debits: old.debits,
                latest_operation: old.latest_operation,
                peers: vec![],
                records: vec![],
            }
        }
        2 => serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?,
        _ => return Err(StoreError::Corrupt),
    };
    value.validate(channel, key)?;
    Ok(value)
}
#[cfg(all(feature = "host-config", not(target_os = "ios")))]
fn migrate_inbound(
    directory: &Directory,
    channel: ExperimentalStoreChannel,
    key: &[u8],
) -> Result<()> {
    let before = directory
        .read("inbound.json", LIMIT)?
        .ok_or(StoreError::Corrupt)?;
    let intended = parse_inbound(&before, channel, key)?;
    if serde_json::from_slice::<serde_json::Value>(&before).map_err(|_| StoreError::Corrupt)?
        ["schema"]
        == 1
    {
        migrate_publish(directory, "inbound.json", before, encode(&intended)?)?;
    }
    Ok(())
}
fn migrate_publish(
    directory: &Directory,
    name: &str,
    before: Vec<u8>,
    intended: Zeroizing<Vec<u8>>,
) -> Result<()> {
    if let Err(error) = directory.publish(name, &intended, true, &mut Fault::default()) {
        let actual = directory.read(name, LIMIT)?.ok_or(StoreError::Corrupt)?;
        if actual != before && actual.as_slice() != intended.as_slice() {
            return Err(StoreError::Corrupt);
        }
        directory.resync(name)?;
        return Err(error);
    }
    Ok(())
}
fn parse_outbound(
    bytes: &[u8],
    channel: ExperimentalStoreChannel,
    key: &[u8],
) -> Result<OutboundDocument> {
    let schema = serde_json::from_slice::<serde_json::Value>(bytes)
        .map_err(|_| StoreError::Corrupt)?["schema"]
        .as_u64()
        .ok_or(StoreError::Corrupt)?;
    let value = match schema {
        1 => {
            let old: ReservedOutbound =
                serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
            if old.schema != 1 || !old.reserved_empty {
                return Err(StoreError::Corrupt);
            }
            OutboundDocument {
                schema: 2,
                channel: old.channel,
                public_key: old.public_key,
                revision: 1,
                peers: vec![],
                records: vec![],
            }
        }
        2 => serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?,
        _ => return Err(StoreError::Corrupt),
    };
    value.validate(channel, key)?;
    Ok(value)
}
fn validate_other(
    directory: &Directory,
    channel: ExperimentalStoreChannel,
    key: &[u8],
) -> Result<()> {
    parse_inbound(
        &directory
            .read("inbound.json", LIMIT)?
            .ok_or(StoreError::Corrupt)?,
        channel,
        key,
    )?;
    parse_outbound(
        &directory
            .read("outbound.json", LIMIT)?
            .ok_or(StoreError::Corrupt)?,
        channel,
        key,
    )?;
    Ok(())
}
fn deadline(until: Instant) -> Result<()> {
    if Instant::now() >= until {
        Err(StoreError::Timeout)
    } else {
        Ok(())
    }
}
pub(super) fn transition_fault(name: &'static str, phase: Phase) -> Result<()> {
    use super::super::activation::fault;
    match (name, phase) {
        ("prepared", Phase::BeforePublish) => fault("prepared_before_publish"),
        ("prepared", Phase::AfterRename) => fault("prepared_after_rename"),
        ("host_approval", Phase::BeforePublish) => fault("host_approval_before_publish"),
        ("host_approval", Phase::AfterRename) => fault("host_approval_after_rename"),
        ("intent", Phase::BeforePublish) => fault("intent_before_publish"),
        ("intent", Phase::AfterRename) => fault("intent_after_rename"),
        ("helper_approval", Phase::BeforePublish) => fault("helper_approval_before_publish"),
        ("helper_approval", Phase::AfterRename) => fault("helper_approval_after_rename"),
        _ => Ok(()),
    }
}
fn publish_transition(
    directory: &Directory,
    name: &str,
    bytes: &[u8],
    point: &'static str,
    fault: &mut Fault,
) -> Result<()> {
    fault.transition = Some(point);
    let result = directory.publish(name, bytes, true, fault);
    fault.transition = None;
    result
}
#[cfg(all(feature = "host", not(target_os = "ios")))]
impl Owner {
    fn commit(
        &mut self,
        before: Inbound,
        mut next: Inbound,
        until: Instant,
        point: &'static str,
    ) -> Result<()> {
        next.revision = before.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        next.validate(self.channel, self.identity.public_key())?;
        let bytes = encode(&next)?;
        deadline(until)?;
        self.state = State::Uncertain {
            before,
            intended: next.clone(),
        };
        publish_transition(
            &self.directory,
            "inbound.json",
            &bytes,
            point,
            &mut self.fault,
        )?;
        self.state = State::Ready(next);
        deadline(until)
    }
    inbound_execute!();
}
enum OutboundSnapshot {
    Ready(OutboundDocument),
    Uncertain {
        before: OutboundDocument,
        intended: OutboundDocument,
    },
    Poisoned,
}
pub(super) struct OutboundOwner {
    directory: Directory,
    _lease: File,
    pub(super) identity: DeviceIdentity,
    channel: ExperimentalStoreChannel,
    state: OutboundSnapshot,
    leases: super::super::session::lease::Registry,
    fault: Fault,
}
impl OutboundOwner {
    /// Opens the role, waiting for another holder of its lock or refusing at once
    /// (`contention`).
    pub(super) fn open(
        root: &Path,
        channel: ExperimentalStoreChannel,
        until: Instant,
        contention: Contention,
    ) -> Result<Self> {
        let (directory, identity) = bootstrap(root, channel, until)?;
        let lease = directory.lock_as("outbound.lock", until, contention)?;
        directory.remove_stale_temporaries("outbound")?;
        let before = directory
            .read("outbound.json", LIMIT)?
            .ok_or(StoreError::Corrupt)?;
        let document = parse_outbound(&before, channel, identity.public_key())?;
        if serde_json::from_slice::<serde_json::Value>(&before).map_err(|_| StoreError::Corrupt)?
            ["schema"]
            == 1
        {
            migrate_publish(&directory, "outbound.json", before, encode(&document)?)?;
        }
        directory.resync("outbound.json")?;
        deadline(until)?;
        Ok(Self {
            directory,
            _lease: lease,
            identity,
            channel,
            state: OutboundSnapshot::Ready(document),
            leases: Default::default(),
            fault: Fault::default(),
        })
    }
    fn reconcile(&mut self) -> Result<OutboundDocument> {
        let actual = parse_outbound(
            &self
                .directory
                .read("outbound.json", LIMIT)?
                .ok_or(StoreError::Corrupt)?,
            self.channel,
            self.identity.public_key(),
        )?;
        let valid = match &self.state {
            OutboundSnapshot::Ready(old) => *old == actual,
            OutboundSnapshot::Uncertain { before, intended } => {
                *before == actual || *intended == actual
            }
            OutboundSnapshot::Poisoned => false,
        };
        if !valid {
            self.leases.cancel_all();
            self.state = OutboundSnapshot::Poisoned;
            return Err(StoreError::Corrupt);
        }
        self.directory.resync("outbound.json")?;
        self.state = OutboundSnapshot::Ready(actual.clone());
        Ok(actual)
    }
    fn commit(
        &mut self,
        before: OutboundDocument,
        mut next: OutboundDocument,
        until: Instant,
        point: &'static str,
    ) -> Result<()> {
        next.revision = before.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        next.validate(self.channel, self.identity.public_key())?;
        let bytes = encode(&next)?;
        deadline(until)?;
        self.state = OutboundSnapshot::Uncertain {
            before,
            intended: next.clone(),
        };
        publish_transition(
            &self.directory,
            "outbound.json",
            &bytes,
            point,
            &mut self.fault,
        )?;
        self.state = OutboundSnapshot::Ready(next);
        deadline(until)
    }
    fn reconcile_until(&mut self, _until: Instant) -> Result<OutboundDocument> {
        self.reconcile()
    }
    outbound_execute!();
}

#[cfg(test)]
mod activation_store_tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let suffix: String = random_id()
                .unwrap()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let path = super::super::test_root().join(format!("rdx-lan-role-test-{suffix}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
        fn host(&self) -> Owner {
            Owner::open(
                &self.0,
                ExperimentalStoreChannel::Development,
                Instant::now() + Duration::from_secs(3),
            )
            .unwrap()
        }
        fn helper(&self) -> OutboundOwner {
            OutboundOwner::open(
                &self.0,
                ExperimentalStoreChannel::Development,
                Instant::now() + Duration::from_secs(3),
                Contention::Waits,
            )
            .unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn legacy_fixture(root: &Root) -> (Vec<u8>, serde_json::Value) {
        let mut owner = root.host();
        owner.test_elapsed = Some(Duration::from_secs(17));
        for _ in 0..2 {
            owner
                .charge(Instant::now() + Duration::from_secs(3))
                .unwrap();
        }
        drop(owner);
        let identity = std::fs::read(root.0.join("identity.json")).unwrap();
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.0.join("inbound.json")).unwrap()).unwrap();
        old["schema"] = 1.into();
        old.as_object_mut().unwrap().remove("peers");
        old.as_object_mut().unwrap().remove("records");
        std::fs::write(
            root.0.join("inbound.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        (identity, old)
    }
    #[test]
    fn both_migration_orders_preserve_identity_runtime_and_every_old_debit() {
        for helper_first in [false, true] {
            let root = Root::new();
            let (identity, old) = legacy_fixture(&root);
            if helper_first {
                drop(root.helper());
            }
            let host = root.host();
            let snapshot = host.snapshot().unwrap();
            assert_eq!(snapshot.revision, 3);
            assert_eq!(snapshot.runtime_seconds, 17);
            assert_eq!(snapshot.debits.len(), 2);
            assert_eq!(
                serde_json::to_value(&snapshot.debits).unwrap(),
                old["debits"]
            );
            assert_eq!(
                serde_json::to_value(snapshot.latest_operation).unwrap(),
                old["latest_operation"]
            );
            let before = std::fs::read(root.0.join("inbound.json")).unwrap();
            let helper = root.helper();
            assert_eq!(helper.reconcile_for_test_revision(), 1);
            assert_eq!(std::fs::read(root.0.join("inbound.json")).unwrap(), before);
            assert_eq!(
                std::fs::read(root.0.join("identity.json")).unwrap(),
                identity
            );
            drop(helper);
            drop(host);
            drop(root.host());
            drop(root.helper());
        }
    }
    impl OutboundOwner {
        fn reconcile_for_test_revision(&self) -> u64 {
            match &self.state {
                OutboundSnapshot::Ready(s) => s.revision,
                _ => panic!("expected ready"),
            }
        }
    }
    #[test]
    fn malformed_legacy_revision_is_rejected_without_migration_or_reset() {
        let root = Root::new();
        let (_, mut old) = legacy_fixture(&root);
        old["revision"] = 1.into();
        let bytes = serde_json::to_vec(&old).unwrap();
        std::fs::write(root.0.join("inbound.json"), &bytes).unwrap();
        assert!(matches!(
            Owner::open(
                &root.0,
                ExperimentalStoreChannel::Development,
                Instant::now() + Duration::from_secs(1)
            ),
            Err(StoreError::Corrupt)
        ));
        assert_eq!(std::fs::read(root.0.join("inbound.json")).unwrap(), bytes);
    }
    #[test]
    fn each_role_retains_an_independent_lifetime_lease() {
        let root = Root::new();
        let host = root.host();
        let helper = root.helper();
        assert!(matches!(
            Owner::open(
                &root.0,
                ExperimentalStoreChannel::Development,
                Instant::now() + Duration::from_millis(30)
            ),
            Err(StoreError::Timeout)
        ));
        assert!(matches!(
            OutboundOwner::open(
                &root.0,
                ExperimentalStoreChannel::Development,
                Instant::now() + Duration::from_millis(30),
                Contention::Waits,
            ),
            Err(StoreError::Timeout)
        ));
        drop(host);
        drop(root.host());
        drop(helper);
        drop(root.helper());
    }
    #[test]
    fn outbound_uncertain_replacement_adopts_only_exact_predecessor_or_successor() {
        let root = Root::new();
        let mut owner = root.helper();
        let before = owner.reconcile().unwrap();
        let mut next = before.clone();
        let identity = DeviceIdentity::generate_ephemeral().unwrap();
        revoke(&mut next.peers, &Key::new(identity.public_key()), 0, false).unwrap();
        owner.fault = Fault {
            transition: None,
            action: Some(Box::new(|phase| {
                if phase == Phase::AfterRename {
                    Err(StoreError::Io)
                } else {
                    Ok(())
                }
            })),
        };
        assert_eq!(
            owner.commit(
                before,
                next,
                Instant::now() + Duration::from_secs(3),
                "local"
            ),
            Err(StoreError::Io)
        );
        let actual = owner.reconcile().unwrap();
        assert_eq!(actual.revision, 2);
        assert_eq!(actual.peers.len(), 1);
        let mut foreign = actual;
        foreign.revision += 1;
        owner
            .directory
            .publish(
                "outbound.json",
                &encode(&foreign).unwrap(),
                true,
                &mut Fault::default(),
            )
            .unwrap();
        assert_eq!(owner.reconcile().unwrap_err(), StoreError::Corrupt);
    }
    #[test]
    fn failed_local_revocation_keeps_original_prepared_deadline_when_predecessor_survives() {
        let root = Root::new();
        let mut owner = root.host();
        let before = owner.reconcile().unwrap();
        let mut prepared = before.clone();
        let helper = DeviceIdentity::generate_ephemeral().unwrap();
        let key = Key::new(helper.public_key());
        let tuple = Tuple {
            version: 2,
            suite: 1,
            scope: 2,
            host_key: Key::new(owner.identity.public_key()),
            helper_key: key.clone(),
            instance: owner.instance,
            pairing: random_id().unwrap(),
            transaction: random_id().unwrap(),
            context: [7; 32],
            remaining_ms: 120000,
            host_generation: 0,
            helper_generation: 0,
        };
        paired(&mut prepared.peers, key.clone(), 0);
        prepared.records.push(InboundRecord::Prepared(Receipt {
            tuple: tuple.clone(),
            id: random_id().unwrap(),
        }));
        owner
            .commit(
                before,
                prepared,
                Instant::now() + Duration::from_secs(3),
                "prepared",
            )
            .unwrap();
        owner
            .prepared_deadlines
            .insert(tuple.transaction, Instant::now() + Duration::from_secs(30));
        owner.fault = Fault {
            transition: None,
            action: Some(Box::new(|phase| {
                if phase == Phase::BeforePublish {
                    Err(StoreError::Io)
                } else {
                    Ok(())
                }
            })),
        };
        assert!(matches!(
            owner.execute(
                InboundCommand::Revoke {
                    key: key.clone(),
                    expected: 0,
                    repair: false
                },
                Instant::now() + Duration::from_secs(3)
            ),
            Err(StoreError::Io)
        ));
        owner.fault = Fault::default();
        assert!(matches!(
            owner.execute(
                InboundCommand::Resume {
                    tuple,
                    receipt: None,
                    actual_key: key,
                    activate: false
                },
                Instant::now() + Duration::from_secs(3)
            ),
            Ok(InboundReply::Resumed {
                expires: Some(_),
                ..
            })
        ));
    }
    #[test]
    fn schema_two_requires_all_fields_and_never_parses_as_reserved_empty() {
        let root = Root::new();
        let helper = root.helper();
        drop(helper);
        let path = root.0.join("outbound.json");
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        document.as_object_mut().unwrap().remove("peers");
        let before = serde_json::to_vec(&document).unwrap();
        std::fs::write(&path, &before).unwrap();
        assert!(matches!(
            OutboundOwner::open(
                &root.0,
                ExperimentalStoreChannel::Development,
                Instant::now() + Duration::from_secs(1),
                Contention::Waits,
            ),
            Err(StoreError::Corrupt)
        ));
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
    #[test]
    fn local_tombstones_never_evict_at_capacity_and_generations_fail_closed() {
        let mut peers = Vec::new();
        for _ in 0..256 {
            let key = Key::new(DeviceIdentity::generate_ephemeral().unwrap().public_key());
            assert_eq!(revoke(&mut peers, &key, 0, false).unwrap().0, 1);
        }
        let extra = Key::new(DeviceIdentity::generate_ephemeral().unwrap().public_key());
        assert_eq!(
            revoke(&mut peers, &extra, 0, false),
            Err(StoreError::Rejected)
        );
        assert_eq!(peers.len(), 256);
        let key = peers[0].key.clone();
        peers[0].generation = u64::MAX;
        assert_eq!(
            revoke(&mut peers, &key, u64::MAX, false),
            Err(StoreError::Corrupt)
        );
    }
    fn approved_host(root: &Root) -> (Owner, Receipt) {
        let mut owner = root.host();
        let before = owner.reconcile().unwrap();
        let mut next = before.clone();
        let helper = DeviceIdentity::generate_ephemeral().unwrap();
        let receipt = Receipt {
            tuple: Tuple {
                version: 2,
                suite: 1,
                scope: 2,
                host_key: Key::new(owner.identity.public_key()),
                helper_key: Key::new(helper.public_key()),
                instance: owner.instance,
                pairing: [1; 16],
                transaction: [2; 16],
                context: [3; 32],
                remaining_ms: 120000,
                host_generation: 0,
                helper_generation: 0,
            },
            id: [4; 16],
        };
        paired(&mut next.peers, receipt.tuple.helper_key.clone(), 0);
        next.records.push(InboundRecord::Approved(receipt.clone()));
        owner
            .commit(
                before,
                next,
                Instant::now() + Duration::from_secs(3),
                "host_approval",
            )
            .unwrap();
        (owner, receipt)
    }
    #[test]
    fn remembered_authorization_requires_exact_approved_receipt_without_mutation() {
        use crate::lan::session::lease::Grant;
        let root = Root::new();
        let (mut owner, receipt) = approved_host(&root);
        let before = std::fs::read(root.0.join("inbound.json")).unwrap();
        owner.instance = [9; 16];
        let until = Instant::now() + Duration::from_secs(1);
        let expires = Instant::now() + Duration::from_secs(2);
        assert!(matches!(
            owner.execute(
                InboundCommand::Authorize(receipt.clone(), Grant::fixture(), expires),
                until
            ),
            Ok(InboundReply::Unit)
        ));
        for field in [0, 1, 2, 3] {
            let mut wrong = receipt.clone();
            match field {
                0 => wrong.id[0] ^= 1,
                1 => wrong.tuple.context[0] ^= 1,
                2 => wrong.tuple.host_generation += 1,
                _ => {
                    wrong.tuple.helper_key =
                        Key::new(DeviceIdentity::generate_ephemeral().unwrap().public_key())
                }
            }
            assert!(matches!(
                owner.execute(
                    InboundCommand::Authorize(wrong, Grant::fixture(), expires),
                    until
                ),
                Err(StoreError::Rejected)
            ));
        }
        assert_eq!(std::fs::read(root.0.join("inbound.json")).unwrap(), before);
        let before = owner.reconcile().unwrap();
        let mut next = before.clone();
        next.records[0] = InboundRecord::Prepared(receipt.clone());
        owner.commit(before, next, until, "prepared").unwrap();
        assert!(matches!(
            owner.execute(
                InboundCommand::Authorize(receipt, Grant::fixture(), expires),
                until
            ),
            Err(StoreError::Rejected)
        ));
    }
    #[test]
    fn failed_revoke_cancels_old_lease_but_invalid_generation_preserves_it() {
        use crate::lan::session::lease::Grant;
        let root = Root::new();
        let (mut owner, receipt) = approved_host(&root);
        let grant = Grant::fixture();
        let until = Instant::now() + Duration::from_secs(1);
        let expires = Instant::now() + Duration::from_secs(2);
        owner
            .execute(
                InboundCommand::Authorize(receipt.clone(), grant.clone(), expires),
                until,
            )
            .unwrap();
        let revoke = |expected| InboundCommand::Revoke {
            key: receipt.tuple.helper_key.clone(),
            expected,
            repair: false,
        };
        assert!(matches!(
            owner.execute(revoke(42), until),
            Err(StoreError::Rejected)
        ));
        assert!(grant.current());
        owner.fault = Fault {
            transition: None,
            action: Some(Box::new(|phase| {
                if phase == Phase::BeforePublish {
                    Err(StoreError::Io)
                } else {
                    Ok(())
                }
            })),
        };
        assert!(matches!(
            owner.execute(revoke(0), until),
            Err(StoreError::Io)
        ));
        assert!(!grant.current());
        owner.fault = Fault::default();
        assert!(matches!(
            owner.execute(
                InboundCommand::Authorize(receipt.clone(), grant.clone(), expires),
                until
            ),
            Err(StoreError::Rejected)
        ));
        let fresh = Grant::fixture();
        assert!(matches!(
            owner.execute(
                InboundCommand::Authorize(receipt, fresh.clone(), expires),
                until
            ),
            Ok(InboundReply::Unit)
        ));
        assert!(fresh.current());
        assert!(!grant.current());
    }
}
