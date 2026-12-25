use super::types::*;
use sha2::{Digest, Sha256};
use std::time::Instant;
use subtle::ConstantTimeEq;

struct Record {
    key: TransferKey,
    digest: [u8; 32],
    result: HistoricalResult,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Ledger {
    records: Vec<Record>,
}

impl Ledger {
    pub fn advance(&mut self, now: Instant) {
        for record in &mut self.records {
            if record.result == HistoricalResult::Pending && record.expires <= now {
                record.result = HistoricalResult::NotCommitted;
                record.expires = now + RESULT_RETENTION;
            }
        }
        self.records.retain(|record| record.expires > now);
    }

    pub fn reserve(
        &mut self,
        key: TransferKey,
        token: &ResultToken,
        release_by: Instant,
    ) -> Result<(), Error> {
        if self.records.len() >= MAX_RESULTS {
            return Err(Error::Capacity);
        }
        self.records.push(Record {
            key,
            digest: Sha256::digest(token.as_bytes()).into(),
            result: HistoricalResult::Pending,
            expires: release_by,
        });
        Ok(())
    }

    pub fn seal(&mut self, key: TransferKey, result: HistoricalResult, now: Instant) {
        if let Some(record) = self.records.iter_mut().find(|record| record.key == key) {
            if record.result == HistoricalResult::Pending {
                record.result = result;
                record.expires = now + RESULT_RETENTION;
            }
        }
    }

    pub fn status(&self, key: TransferKey) -> HistoricalResult {
        self.records
            .iter()
            .find(|record| record.key == key)
            .map_or(HistoricalResult::Unknown, |record| record.result)
    }

    pub fn query(&self, key: TransferKey, token: &ResultToken) -> HistoricalResult {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut result = HistoricalResult::Unknown;
        for record in &self.records {
            let token_matches = bool::from(record.digest.ct_eq(&digest));
            if token_matches && record.key == key {
                result = record.result;
            }
        }
        result
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.records.len()
    }
}
