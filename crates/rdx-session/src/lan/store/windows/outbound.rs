//! Viewer-role owner of saved host pairings, persisted in the protected `outbound.role` slots.
use super::super::{Outbound, OutboundCommand, OutboundReply, OutboundRequest};
use super::{
    binding, bootstrap_private, role_slots, Contention, DeviceIdentity, ExperimentalStoreChannel,
    OutboundDocument, Result, StoreError,
};
use crate::lan::activation::model::*;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot, Semaphore};

enum State {
    Ready(OutboundDocument),
    Uncertain {
        before: OutboundDocument,
        intended: OutboundDocument,
    },
    Poisoned,
}

pub(super) struct OutboundOwner {
    slots: role_slots::RoleSlots,
    pub(super) identity: DeviceIdentity,
    channel: ExperimentalStoreChannel,
    state: State,
    leases: crate::lan::session::lease::Registry,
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
        let (identity, directory) = bootstrap_private(root, channel, until)?;
        let mut slots = role_slots::RoleSlots::open_as(
            directory,
            binding(role_slots::Role::Outbound, channel, *identity.public_key()),
            until,
            contention,
        )?;
        let document = parse(&slots.snapshot()?, channel, &identity)?;
        deadline(until)?;
        Ok(Self {
            slots,
            identity,
            channel,
            state: State::Ready(document),
            leases: Default::default(),
        })
    }

    fn read_slots(&mut self, until: Instant) -> Result<OutboundDocument> {
        let snapshot = match self.slots.snapshot() {
            Ok(snapshot) => snapshot,
            // An interrupted commit left the slots uncertain; adopt only its exact outcome.
            Err(StoreError::Rejected) => {
                self.slots.reconcile(until)?;
                self.slots.snapshot()?
            }
            Err(error) => return Err(error),
        };
        parse(&snapshot, self.channel, &self.identity)
    }

    fn reconcile_until(&mut self, until: Instant) -> Result<OutboundDocument> {
        let actual = match self.read_slots(until) {
            Ok(actual) => actual,
            Err(error) => {
                self.leases.cancel_all();
                return Err(error);
            }
        };
        let explainable = match &self.state {
            State::Ready(previous) => actual == *previous,
            State::Uncertain { before, intended } => actual == *before || actual == *intended,
            State::Poisoned => false,
        };
        if !explainable {
            self.leases.cancel_all();
            self.state = State::Poisoned;
            return Err(StoreError::Corrupt);
        }
        self.state = State::Ready(actual.clone());
        Ok(actual)
    }

    fn commit(
        &mut self,
        before: OutboundDocument,
        mut next: OutboundDocument,
        until: Instant,
        _point: &'static str,
    ) -> Result<()> {
        next.revision = before.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        next.validate(self.channel, self.identity.public_key())?;
        let bytes = serde_json::to_vec(&next).map_err(|_| StoreError::Corrupt)?;
        deadline(until)?;
        self.state = State::Uncertain {
            before,
            intended: next.clone(),
        };
        self.slots.commit(&bytes, until)?;
        self.state = State::Ready(next);
        deadline(until)
    }

    outbound_execute!();
}

fn parse(
    snapshot: &role_slots::Snapshot,
    channel: ExperimentalStoreChannel,
    identity: &DeviceIdentity,
) -> Result<OutboundDocument> {
    let document: OutboundDocument =
        serde_json::from_slice(&snapshot.bytes).map_err(|_| StoreError::Corrupt)?;
    document.validate(channel, identity.public_key())?;
    if document.revision != snapshot.revision {
        return Err(StoreError::Corrupt);
    }
    Ok(document)
}

pub(in crate::lan::store) async fn open_outbound(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: tokio::time::Instant,
    contention: Contention,
) -> Result<(DeviceIdentity, Outbound)> {
    static OWNERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let permit = OWNERS
        .get_or_init(|| Arc::new(Semaphore::new(4)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| StoreError::Busy)?;
    let (send, mut receive) = mpsc::channel::<OutboundRequest>(8);
    let (ready, opened) = oneshot::channel();
    std::thread::Builder::new()
        .name("rdx-lan-outbound".into())
        .spawn(move || {
            let _permit = permit;
            let opened = OutboundOwner::open(&root, channel, until.into_std(), contention);
            let mut owner = match opened {
                Ok(owner) => owner,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(Ok(owner.identity.clone())).is_err() {
                return;
            }
            while let Some(request) = receive.blocking_recv() {
                if request.response.is_closed() {
                    continue;
                }
                let result = owner.execute(request.operation, request.until);
                let _ = request.response.send(result);
            }
        })
        .map_err(|_| StoreError::Io)?;
    let identity = tokio::time::timeout_at(until, opened)
        .await
        .map_err(|_| StoreError::Timeout)?
        .map_err(|_| StoreError::Io)??;
    Ok((identity, Outbound(send)))
}

fn deadline(until: Instant) -> Result<()> {
    if Instant::now() >= until {
        Err(StoreError::Timeout)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        handle, inbound::Owner as InboundOwner, read_snapshot, Directory, ProtectedTestRoot,
    };
    use super::*;
    use std::{ptr::null_mut, time::Duration};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            GetAce, GetSecurityDescriptorControl, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION,
            INHERITED_ACE, SE_DACL_PROTECTED,
        },
    };

    const CHANNEL: ExperimentalStoreChannel = ExperimentalStoreChannel::Development;

    fn until() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn helper(root: &ProtectedTestRoot) -> Result<OutboundOwner> {
        OutboundOwner::open(&root.root(), CHANNEL, until(), Contention::Waits)
    }

    fn host_key() -> Key {
        Key::new(DeviceIdentity::generate_ephemeral().unwrap().public_key())
    }

    fn revoke(owner: &mut OutboundOwner, key: &Key) -> Result<OutboundReply> {
        owner.execute(
            OutboundCommand::Revoke {
                key: key.clone(),
                expected: 0,
                repair: false,
            },
            until(),
        )
    }

    #[test]
    fn first_open_bootstraps_and_reopen_keeps_identity_and_saved_state() {
        let root = ProtectedTestRoot::new();
        let mut owner = helper(&root).unwrap();
        let identity = *owner.identity.public_key();
        let key = host_key();
        assert!(matches!(
            revoke(&mut owner, &key),
            Ok(OutboundReply::Revoked(1, None))
        ));
        drop(owner);

        let mut reopened = helper(&root).unwrap();
        assert_eq!(reopened.identity.public_key(), &identity);
        let document = reopened.reconcile_until(until()).unwrap();
        assert_eq!(document.revision, 2);
        assert_eq!(document.peers.len(), 1);
        assert_eq!(document.peers[0].key, key);
        assert_eq!(document.peers[0].state, PeerState::Revoked);
        assert!(matches!(
            reopened.execute(OutboundCommand::Saved, until()),
            Ok(OutboundReply::Saved(saved)) if saved.is_empty()
        ));
    }

    #[test]
    fn snapshot_reads_published_state_while_the_owner_runs_without_creating_a_store() {
        let root = ProtectedTestRoot::new();
        assert!(read_snapshot(&root.root(), CHANNEL).unwrap().is_none());
        assert!(read_snapshot(&root.root().join("absent"), CHANNEL)
            .unwrap()
            .is_none());
        assert_eq!(std::fs::read_dir(root.root()).unwrap().count(), 0);

        let mut owner = helper(&root).unwrap();
        let key = host_key();
        revoke(&mut owner, &key).unwrap();
        let snapshot = read_snapshot(&root.root(), CHANNEL).unwrap().unwrap();
        assert_eq!(snapshot.outbound_peers.len(), 1);
        assert_eq!(snapshot.outbound_peers[0].key, key);
        assert!(snapshot.outbound_records.is_empty());
        assert!(snapshot.inbound_peers.is_empty());
        // Reading never takes the owner lock, so the owner keeps committing afterwards.
        revoke(&mut owner, &host_key()).unwrap();
        let snapshot = read_snapshot(&root.root(), CHANNEL).unwrap().unwrap();
        assert_eq!(snapshot.outbound_peers.len(), 2);
        assert!(matches!(
            read_snapshot(&root.root(), ExperimentalStoreChannel::Release),
            Err(StoreError::Corrupt)
        ));
    }

    #[test]
    fn snapshot_never_fails_while_the_owner_commits_concurrently() {
        let root = ProtectedTestRoot::new();
        let mut owner = helper(&root).unwrap();
        let path = root.root();
        let reader = std::thread::spawn(move || {
            let mut observed = 0;
            for _ in 0..200 {
                let snapshot = read_snapshot(&path, CHANNEL).unwrap().unwrap();
                observed = observed.max(snapshot.outbound_peers.len());
            }
            observed
        });
        for _ in 0..40 {
            revoke(&mut owner, &host_key()).unwrap();
        }
        assert!(reader.join().unwrap() <= 40);
        let snapshot = read_snapshot(&root.root(), CHANNEL).unwrap().unwrap();
        assert_eq!(snapshot.outbound_peers.len(), 40);
    }

    #[test]
    fn host_and_viewer_roles_share_one_identity_in_either_open_order() {
        for viewer_first in [false, true] {
            let root = ProtectedTestRoot::new();
            let (viewer, host) = if viewer_first {
                let viewer = helper(&root).unwrap();
                (
                    viewer,
                    InboundOwner::open(&root.root(), CHANNEL, until()).unwrap(),
                )
            } else {
                let host = InboundOwner::open(&root.root(), CHANNEL, until()).unwrap();
                (helper(&root).unwrap(), host)
            };
            assert_eq!(viewer.identity.public_key(), host.identity.public_key());
            assert!(read_snapshot(&root.root(), CHANNEL).unwrap().is_some());
            drop((viewer, host));
        }
    }

    #[test]
    fn a_second_viewer_waits_for_the_owner_lock_until_its_deadline() {
        let root = ProtectedTestRoot::new();
        let owner = helper(&root).unwrap();
        assert!(matches!(
            OutboundOwner::open(
                &root.root(),
                CHANNEL,
                Instant::now() + Duration::from_millis(50),
                Contention::Waits,
            ),
            Err(StoreError::Timeout)
        ));
        drop(owner);
        helper(&root).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_owner_serves_requests_and_releases_the_lock_when_dropped() {
        let root = ProtectedTestRoot::new();
        let (identity, outbound) = open_outbound(
            root.root(),
            CHANNEL,
            tokio::time::Instant::now() + Duration::from_secs(5),
            Contention::Waits,
        )
        .await
        .unwrap();
        let reply = outbound
            .weak()
            .request(
                OutboundCommand::Pending,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await;
        assert!(matches!(reply, Ok(OutboundReply::Pending(pending)) if pending.is_empty()));
        drop(outbound);
        let reopened =
            OutboundOwner::open(&root.root(), CHANNEL, until(), Contention::Waits).unwrap();
        assert_eq!(reopened.identity.public_key(), identity.public_key());
    }

    #[test]
    fn saved_pairings_file_has_a_protected_owner_only_descriptor() {
        let root = ProtectedTestRoot::new();
        let _owner = helper(&root).unwrap();
        let directory = Directory::open(&root.root()).unwrap();
        let file = directory.file("outbound.role").unwrap().unwrap();
        let mut acl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        assert_eq!(
            unsafe {
                GetSecurityInfo(
                    handle(&file),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    &mut acl,
                    null_mut(),
                    &mut descriptor,
                )
            },
            0
        );
        let mut control = 0;
        let mut revision = 0;
        assert_ne!(
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) },
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0, "DACL must not inherit");
        for index in 0..unsafe { (*acl).AceCount } as u32 {
            let mut ace = null_mut();
            assert_ne!(unsafe { GetAce(acl, index, &mut ace) }, 0);
            let header = unsafe { &*(ace as *const ACE_HEADER) };
            assert_eq!(header.AceFlags as u32 & INHERITED_ACE, 0);
        }
        unsafe { LocalFree(descriptor) };
        // Ownership and the grant list are enforced by every open; this verifies they pass.
        super::super::protected_acl(&file, &directory.sid).unwrap();
    }

    #[test]
    fn hard_link_or_alternate_stream_on_saved_pairings_fails_closed() {
        let root = ProtectedTestRoot::new();
        drop(helper(&root).unwrap());
        let role = root.root().join("outbound.role");
        let link = root.root().parent().unwrap().join("outbound-link");
        std::fs::hard_link(&role, &link).unwrap();
        assert!(matches!(helper(&root), Err(StoreError::UnsafePath)));
        assert!(matches!(
            read_snapshot(&root.root(), CHANNEL),
            Err(StoreError::UnsafePath)
        ));
        std::fs::remove_file(&link).unwrap();
        drop(helper(&root).unwrap());

        std::fs::write(format!("{}:extra", role.display()), b"x").unwrap();
        assert!(matches!(helper(&root), Err(StoreError::UnsafePath)));
        assert!(matches!(
            read_snapshot(&root.root(), CHANNEL),
            Err(StoreError::UnsafePath)
        ));
    }
}
