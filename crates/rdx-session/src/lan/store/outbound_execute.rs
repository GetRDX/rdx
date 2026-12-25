macro_rules! outbound_execute {
    () => {
        pub(super) fn execute(
            &mut self,
            operation: OutboundCommand,
            until: Instant,
        ) -> Result<OutboundReply> {
            deadline(until)?;
            let before = match self.reconcile_until(until) {
                Ok(before) => before,
                Err(error) => {
                    self.leases.cancel_all();
                    return Err(error);
                }
            };
            let mut next = before.clone();
            let (reply, point) = match operation {
                OutboundCommand::Generation(key) => {
                    let grant = repair_grant(&before.peers, &key);
                    if before
                        .records
                        .iter()
                        .filter(|r| !matches!(r.state, OutboundState::Approved(_)))
                        .count()
                        >= 32
                    {
                        return Err(StoreError::Busy);
                    }
                    return Ok(OutboundReply::Generation(generation_for_pair(
                        &before.peers,
                        &key,
                        grant.as_ref(),
                    )?));
                }
                OutboundCommand::Intent(proof, route) => {
                    let tuple = proof.into_tuple();
                    tuple.validate()?;
                    if tuple.helper_key.0 != self.identity.public_key() {
                        return Err(StoreError::Rejected);
                    }
                    let grant = repair_grant(&before.peers, &tuple.host_key);
                    if tuple.helper_generation
                        != generation_for_pair(&before.peers, &tuple.host_key, grant.as_ref())?
                        || next
                            .records
                            .iter()
                            .filter(|r| !matches!(r.state, OutboundState::Approved(_)))
                            .count()
                            >= 32
                    {
                        return Err(StoreError::Rejected);
                    }
                    // A fresh code supersedes every older record and session for this host.
                    if next.peers.iter().any(|p| p.key == tuple.host_key) {
                        self.leases.revoke(&tuple.host_key, false);
                        next.records
                            .retain(|r| r.state.tuple().host_key != tuple.host_key);
                    }
                    paired(
                        &mut next.peers,
                        tuple.host_key.clone(),
                        tuple.helper_generation,
                    );
                    let record = OutboundRecord {
                        handle: PendingHandle(tuple.transaction),
                        route,
                        state: OutboundState::Intent(tuple),
                    };
                    next.records.push(record.clone());
                    (OutboundReply::Record(record), "intent")
                }
                OutboundCommand::Receipt { handle, verified } => {
                    let receipt = verified.into_receipt();
                    let record = next
                        .records
                        .iter_mut()
                        .find(|r| r.handle == handle)
                        .ok_or(StoreError::Rejected)?;
                    current(
                        &before.peers,
                        &receipt.tuple.host_key,
                        receipt.tuple.helper_generation,
                    )?;
                    if record.state.tuple() != &receipt.tuple
                        || record.state.receipt().is_some_and(|r| r != &receipt)
                    {
                        return Err(StoreError::Rejected);
                    }
                    if matches!(record.state, OutboundState::Intent(_)) {
                        record.state = OutboundState::Receipt(receipt);
                    }
                    (OutboundReply::Record(record.clone()), "receipt")
                }
                OutboundCommand::Approve { handle, verified } => {
                    let receipt = verified.into_receipt();
                    let record = next
                        .records
                        .iter_mut()
                        .find(|r| r.handle == handle)
                        .ok_or(StoreError::Rejected)?;
                    current(
                        &before.peers,
                        &receipt.tuple.host_key,
                        receipt.tuple.helper_generation,
                    )?;
                    if record.state.receipt() != Some(&receipt) {
                        return Err(StoreError::Rejected);
                    }
                    record.state = OutboundState::Approved(receipt);
                    (OutboundReply::Record(record.clone()), "helper_approval")
                }
                OutboundCommand::Pending => {
                    return Ok(OutboundReply::Pending(
                        before
                            .records
                            .iter()
                            .filter(|r| !matches!(r.state, OutboundState::Approved(_)))
                            .map(|r| r.pending_pairing())
                            .collect(),
                    ))
                }
                OutboundCommand::Route {
                    handle,
                    receipt,
                    route,
                } => {
                    current(
                        &before.peers,
                        &receipt.tuple.host_key,
                        receipt.tuple.helper_generation,
                    )?;
                    let record = next
                        .records
                        .iter_mut()
                        .find(|record| record.handle == handle)
                        .ok_or(StoreError::Rejected)?;
                    if !matches!(&record.state, OutboundState::Approved(actual) if *actual == receipt) {
                        return Err(StoreError::Rejected);
                    }
                    if record.route == route {
                        return Ok(OutboundReply::Unit);
                    }
                    record.route = route;
                    (OutboundReply::Unit, "verified_route")
                }
                OutboundCommand::Saved => {
                    return Ok(OutboundReply::Saved(
                        before
                            .records
                            .iter()
                            .map(|r| SavedPairing {
                                pairing: r.pending_pairing(),
                                state: match r.state {
                                    OutboundState::Intent(_) => SavedPairingState::Intent,
                                    OutboundState::Receipt(_) => SavedPairingState::Receipt,
                                    OutboundState::Approved(_) => SavedPairingState::Approved,
                                },
                            })
                            .collect(),
                    ))
                }
                OutboundCommand::Get(handle) => {
                    return Ok(OutboundReply::Record(
                        before
                            .records
                            .iter()
                            .find(|r| r.handle == handle)
                            .ok_or(StoreError::Rejected)?
                            .clone(),
                    ))
                }
                OutboundCommand::Authorize(ref receipt, _, _) | OutboundCommand::Current(ref receipt) => {
                    current(
                        &before.peers,
                        &receipt.tuple.host_key,
                        receipt.tuple.helper_generation,
                    )?;
                    if !before
                        .records
                        .iter()
                        .any(|r| matches!(&r.state,OutboundState::Approved(actual) if actual==receipt))
                    {
                        return Err(StoreError::Rejected);
                    }
                    if let OutboundCommand::Authorize(ref receipt, ref grant, expires) = operation {
                        self.leases.authorize(receipt, grant, expires)?;
                    }
                    return Ok(OutboundReply::Unit);
                }
                OutboundCommand::Revoke {
                    key,
                    expected,
                    repair,
                } => {
                    let (generation, grant) = revoke(&mut next.peers, &key, expected, repair)?;
                    self.leases.revoke(&key, false);
                    next.records.retain(|r| r.state.tuple().host_key != key);
                    (OutboundReply::Revoked(generation, grant), "local")
                }
                OutboundCommand::Cancel(handle) => {
                    let record = before
                        .records
                        .iter()
                        .find(|r| r.handle == handle)
                        .ok_or(StoreError::Rejected)?;
                    if matches!(record.state, OutboundState::Approved(_)) {
                        return Err(StoreError::Rejected);
                    }
                    revoke(
                        &mut next.peers,
                        &record.state.tuple().host_key,
                        record.state.tuple().helper_generation,
                        false,
                    )?;
                    next.records.retain(|r| r.handle != handle);
                    (OutboundReply::Unit, "local")
                }
            };
            if next != before {
                self.commit(before, next, until, point)?;
            }
            Ok(reply)
        }
    };
}
