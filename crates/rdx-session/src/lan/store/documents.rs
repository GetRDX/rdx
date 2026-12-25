use super::{DeviceIdentity, ExperimentalStoreChannel, Result, StoreError};
use crate::lan::activation::model::{
    current, validate_peers, InboundRecord, OutboundRecord, OutboundState, Peer,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

#[cfg(all(feature = "host", not(target_os = "ios")))]
const PERIOD: u64 = 86_400;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IdentityDocument {
    pub(super) schema: u8,
    pub(super) channel: ExperimentalStoreChannel,
    pub(super) public_key: Vec<u8>,
    pub(super) pkcs8: Vec<u8>,
}

impl Drop for IdentityDocument {
    fn drop(&mut self) {
        self.pkcs8.zeroize();
    }
}

impl IdentityDocument {
    pub(super) fn identity(&self, channel: ExperimentalStoreChannel) -> Result<DeviceIdentity> {
        if self.schema != 1 || self.channel != channel || self.pkcs8.len() > 256 {
            return Err(StoreError::Corrupt);
        }
        let identity = DeviceIdentity::from_pkcs8(&self.pkcs8).map_err(|_| StoreError::Corrupt)?;
        if self.public_key != identity.public_key() {
            return Err(StoreError::Corrupt);
        }
        Ok(identity)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Debit {
    pub(super) operation: [u8; 16],
    pub(super) at_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inbound {
    pub(super) schema: u8,
    pub(super) channel: ExperimentalStoreChannel,
    pub(super) public_key: Vec<u8>,
    pub(super) runtime_seconds: u64,
    pub(super) revision: u64,
    pub(super) debits: Vec<Debit>,
    pub(super) latest_operation: Option<[u8; 16]>,
    pub(super) peers: Vec<Peer>,
    pub(super) records: Vec<InboundRecord>,
}

impl Inbound {
    pub(super) fn empty(channel: ExperimentalStoreChannel, key: &[u8]) -> Self {
        Self {
            schema: 2,
            channel,
            public_key: key.to_vec(),
            runtime_seconds: 0,
            revision: 0,
            debits: Vec::new(),
            latest_operation: None,
            peers: Vec::new(),
            records: Vec::new(),
        }
    }

    pub(super) fn validate(&self, channel: ExperimentalStoreChannel, key: &[u8]) -> Result<()> {
        if self.schema != 2
            || self.channel != channel
            || self.public_key != key
            || self.debits.len() > 100
            || self.revision < self.debits.len() as u64
            || self.latest_operation != self.debits.last().map(|debit| debit.operation)
            || self
                .debits
                .iter()
                .any(|debit| debit.at_seconds > self.runtime_seconds)
            || self
                .debits
                .windows(2)
                .any(|pair| pair[0].at_seconds > pair[1].at_seconds)
            || self.debits.iter().enumerate().any(|(index, debit)| {
                self.debits[..index]
                    .iter()
                    .any(|old| old.operation == debit.operation)
            })
        {
            return Err(StoreError::Corrupt);
        }
        validate_peers(&self.peers)?;
        if self.records.len() > 256 || self.records.iter().filter(|r| !r.approved()).count() > 32 {
            return Err(StoreError::Corrupt);
        }
        for (i, record) in self.records.iter().enumerate() {
            let tuple = &record.receipt().tuple;
            tuple.validate()?;
            if tuple.host_key.0 != key
                || self.records[..i].iter().any(|old| {
                    old.receipt().tuple.transaction == tuple.transaction
                        || old.receipt().tuple.helper_key == tuple.helper_key
                })
            {
                return Err(StoreError::Corrupt);
            }
            current(&self.peers, &tuple.helper_key, tuple.host_generation)
                .map_err(|_| StoreError::Corrupt)?;
        }
        Ok(())
    }

    #[cfg(all(feature = "host", not(target_os = "ios")))]
    pub(super) fn charged(&self, runtime_seconds: u64, operation: [u8; 16]) -> Result<Self> {
        if runtime_seconds < self.runtime_seconds {
            return Err(StoreError::Corrupt);
        }
        let mut next = self.clone();
        next.debits
            .retain(|debit| runtime_seconds - debit.at_seconds < PERIOD);
        if next.debits.len() == 100 {
            return Err(StoreError::Exhausted);
        }
        next.revision = next.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        next.runtime_seconds = runtime_seconds;
        next.debits.push(Debit {
            operation,
            at_seconds: runtime_seconds,
        });
        next.latest_operation = Some(operation);
        Ok(next)
    }

    /// The same document with no start counted: the owner's own reset of the daily budget.
    /// The host's running time goes on from `runtime_seconds`, which must not go back. The
    /// revision is the commit's to raise.
    #[cfg(all(feature = "host-config", not(target_os = "ios")))]
    pub(super) fn starts_reset(&self, runtime_seconds: u64) -> Result<Self> {
        if runtime_seconds < self.runtime_seconds {
            return Err(StoreError::Corrupt);
        }
        let mut next = self.clone();
        next.runtime_seconds = runtime_seconds;
        next.debits.clear();
        next.latest_operation = None;
        Ok(next)
    }

    /// Advances persisted host runtime while debits exist and prunes debits that have aged
    /// past the 24-hour window. Returns `Ok(None)` when there are no debits or runtime has
    /// not advanced. The revision is the commit's to raise.
    #[cfg(all(feature = "host", not(target_os = "ios")))]
    pub(super) fn advanced_runtime(&self, runtime_seconds: u64) -> Result<Option<Self>> {
        if runtime_seconds < self.runtime_seconds {
            return Err(StoreError::Corrupt);
        }
        if self.debits.is_empty() || runtime_seconds == self.runtime_seconds {
            return Ok(None);
        }
        let mut next = self.clone();
        next.runtime_seconds = runtime_seconds;
        next.debits
            .retain(|debit| runtime_seconds - debit.at_seconds < PERIOD);
        next.latest_operation = next.debits.last().map(|debit| debit.operation);
        Ok(Some(next))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OutboundDocument {
    pub(super) schema: u8,
    pub(super) channel: ExperimentalStoreChannel,
    pub(super) public_key: Vec<u8>,
    pub(super) revision: u64,
    pub(super) peers: Vec<Peer>,
    pub(super) records: Vec<OutboundRecord>,
}

impl OutboundDocument {
    pub(super) fn validate(&self, channel: ExperimentalStoreChannel, key: &[u8]) -> Result<()> {
        if self.schema != 2
            || self.revision == 0
            || self.channel != channel
            || self.public_key != key
            || self.records.len() > 256
            || self
                .records
                .iter()
                .filter(|record| !matches!(record.state, OutboundState::Approved(_)))
                .count()
                > 32
        {
            return Err(StoreError::Corrupt);
        }
        validate_peers(&self.peers)?;
        for (index, record) in self.records.iter().enumerate() {
            let tuple = record.state.tuple();
            tuple.validate()?;
            if tuple.helper_key.0 != key
                || self.records[..index].iter().any(|old| {
                    old.handle == record.handle || old.state.tuple().host_key == tuple.host_key
                })
            {
                return Err(StoreError::Corrupt);
            }
            current(&self.peers, &tuple.host_key, tuple.helper_generation)
                .map_err(|_| StoreError::Corrupt)?;
        }
        Ok(())
    }
}
