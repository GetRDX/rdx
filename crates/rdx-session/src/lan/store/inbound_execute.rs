macro_rules! inbound_execute {
    () => {
        pub(super) fn execute(
            &mut self,
            operation: InboundCommand,
            until: Instant,
        ) -> Result<InboundReply> {
            deadline(until)?;
            if matches!(operation, InboundCommand::Charge) {
                let charged = self.charge(until);
                // A start the daily budget refused leaves the open code with none: it is said
                // to be used up, so that nothing opens another code by itself.
                if charged == Err(StoreError::Exhausted) {
                    if let Some((window, _)) = &self.invitation {
                        window.spend_budget();
                    }
                }
                charged?;
                return Ok(InboundReply::Unit);
            }
            if matches!(operation, InboundCommand::CheckpointRuntime) {
                self.flush_runtime(until)?;
                return Ok(InboundReply::Unit);
            }
            if matches!(operation, InboundCommand::CloseInvitation) {
                if let Some((previous, _)) = self.invitation.take() {
                    *previous.0.state.lock().map_err(|_| StoreError::Busy)? =
                        crate::lan::WindowState::Consumed;
                }
                return Ok(InboundReply::Unit);
            }
            let before = match self.reconcile_until(until) {
                Ok(before) => before,
                Err(error) => {
                    self.leases.cancel_all();
                    return Err(error);
                }
            };
            let mut next = before.clone();
            let reply = match operation {
                InboundCommand::Charge | InboundCommand::CheckpointRuntime => unreachable!(),
                InboundCommand::Invitation(window, grant) => {
                    if window.0.instance != self.instance {
                        return Err(StoreError::Rejected);
                    }
                    if let Some(g) = &grant {
                        generation_for_pair(&before.peers, &g.key, Some(g))?;
                    }
                    if let Some((previous, _)) = &self.invitation {
                        *previous.0.state.lock().map_err(|_| StoreError::Busy)? =
                            crate::lan::WindowState::Consumed;
                    }
                    self.invitation = Some((window, grant));
                    return Ok(InboundReply::Unit);
                }
                InboundCommand::CloseInvitation => unreachable!(),
                InboundCommand::Enrollment(key) => {
                    let (window, grant) = self.invitation.as_ref().ok_or(StoreError::Rejected)?;
                    window.remaining_ms().map_err(|_| StoreError::Rejected)?;
                    if before.records.iter().filter(|r| !r.approved()).count() >= 32 {
                        return Err(StoreError::Busy);
                    }
                    let generation = generation_for_pair(&before.peers, &key, grant.as_ref())?;
                    return Ok(InboundReply::Enrollment {
                        window: window.clone(),
                        generation,
                    });
                }
                InboundCommand::Prepare(proof) => {
                    let (tuple, attempt) = proof.into_parts();
                    tuple.validate()?;
                    let (window, grant) = self.invitation.as_ref().ok_or(StoreError::Rejected)?;
                    if tuple.host_key.0 != self.identity.public_key()
                        || tuple.instance != self.instance
                        || tuple.pairing != window.0.pairing
                        || !std::sync::Arc::ptr_eq(&attempt.window.0, &window.0)
                        || tuple.host_generation
                            != generation_for_pair(&before.peers, &tuple.helper_key, grant.as_ref())?
                    {
                        return Err(StoreError::Rejected);
                    }
                    if next.records.len() >= 256
                        || next.records.iter().filter(|r| !r.approved()).count() >= 32
                    {
                        return Err(StoreError::Busy);
                    }
                    // The viewer chose the transaction id. One that another viewer's record holds
                    // is a refused pairing, which leaves the code open and what is saved unchanged,
                    // never a document the store would refuse to hold as a local failure.
                    if next.records.iter().any(|r| {
                        r.receipt().tuple.transaction == tuple.transaction
                            && r.receipt().tuple.helper_key != tuple.helper_key
                    }) {
                        return Err(StoreError::Rejected);
                    }
                    // Consuming memory before publication is conservative when publication is uncertain.
                    attempt.finalize().map_err(|_| StoreError::Rejected)?;
                    // A fresh code supersedes every older record and session of this viewer.
                    if next.peers.iter().any(|p| p.key == tuple.helper_key) {
                        self.leases.revoke(&tuple.helper_key, true);
                        next.records
                            .retain(|r| r.receipt().tuple.helper_key != tuple.helper_key);
                    }
                    let receipt = Receipt {
                        tuple,
                        id: random_id()?,
                    };
                    paired(
                        &mut next.peers,
                        receipt.tuple.helper_key.clone(),
                        receipt.tuple.host_generation,
                    );
                    next.records.push(InboundRecord::Prepared(receipt.clone()));
                    let expires = window.0.expires.into_std();
                    self.prepared_deadlines
                        .insert(receipt.tuple.transaction, expires);
                    self.commit(before, next, std::cmp::min(until, expires), "prepared")?;
                    return Ok(InboundReply::Receipt(receipt));
                }
                InboundCommand::Resume {
                    tuple,
                    receipt,
                    actual_key,
                    activate,
                } => {
                    tuple.validate_peer()?;
                    if tuple.helper_key != actual_key {
                        return Err(StoreError::Rejected);
                    }
                    current(&before.peers, &actual_key, tuple.host_generation)?;
                    let record = next
                        .records
                        .iter_mut()
                        .find(|r| r.receipt().tuple == tuple)
                        .ok_or(StoreError::Rejected)?;
                    if receipt.as_ref().is_some_and(|r| r != record.receipt())
                        || (activate && receipt.is_none())
                    {
                        return Err(StoreError::Rejected);
                    }
                    let prepared_expiry = if !record.approved() {
                        let expires = self
                            .prepared_deadlines
                            .get(&tuple.transaction)
                            .ok_or(StoreError::Rejected)?;
                        if tuple.instance != self.instance || Instant::now() >= *expires {
                            return Err(StoreError::Rejected);
                        }
                        Some(*expires)
                    } else {
                        None
                    };
                    let result = record.receipt().clone();
                    if activate && !record.approved() {
                        *record = InboundRecord::Approved(result.clone());
                        let expires = *self
                            .prepared_deadlines
                            .get(&tuple.transaction)
                            .ok_or(StoreError::Rejected)?;
                        self.commit(before, next, std::cmp::min(until, expires), "host_approval")?;
                    }
                    return Ok(InboundReply::Resumed {
                        receipt: result,
                        expires: prepared_expiry.map(tokio::time::Instant::from_std),
                    });
                }
                InboundCommand::Authorize(receipt, grant, expires) => {
                    receipt.tuple.validate_peer()?;
                    if receipt.tuple.host_key.0 != self.identity.public_key() {
                        return Err(StoreError::Rejected);
                    }
                    current(
                        &before.peers,
                        &receipt.tuple.helper_key,
                        receipt.tuple.host_generation,
                    )?;
                    if !before
                        .records
                        .iter()
                        .any(|r| matches!(r, InboundRecord::Approved(actual) if actual == &receipt))
                    {
                        return Err(StoreError::Rejected);
                    }
                    self.leases.authorize(&receipt, &grant, expires)?;
                    return Ok(InboundReply::Unit);
                }
                InboundCommand::CheckPeer(key, generation) => {
                    current(&before.peers, &key, generation)?;
                    if !before.records.iter().any(|r| {
                        r.approved()
                            && r.receipt().tuple.helper_key == key
                            && r.receipt().tuple.host_generation == generation
                    }) {
                        return Err(StoreError::Rejected);
                    }
                    return Ok(InboundReply::Unit);
                }
                InboundCommand::Revoke {
                    key,
                    expected,
                    repair,
                } => {
                    let (generation, grant) = revoke(&mut next.peers, &key, expected, repair)?;
                    self.leases.revoke(&key, true);
                    next.records.retain(|r| r.receipt().tuple.helper_key != key);
                    InboundReply::Revoked(generation, grant)
                }
                InboundCommand::ResetStarts => {
                    // Nothing counted, nothing to forgive: the store is not written.
                    if before.debits.is_empty() {
                        return Ok(InboundReply::Unit);
                    }
                    next = before.starts_reset(self.runtime()?)?;
                    InboundReply::Unit
                }
            };
            self.commit(before, next, until, "local")?;
            Ok(reply)
        }
    };
}
