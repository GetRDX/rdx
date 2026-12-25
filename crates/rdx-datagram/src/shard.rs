//! The 20-byte shard header inside the encryption (docs/direct.md §5.9), and the block limits of its Reed-Solomon
//! code (§7.2).

pub const SHARD_HEADER_LEN: usize = 20;
/// Data shards of one frame, at most.
pub const MAX_K: usize = 3072;
/// Parity shards of one frame, at least and at most.
pub const MIN_M: usize = 2;
pub const MAX_M: usize = 1024;
/// Data and parity shards of one frame together, at most.
pub const MAX_SHARDS: usize = 4096;

pub const FLAG_KEY: u8 = 1;
pub const FLAG_RECOVERY: u8 = 2;
pub const FLAG_PARITY: u8 = 4;

/// A shard's header: the frame it belongs to, its place in the frame's block, the block's shape and its send time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardHeader {
    pub frame_id: u32,
    pub flags: u8,
    pub discarded_before: u8,
    pub index: u16,
    pub k: u16,
    pub m: u16,
    pub frame_bytes: u32,
    pub send_us: u32,
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

impl ShardHeader {
    pub fn is_key(&self) -> bool {
        self.flags & FLAG_KEY != 0
    }

    pub fn is_recovery(&self) -> bool {
        self.flags & FLAG_RECOVERY != 0
    }

    pub fn encode(&self) -> [u8; SHARD_HEADER_LEN] {
        let mut out = [0u8; SHARD_HEADER_LEN];
        out[..4].copy_from_slice(&self.frame_id.to_be_bytes());
        out[4] = self.flags;
        out[5] = self.discarded_before;
        out[6..8].copy_from_slice(&self.index.to_be_bytes());
        out[8..10].copy_from_slice(&self.k.to_be_bytes());
        out[10..12].copy_from_slice(&self.m.to_be_bytes());
        out[12..16].copy_from_slice(&self.frame_bytes.to_be_bytes());
        out[16..20].copy_from_slice(&self.send_us.to_be_bytes());
        out
    }

    /// The header of `body` (the header, then one shard of `shard_size`) with every §5.9 rule checked, and a frame
    /// of at most `max_frame_bytes`, the caller's cap on one frame's blob.
    pub fn decode(body: &[u8], shard_size: usize, max_frame_bytes: usize) -> Option<Self> {
        Self::decode_with_options(body, shard_size, max_frame_bytes, false, false)
    }

    /// Negotiated Direct v2 variant of [`Self::decode`]: optionally permits `m == 0` (adaptive zero-FEC on clean
    /// NACK paths) and unpadded final data shards (`index == k - 1`, wire length equal to the tail bytes).
    pub fn decode_with_options(
        body: &[u8],
        shard_size: usize,
        max_frame_bytes: usize,
        allow_zero_m: bool,
        allow_unpadded: bool,
    ) -> Option<Self> {
        if body.len() < SHARD_HEADER_LEN {
            return None;
        }
        let header = Self {
            frame_id: u32_at(body, 0),
            flags: body[4],
            discarded_before: body[5],
            index: u16_at(body, 6),
            k: u16_at(body, 8),
            m: u16_at(body, 10),
            frame_bytes: u32_at(body, 12),
            send_us: u32_at(body, 16),
        };
        let (k, m, index) = (header.k as usize, header.m as usize, header.index as usize);
        let frame_bytes = header.frame_bytes as usize;
        let is_parity = index >= k;
        let min_m = if allow_zero_m { 0 } else { MIN_M };
        let payload_len = body.len() - SHARD_HEADER_LEN;
        let bounds_ok = (1..=MAX_K).contains(&k)
            && (min_m..=MAX_M).contains(&m)
            && k + m <= MAX_SHARDS
            && index < k + m
            && (k - 1) * shard_size < frame_bytes
            && frame_bytes <= k * shard_size
            && frame_bytes <= max_frame_bytes;
        if !bounds_ok {
            return None;
        }
        let payload_ok = if allow_unpadded && !is_parity && index + 1 == k {
            let tail_len = frame_bytes - (k - 1) * shard_size;
            payload_len == tail_len || payload_len == shard_size
        } else {
            payload_len == shard_size
        };
        let valid = payload_ok
            && header.frame_id != 0
            && header.flags & !(FLAG_KEY | FLAG_RECOVERY | FLAG_PARITY) == 0
            && (header.flags & FLAG_PARITY != 0) == is_parity
            && (header.discarded_before == 0 || header.is_key() || header.is_recovery());
        valid.then_some(header)
    }

    /// Fields every shard of a frame shares (all but index, PARITY and send_us).
    pub fn same_frame(&self, other: &Self) -> bool {
        self.frame_id == other.frame_id
            && self.flags & !FLAG_PARITY == other.flags & !FLAG_PARITY
            && self.discarded_before == other.discarded_before
            && self.k == other.k
            && self.m == other.m
            && self.frame_bytes == other.frame_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_header_rules() {
        let shard_size = 1352;
        let cap = 4 * 1024 * 1024 + 24;
        let header = ShardHeader {
            frame_id: 7,
            flags: FLAG_KEY,
            discarded_before: 2,
            index: 0,
            k: 3,
            m: 2,
            frame_bytes: 3 * 1352 - 5,
            send_us: 0xffff_fff0,
        };
        let body = |h: ShardHeader| [h.encode().as_slice(), &vec![0u8; shard_size]].concat();
        assert_eq!(
            ShardHeader::decode(&body(header), shard_size, cap),
            Some(header)
        );
        let parity = ShardHeader {
            index: 3,
            flags: FLAG_KEY | FLAG_PARITY,
            ..header
        };
        assert_eq!(
            ShardHeader::decode(&body(parity), shard_size, cap),
            Some(parity)
        );
        assert!(header.same_frame(&parity));
        for bad in [
            ShardHeader { index: 3, ..header },
            ShardHeader {
                flags: FLAG_KEY | FLAG_PARITY,
                ..header
            },
            ShardHeader { flags: 0, ..header },
            ShardHeader {
                flags: 8 | FLAG_KEY,
                ..header
            },
            ShardHeader { k: 0, ..header },
            ShardHeader { m: 1, ..header },
            ShardHeader { m: 1025, ..header },
            ShardHeader { index: 5, ..header },
            ShardHeader {
                frame_bytes: 2 * 1352,
                ..header
            },
            ShardHeader {
                frame_bytes: 3 * 1352 + 1,
                ..header
            },
            ShardHeader {
                frame_id: 0,
                ..header
            },
        ] {
            assert_eq!(
                ShardHeader::decode(&body(bad), shard_size, cap),
                None,
                "{bad:?}"
            );
        }
        assert_eq!(
            ShardHeader::decode(&body(header)[..100], shard_size, cap),
            None
        );
        let frame_bytes = header.frame_bytes as usize;
        assert_eq!(
            ShardHeader::decode(&body(header), shard_size, frame_bytes),
            Some(header),
            "a frame of exactly the cap"
        );
        assert_eq!(
            ShardHeader::decode(&body(header), shard_size, frame_bytes - 1),
            None,
            "a frame above the caller's cap"
        );
    }

    #[test]
    fn negotiated_zero_parity_and_unpadded_final_shard_rules() {
        let shard_size = 1352usize;
        let cap = 2 * 1024 * 1024;
        let zero_m = ShardHeader {
            frame_id: 10,
            flags: FLAG_RECOVERY,
            discarded_before: 2,
            index: 2,
            k: 3,
            m: 0,
            frame_bytes: 2 * 1352 + 123,
            send_us: 99,
        };
        let mut full = vec![0u8; SHARD_HEADER_LEN + shard_size];
        full[..SHARD_HEADER_LEN].copy_from_slice(&zero_m.encode());
        // Legacy decode rejects m == 0.
        assert_eq!(ShardHeader::decode(&full, shard_size, cap), None);
        // Negotiated zero-parity decode accepts m == 0 and discarded_before on FLAG_RECOVERY.
        assert_eq!(
            ShardHeader::decode_with_options(&full, shard_size, cap, true, false),
            Some(zero_m)
        );
        // Unpadded final data shard (index == k - 1) carries exact remaining 123 bytes.
        let mut unpadded = vec![0u8; SHARD_HEADER_LEN + 123];
        unpadded[..SHARD_HEADER_LEN].copy_from_slice(&zero_m.encode());
        assert_eq!(
            ShardHeader::decode_with_options(&unpadded, shard_size, cap, true, false),
            None,
            "unpadded shard rejected when unnegotiated"
        );
        assert_eq!(
            ShardHeader::decode_with_options(&unpadded, shard_size, cap, true, true),
            Some(zero_m),
            "unpadded final data shard accepted when negotiated"
        );
        // Non-final data shard (index 0) must still be full shard_size even when unpadded is enabled.
        let non_final = ShardHeader { index: 0, ..zero_m };
        unpadded[..SHARD_HEADER_LEN].copy_from_slice(&non_final.encode());
        assert_eq!(
            ShardHeader::decode_with_options(&unpadded, shard_size, cap, true, true),
            None
        );
        // Wrong remaining length on final shard is rejected.
        let mut wrong_len = vec![0u8; SHARD_HEADER_LEN + 124];
        wrong_len[..SHARD_HEADER_LEN].copy_from_slice(&zero_m.encode());
        assert_eq!(
            ShardHeader::decode_with_options(&wrong_len, shard_size, cap, true, true),
            None
        );
    }
}
