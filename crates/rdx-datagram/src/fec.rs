//! One systematic Reed-Solomon block per frame (docs/direct.md §7.2): parity for the k data shards, and the data
//! back from any k of the k + m. How many parity shards a frame gets is the protocol's choice, not this module's.

use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

/// Maximum total shards (`k + m`) for which a reusable codec retains its SIMD working buffers
/// between frames (~1.4 MiB at 1352-byte shards); larger keyframes still reuse during the frame
/// and drop their oversized buffer afterward so steady-state RSS stays bounded.
const RETAIN_SHARDS_MAX: usize = 1024;

/// Reusable Reed-Solomon encoder that retains SIMD working buffers across frames via `.reset()`.
#[derive(Default)]
pub struct RsEncoder {
    inner: Option<ReedSolomonEncoder>,
}

impl RsEncoder {
    pub fn new() -> Self {
        Self { inner: None }
    }

    /// Encodes `m` parity shards for `data` (`k * shard_size` bytes), reusing internal buffers.
    pub fn encode_parity(&mut self, data: &[u8], k: usize, m: usize, shard_size: usize) -> Vec<u8> {
        debug_assert_eq!(data.len(), k * shard_size);
        if m == 0 {
            return Vec::new();
        }
        let mut encoder = match self.inner.take() {
            Some(mut cached) => {
                if cached.reset(k, m, shard_size).is_ok() {
                    cached
                } else {
                    ReedSolomonEncoder::new(k, m, shard_size).expect("supported shard counts")
                }
            }
            None => ReedSolomonEncoder::new(k, m, shard_size).expect("supported shard counts"),
        };
        for shard in data.chunks_exact(shard_size) {
            encoder
                .add_original_shard(shard)
                .expect("shard of the declared size");
        }
        let mut parity = Vec::with_capacity(m * shard_size);
        {
            let result = encoder.encode().expect("all original shards added");
            for recovery in result.recovery_iter() {
                parity.extend_from_slice(recovery);
            }
        }
        if k + m <= RETAIN_SHARDS_MAX {
            self.inner = Some(encoder);
        }
        parity
    }
}

/// Reusable Reed-Solomon decoder that retains SIMD working buffers across frames via `.reset()`.
#[derive(Default)]
pub struct RsDecoder {
    inner: Option<ReedSolomonDecoder>,
}

impl RsDecoder {
    pub fn new() -> Self {
        Self { inner: None }
    }

    /// Reconstructs missing data shards directly into `slab[0 .. k * shard_size]`, where `slab`
    /// already holds every shard whose bit is set in `present` at `index * shard_size`.
    /// Returns `Some(())` when all `k` data shards are present in `slab[..k * shard_size]`.
    pub fn reconstruct_in_place(
        &mut self,
        k: usize,
        m: usize,
        shard_size: usize,
        slab: &mut Vec<u8>,
        present: &[u64],
    ) -> Option<()> {
        if shard_size == 0 || !shard_size.is_multiple_of(2) || k == 0 {
            return None;
        }
        let total = k.checked_add(m)?;
        let data_bytes = k.checked_mul(shard_size)?;
        let mut have = 0usize;
        let mut missing_data = false;
        for index in 0..total {
            if shard_bit(present, index) {
                have += 1;
            } else if index < k {
                missing_data = true;
            }
        }
        if have < k {
            return None;
        }
        if !missing_data {
            return (slab.len() >= data_bytes).then_some(());
        }
        if slab.len() < data_bytes {
            slab.resize(data_bytes, 0);
        }
        // Take the cached decoder before reset() so a failed reset never leaves a poisoned inner
        // state behind (`reed-solomon-simd` 3.1.0 mem::takes its inner enum before validating).
        let mut decoder = match self.inner.take() {
            Some(mut cached) => {
                if cached.reset(k, m, shard_size).is_ok() {
                    cached
                } else {
                    ReedSolomonDecoder::new(k, m, shard_size).ok()?
                }
            }
            None => ReedSolomonDecoder::new(k, m, shard_size).ok()?,
        };
        for index in 0..total {
            if !shard_bit(present, index) {
                continue;
            }
            let start = index.checked_mul(shard_size)?;
            let end = start.checked_add(shard_size)?;
            let shard = slab.get(start..end)?;
            if index < k {
                decoder.add_original_shard(index, shard).ok()?;
            } else {
                decoder.add_recovery_shard(index - k, shard).ok()?;
            }
        }
        {
            let result = decoder.decode().ok()?;
            for index in 0..k {
                if !shard_bit(present, index) {
                    let start = index * shard_size;
                    slab[start..start + shard_size]
                        .copy_from_slice(result.restored_original(index)?);
                }
            }
        }
        if total <= RETAIN_SHARDS_MAX {
            self.inner = Some(decoder);
        }
        Some(())
    }
}

#[inline]
fn shard_bit(present: &[u64], index: usize) -> bool {
    let word = index / 64;
    let bit = 1u64 << (index % 64);
    present.get(word).is_some_and(|w| w & bit != 0)
}

/// Parity shards for `data` (k shards of `shard_size`, the last zero-padded), concatenated. `shard_size` is even, as
/// the code requires, and k and m are within [`crate::MAX_K`], [`crate::MIN_M`] and [`crate::MAX_M`].
pub fn encode_parity(data: &[u8], k: usize, m: usize, shard_size: usize) -> Vec<u8> {
    debug_assert_eq!(data.len(), k * shard_size);
    if m == 0 {
        return Vec::new();
    }
    let mut encoder = ReedSolomonEncoder::new(k, m, shard_size).expect("supported shard counts");
    for shard in data.chunks_exact(shard_size) {
        encoder
            .add_original_shard(shard)
            .expect("shard of the declared size");
    }
    let result = encoder.encode().expect("all original shards added");
    let mut parity = Vec::with_capacity(m * shard_size);
    for recovery in result.recovery_iter() {
        parity.extend_from_slice(recovery);
    }
    parity
}

/// The k data shards, concatenated, from any k distinct shards (index < k data, ≥ k parity). None when fewer than k
/// shards are present or the decoder fails.
pub fn reconstruct(
    k: usize,
    m: usize,
    shard_size: usize,
    shards: &[Option<Box<[u8]>>],
) -> Option<Vec<u8>> {
    debug_assert_eq!(shards.len(), k + m);
    let present = shards.iter().filter(|shard| shard.is_some()).count();
    if present < k {
        return None;
    }
    let mut data = vec![0u8; k * shard_size];
    if shards[..k].iter().all(Option::is_some) {
        for (index, shard) in shards[..k].iter().enumerate() {
            data[index * shard_size..(index + 1) * shard_size].copy_from_slice(shard.as_deref()?);
        }
        return Some(data);
    }
    let mut decoder = ReedSolomonDecoder::new(k, m, shard_size).ok()?;
    for (index, shard) in shards.iter().enumerate() {
        let Some(shard) = shard else { continue };
        if index < k {
            decoder.add_original_shard(index, shard).ok()?;
        } else {
            decoder.add_recovery_shard(index - k, shard).ok()?;
        }
    }
    let result = decoder.decode().ok()?;
    for (index, shard) in shards[..k].iter().enumerate() {
        let target = &mut data[index * shard_size..(index + 1) * shard_size];
        match shard {
            Some(shard) => target.copy_from_slice(shard),
            None => target.copy_from_slice(result.restored_original(index)?),
        }
    }
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Rng;

    #[test]
    fn reconstructs_from_any_k_shards() {
        let mut rng = Rng::new(0x5eed_0ffe);
        for &(k, m) in &[(1usize, 2usize), (3, 2), (45, 14), (200, 60)] {
            let shard_size = 1352;
            let data = rng.bytes(k * shard_size);
            let parity = encode_parity(&data, k, m, shard_size);
            assert_eq!(parity.len(), m * shard_size);
            let all: Vec<Option<Box<[u8]>>> = data
                .chunks(shard_size)
                .chain(parity.chunks(shard_size))
                .map(|chunk| Some(chunk.to_vec().into_boxed_slice()))
                .collect();
            let mut first_data_lost = all.clone();
            for shard in first_data_lost.iter_mut().take(m.min(k)) {
                *shard = None;
            }
            assert_eq!(
                reconstruct(k, m, shard_size, &first_data_lost).as_deref(),
                Some(data.as_slice()),
                "data shards rebuilt from parity"
            );
            for _ in 0..5 {
                let mut shards = all.clone();
                let mut dropped = 0;
                while dropped < m {
                    let index = rng.below(k + m);
                    if shards[index].take().is_some() {
                        dropped += 1;
                    }
                }
                assert_eq!(
                    reconstruct(k, m, shard_size, &shards).as_deref(),
                    Some(data.as_slice())
                );
                let index = shards.iter().position(Option::is_some).unwrap();
                shards[index] = None;
                assert_eq!(
                    reconstruct(k, m, shard_size, &shards),
                    None,
                    "fewer than k shards"
                );
            }
            assert_eq!(
                reconstruct(k, m, shard_size, &all).as_deref(),
                Some(data.as_slice())
            );
        }
    }

    #[test]
    fn reusable_codecs_round_trip_in_place_across_sizes() {
        let mut rng = Rng::new(0x5eed_0ff1);
        let mut encoder = RsEncoder::new();
        let mut decoder = RsDecoder::new();
        for &(k, m) in &[(1usize, 2usize), (45, 14), (120, 36), (3, 2)] {
            let shard_size = 1352;
            let data = rng.bytes(k * shard_size);
            let parity = encoder.encode_parity(&data, k, m, shard_size);
            assert_eq!(parity.len(), m * shard_size);

            // Lossy in-place reconstruction dropping the first `min(m, k)` data shards.
            let mut slab = vec![0u8; (k + m) * shard_size];
            let mut present = vec![0u64; (k + m).div_ceil(64)];
            let drop_count = m.min(k);
            for idx in drop_count..k {
                slab[idx * shard_size..(idx + 1) * shard_size]
                    .copy_from_slice(&data[idx * shard_size..(idx + 1) * shard_size]);
                present[idx / 64] |= 1u64 << (idx % 64);
            }
            for p in 0..m {
                let idx = k + p;
                slab[idx * shard_size..(idx + 1) * shard_size]
                    .copy_from_slice(&parity[p * shard_size..(p + 1) * shard_size]);
                present[idx / 64] |= 1u64 << (idx % 64);
            }
            assert_eq!(
                decoder.reconstruct_in_place(k, m, shard_size, &mut slab, &present),
                Some(())
            );
            assert_eq!(&slab[..k * shard_size], data.as_slice());

            // Error recovery: invalid odd shard_size must not poison the cached decoder.
            assert_eq!(
                decoder.reconstruct_in_place(k, m, 3, &mut slab, &present),
                None
            );
        }
    }
}
