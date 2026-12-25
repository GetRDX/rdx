use super::super::{
    random_id, Budget, DebitRequest, FinishGuard, InboundCommand, InboundReply, OwnerLifecycle,
    OwnerView, RUNTIME_FLUSH_TIMEOUT,
};
use super::{
    binding, bootstrap_private, role_slots, DeviceIdentity, ExperimentalStoreChannel, Inbound,
    Result, StoreError,
};
use crate::lan::activation::model::*;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot, Semaphore};

enum State {
    Ready(Inbound),
    Uncertain { before: Inbound, intended: Inbound },
    Poisoned,
}

pub(super) struct Owner {
    slots: role_slots::RoleSlots,
    pub(super) identity: DeviceIdentity,
    pub(super) instance: [u8; 16],
    channel: ExperimentalStoreChannel,
    baseline_runtime: u64,
    baseline_clock: Instant,
    state: State,
    leases: crate::lan::session::lease::Registry,
    invitation: Option<(crate::lan::PairingWindow, Option<RepairGrant>)>,
    prepared_deadlines: HashMap<[u8; 16], Instant>,
}

impl Owner {
    pub(super) fn open(
        root: &Path,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<Self> {
        let (identity, directory) = bootstrap_private(root, channel, until)?;
        let mut slots = role_slots::RoleSlots::open(
            directory,
            binding(role_slots::Role::Inbound, channel, *identity.public_key()),
            until,
        )?;
        let snapshot = slots.snapshot()?;
        let inbound: Inbound =
            serde_json::from_slice(&snapshot.bytes).map_err(|_| StoreError::Corrupt)?;
        inbound.validate(channel, identity.public_key())?;
        if inbound.revision != snapshot.revision || Instant::now() >= until {
            return Err(StoreError::Corrupt);
        }
        Ok(Self {
            slots,
            identity,
            instance: random_id()?,
            channel,
            baseline_runtime: inbound.runtime_seconds,
            baseline_clock: Instant::now(),
            state: State::Ready(inbound),
            leases: Default::default(),
            invitation: None,
            prepared_deadlines: Default::default(),
        })
    }

    /// What [`OwnerView`] holds for the state this owner is in.
    fn known(&self) -> Option<super::super::Known> {
        let invitation = self.invitation.as_ref().map(|(window, _)| window);
        match &self.state {
            State::Ready(document) => Some(super::super::known([document], invitation)),
            State::Uncertain { before, intended } => {
                Some(super::super::known([before, intended], invitation))
            }
            State::Poisoned => None,
        }
    }

    fn runtime(&self) -> Result<u64> {
        self.baseline_runtime
            .checked_add(self.baseline_clock.elapsed().as_secs())
            .ok_or(StoreError::Corrupt)
    }

    fn read_slots(&mut self, until: Instant) -> Result<Inbound> {
        let snapshot = match self.slots.snapshot() {
            Ok(snapshot) => snapshot,
            // The slots are not ready: an interrupted commit left them uncertain, which
            // reconciling settles, or they stopped being what this store left. The slots say
            // "rejected" of the second as well, and to a command that is the answer that a
            // peer is not paired, which a host passes on to a viewer. A store that reads
            // nothing knows that of nobody: it is corrupt, as the other stores say.
            Err(StoreError::Rejected) => {
                match self.slots.reconcile(until) {
                    Err(StoreError::Rejected) => return Err(StoreError::Corrupt),
                    settled => settled?,
                };
                self.slots.snapshot()?
            }
            Err(error) => return Err(error),
        };
        let inbound: Inbound =
            serde_json::from_slice(&snapshot.bytes).map_err(|_| StoreError::Corrupt)?;
        inbound.validate(self.channel, self.identity.public_key())?;
        if inbound.revision != snapshot.revision {
            return Err(StoreError::Corrupt);
        }
        Ok(inbound)
    }

    fn reconcile_until(&mut self, until: Instant) -> Result<Inbound> {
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
        if !explainable || actual.runtime_seconds > self.runtime()? {
            self.leases.cancel_all();
            self.state = State::Poisoned;
            return Err(StoreError::Corrupt);
        }
        self.prepared_deadlines.retain(|txn, _| {
            actual
                .records
                .iter()
                .any(|r| !r.approved() && r.receipt().tuple.transaction == *txn)
        });
        self.state = State::Ready(actual.clone());
        Ok(actual)
    }

    #[cfg(test)]
    pub(super) fn reconcile(&mut self) -> Result<Inbound> {
        self.reconcile_until(Instant::now() + std::time::Duration::from_secs(5))
    }

    fn commit(
        &mut self,
        before: Inbound,
        mut next: Inbound,
        until: Instant,
        _point: &'static str,
    ) -> Result<()> {
        next.revision = before.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        next.validate(self.channel, self.identity.public_key())?;
        let bytes = serde_json::to_vec(&next).map_err(|_| StoreError::Corrupt)?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        self.state = State::Uncertain {
            before,
            intended: next.clone(),
        };
        self.slots.commit(&bytes, until)?;
        self.state = State::Ready(next);
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        Ok(())
    }

    fn flush_runtime(&mut self, until: Instant) -> Result<()> {
        deadline(until)?;
        let runtime = self.runtime()?;
        match &self.state {
            State::Ready(document)
                if document.debits.is_empty() || runtime <= document.runtime_seconds =>
            {
                return Ok(());
            }
            State::Poisoned => return Ok(()),
            _ => {}
        }
        let current = self.reconcile_until(until)?;
        if let Some(next) = current.advanced_runtime(runtime)? {
            self.commit(current, next, until, "local")?;
        }
        Ok(())
    }

    fn charge(&mut self, until: Instant) -> Result<()> {
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        let before = self.reconcile_until(until)?;
        let runtime = self.runtime()?;
        match before.charged(runtime, random_id()?) {
            Ok(next) => self.commit(before, next, until, "local"),
            Err(StoreError::Exhausted) => {
                if let Some(advanced) = before.advanced_runtime(runtime)? {
                    let _ = self.commit(before, advanced, until, "local");
                }
                Err(StoreError::Exhausted)
            }
            Err(error) => Err(error),
        }
    }

    inbound_execute!();
}

pub(in crate::lan::store) async fn open(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: tokio::time::Instant,
) -> Result<(DeviceIdentity, [u8; 16], Budget)> {
    static OWNERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let permit = OWNERS
        .get_or_init(|| Arc::new(Semaphore::new(4)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| StoreError::Busy)?;
    let (send, mut receive) = mpsc::channel::<DebitRequest>(8);
    let (ready, opened) = oneshot::channel();
    let view = OwnerView::default();
    let known = view.clone();
    let lifecycle = OwnerLifecycle::new();
    let thread_lifecycle = lifecycle.clone();
    std::thread::Builder::new()
        .name("rdx-lan-store".into())
        .spawn(move || {
            let _finish = FinishGuard(thread_lifecycle.clone());
            let _permit = permit;
            let mut owner = match Owner::open(&root, channel, until.into_std()) {
                Ok(owner) => owner,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            known.set(owner.known());
            if ready
                .send(Ok((owner.identity.clone(), owner.instance)))
                .is_err()
            {
                return;
            }
            while let Some(request) = receive.blocking_recv() {
                if request.response.is_closed() {
                    continue;
                }
                thread_lifecycle.set_executing();
                let (command, began) = (request.operation.name(), Instant::now());
                let result = owner.execute(request.operation, request.until);
                super::super::note_if_slow(command, request.asked, began);
                // Before the answer, which may hand the peer a receipt it goes on to prove.
                known.set(owner.known());
                let _ = request.response.send(result);
                thread_lifecycle.set_idle();
            }
            if thread_lifecycle.begin_flush() {
                let _ = owner.flush_runtime(Instant::now() + RUNTIME_FLUSH_TIMEOUT);
            }
        })
        .map_err(|_| StoreError::Io)?;
    let (identity, instance) = tokio::time::timeout_at(until, opened)
        .await
        .map_err(|_| StoreError::Timeout)?
        .map_err(|_| StoreError::Io)??;
    Ok((
        identity,
        instance,
        Budget::from_owner(send, lifecycle, view),
    ))
}

fn deadline(until: Instant) -> Result<()> {
    if Instant::now() >= until {
        Err(StoreError::Timeout)
    } else {
        Ok(())
    }
}
