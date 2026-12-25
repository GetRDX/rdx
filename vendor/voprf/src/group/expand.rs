// RDX: this file is RDX's, not upstream voprf's (vendor/README.md).
//
// `expand_message_xmd` from RFC 9380, section 5.3.1, with the oversize-DST rule of section 5.3.3, in place of
// `elliptic_curve::hash2curve::ExpandMsgXmd`, the one elliptic-curve item the Ristretto255 group used. It follows
// elliptic-curve 0.13.8's implementation step for step, so it gives the same bytes for every input that one accepted,
// and it refuses what that one refused: an empty output, an output over 65535 bytes or over 255 hash outputs, and no
// DST at all.

use digest::core_api::BlockSizeUser;
use digest::{FixedOutput, HashMarker};
use generic_array::typenum::{IsLess, IsLessOrEqual, Unsigned, U256};
use generic_array::GenericArray;

use crate::InternalError;

const OVERSIZE_DST_SALT: &[u8] = b"H2C-OVERSIZE-DST-";
const MAX_DST_LEN: usize = 255;

/// Fills `okm` with `expand_message_xmd(msg, DST, okm.len())`, where `msg` is
/// the concatenation of `msgs` and `DST` the concatenation of `dsts`.
pub(crate) fn expand_message_xmd<H>(
    msgs: &[&[u8]],
    dsts: &[&[u8]],
    okm: &mut [u8],
) -> Result<(), InternalError>
where
    H: BlockSizeUser + Default + FixedOutput + HashMarker,
    H::OutputSize: IsLess<U256> + IsLessOrEqual<H::BlockSize>,
{
    let len_in_bytes = okm.len();
    if len_in_bytes == 0 || dsts.is_empty() {
        return Err(InternalError::Input);
    }
    let len_in_bytes_u16 = u16::try_from(len_in_bytes).map_err(|_| InternalError::Input)?;
    let b_in_bytes = H::OutputSize::USIZE;
    let ell = u8::try_from(len_in_bytes.div_ceil(b_in_bytes)).map_err(|_| InternalError::Input)?;

    // DST_prime = DST || I2OSP(len(DST), 1), where a DST over 255 bytes is
    // first replaced by H("H2C-OVERSIZE-DST-" || DST).
    let hashed_dst: GenericArray<u8, H::OutputSize>;
    let hashed_parts: [&[u8]; 1];
    let dsts = if dsts.iter().map(|dst| dst.len()).sum::<usize>() > MAX_DST_LEN {
        let mut hash = H::default();
        hash.update(OVERSIZE_DST_SALT);
        for dst in dsts {
            hash.update(dst);
        }
        hashed_dst = hash.finalize_fixed();
        hashed_parts = [&hashed_dst[..]];
        &hashed_parts[..]
    } else {
        dsts
    };
    // Never over 255 here: either the DST was not, or it is one hash output.
    let dst_len = u8::try_from(dsts.iter().map(|dst| dst.len()).sum::<usize>())
        .map_err(|_| InternalError::Input)?;
    let update_dst_prime = |hash: &mut H| {
        for dst in dsts {
            hash.update(dst);
        }
        hash.update(&[dst_len]);
    };

    // b_0 = H(Z_pad || msg || l_i_b_str || I2OSP(0, 1) || DST_prime)
    let mut hash = H::default();
    hash.update(&GenericArray::<u8, H::BlockSize>::default());
    for msg in msgs {
        hash.update(msg);
    }
    hash.update(&len_in_bytes_u16.to_be_bytes());
    hash.update(&[0]);
    update_dst_prime(&mut hash);
    let b_0 = hash.finalize_fixed();

    // b_1 = H(b_0 || I2OSP(1, 1) || DST_prime), then
    // b_i = H(strxor(b_0, b_(i - 1)) || I2OSP(i, 1) || DST_prime), and
    // uniform_bytes is b_1 || ... || b_ell cut to len_in_bytes.
    let mut hash = H::default();
    hash.update(&b_0);
    hash.update(&[1]);
    update_dst_prime(&mut hash);
    let mut b_i = hash.finalize_fixed();
    for (i, chunk) in (1..=ell).zip(okm.chunks_mut(b_in_bytes)) {
        if i > 1 {
            let mut xored = GenericArray::<u8, H::OutputSize>::default();
            for ((x, b0), bi) in xored.iter_mut().zip(&b_0).zip(&b_i) {
                *x = b0 ^ bi;
            }
            let mut hash = H::default();
            hash.update(&xored);
            hash.update(&[i]);
            update_dst_prime(&mut hash);
            b_i = hash.finalize_fixed();
        }
        chunk.copy_from_slice(&b_i[..chunk.len()]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // (hash, DST, msg, uniform_bytes): every expand_message_xmd vector of RFC
    // 9380, appendix K.1 (SHA-256), K.2 (SHA-256, oversize DST) and K.3
    // (SHA-512), each for 32 and 128 output bytes.
    include!("expand_vectors.rs");

    fn expand<H>(msgs: &[&[u8]], dsts: &[&[u8]], len: usize) -> Result<Vec<u8>, InternalError>
    where
        H: BlockSizeUser + Default + FixedOutput + HashMarker,
        H::OutputSize: IsLess<U256> + IsLessOrEqual<H::BlockSize>,
    {
        let mut okm = std::vec![0; len];
        expand_message_xmd::<H>(msgs, dsts, &mut okm)?;
        Ok(okm)
    }

    #[test]
    fn rfc9380_vectors() {
        assert_eq!(RFC9380_XMD.len(), 30);
        for (hash, dst, msg, expected) in RFC9380_XMD {
            let expected = unhex(expected);
            let okm = match *hash {
                "SHA256" => expand::<sha2::Sha256>(&[msg], &[dst], expected.len()),
                "SHA512" => expand::<sha2::Sha512>(&[msg], &[dst], expected.len()),
                _ => unreachable!(),
            };
            assert_eq!(okm.unwrap(), expected, "{hash} {:?}", core::str::from_utf8(msg));
        }
    }

    #[test]
    fn refuses_what_elliptic_curve_refused() {
        type H = sha2::Sha512;
        assert!(expand::<H>(&[b"m"], &[b"d"], 0).is_err());
        assert!(expand::<H>(&[b"m"], &[], 64).is_err());
        assert!(expand::<H>(&[b"m"], &[b"d"], 255 * 64 + 1).is_err());
        assert!(expand::<H>(&[b"m"], &[b"d"], 255 * 64).is_ok());
        assert!(expand::<sha2::Sha256>(&[b"m"], &[b"d"], 65536).is_err());
    }

    // With the elliptic-curve feature (voprf's default, so in this crate's own
    // tests), the same bytes as elliptic-curve 0.13's ExpandMsgXmd over split
    // messages and DSTs, short and oversize DSTs, and many output lengths.
    #[cfg(feature = "elliptic-curve")]
    #[test]
    fn same_bytes_as_elliptic_curve() {
        use elliptic_curve::hash2curve::{ExpandMsg, ExpandMsgXmd, Expander};

        fn theirs<H>(msgs: &[&[u8]], dsts: &[&[u8]], len: usize) -> Option<Vec<u8>>
        where
            H: BlockSizeUser + Default + FixedOutput + HashMarker,
            H::OutputSize: IsLess<U256> + IsLessOrEqual<H::BlockSize>,
        {
            let mut okm = std::vec![0; len];
            ExpandMsgXmd::<H>::expand_message(msgs, dsts, len)
                .ok()?
                .fill_bytes(&mut okm);
            Some(okm)
        }

        fn compare<H>(msgs: &[&[u8]], dsts: &[&[u8]], len: usize)
        where
            H: BlockSizeUser + Default + FixedOutput + HashMarker,
            H::OutputSize: IsLess<U256> + IsLessOrEqual<H::BlockSize>,
        {
            assert_eq!(
                expand::<H>(msgs, dsts, len).ok(),
                theirs::<H>(msgs, dsts, len),
                "msgs {msgs:?} dsts {dsts:?} len {len}"
            );
        }

        let long: Vec<u8> = (0..600u32).map(|i| (i * 7 + 3) as u8).collect();
        for &dst_len in &[1usize, 37, 254, 255, 256, 300, 600] {
            let dst = &long[..dst_len];
            let (dst_a, dst_b) = dst.split_at(dst_len / 2);
            for &msg_len in &[0usize, 1, 3, 64, 127, 128, 129, 600] {
                let msg = &long[..msg_len];
                let (msg_a, msg_b) = msg.split_at(msg_len / 3);
                for &len in &[1usize, 31, 32, 33, 64, 65, 128, 129, 255, 1000, 8160, 8161, 16320, 16321] {
                    compare::<sha2::Sha256>(&[msg], &[dst], len);
                    compare::<sha2::Sha256>(&[msg_a, msg_b], &[dst_a, dst_b], len);
                    compare::<sha2::Sha512>(&[msg], &[dst], len);
                    compare::<sha2::Sha512>(&[msg_a, msg_b, &[]], &[dst_a, &[], dst_b], len);
                }
            }
        }
    }
}
