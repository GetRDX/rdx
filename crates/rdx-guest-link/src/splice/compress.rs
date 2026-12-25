//! Zero-dependency RFC 1952 Gzip (RFC 1951 LZ77 + fixed Huffman Deflate) pre-compression and
//! `Accept-Encoding` negotiation for static guest-page assets in `rdx-guest-splice`.

/// Negotiated `Content-Encoding` for a static asset response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Encoding {
    Identity,
    Gzip,
    Brotli,
}

impl Encoding {
    pub(super) fn header_value(self) -> Option<&'static str> {
        match self {
            Self::Identity => None,
            Self::Gzip => Some("gzip"),
            Self::Brotli => Some("br"),
        }
    }
}

/// What the client advertised in `Accept-Encoding` (respecting `q=0` refusals).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct AcceptEncoding {
    pub(super) br: bool,
    pub(super) gzip: bool,
    br_denied: bool,
    gzip_denied: bool,
}

impl AcceptEncoding {
    pub(super) fn add(&mut self, header: &str) {
        for item in header.split(',') {
            let mut parts = item.split(';');
            let Some(coding) = parts.next().map(|s| s.trim().to_ascii_lowercase()) else {
                continue;
            };
            let mut q: f32 = 1.0;
            for param in parts {
                if let Some((k, v)) = param.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("q") {
                        if let Ok(parsed) = v.trim().parse::<f32>() {
                            q = parsed;
                        }
                    }
                }
            }
            match coding.as_str() {
                "br" => {
                    if q <= 0.0 {
                        self.br_denied = true;
                        self.br = false;
                    } else if !self.br_denied {
                        self.br = true;
                    }
                }
                "gzip" => {
                    if q <= 0.0 {
                        self.gzip_denied = true;
                        self.gzip = false;
                    } else if !self.gzip_denied {
                        self.gzip = true;
                    }
                }
                _ => {}
            }
        }
    }

    /// Selects the best available encoding (`br` preferred over `gzip`, falling back to identity).
    pub(super) fn choose(self, has_br: bool, has_gzip: bool) -> Encoding {
        if self.br && has_br {
            Encoding::Brotli
        } else if self.gzip && has_gzip {
            Encoding::Gzip
        } else {
            Encoding::Identity
        }
    }
}

/// Pre-compresses `input` as RFC 1952 Gzip if the result is strictly smaller than `input`.
pub(super) fn gzip_if_smaller(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() < 64 {
        return None;
    }
    let compressed = gzip(input);
    (compressed.len() < input.len()).then_some(compressed)
}

/// Encodes `input` into a complete RFC 1952 Gzip stream (RFC 1951 LZ77 + fixed Huffman).
pub(super) fn gzip(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 2 + 24);
    // RFC 1952 header: ID1, ID2, CM=deflate, FLG=0, MTIME=0, XFL=0, OS=unknown(255)
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);

    let mut bits = BitWriter::new(&mut out);
    // BFINAL=1, BTYPE=01 (fixed Huffman)
    bits.write_lsb(1, 1);
    bits.write_lsb(1, 2);

    deflate_fixed(input, &mut bits);
    // End of block (symbol 256)
    write_lit_len(&mut bits, 256);
    bits.flush();

    let crc = crc32(input);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(input.len() as u32).to_le_bytes());
    out
}

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    buf: u64,
    nbits: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            buf: 0,
            nbits: 0,
        }
    }

    #[inline]
    fn write_lsb(&mut self, val: u32, len: u32) {
        self.buf |= u64::from(val) << self.nbits;
        self.nbits += len;
        while self.nbits >= 8 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.nbits -= 8;
        }
    }

    #[inline]
    fn write_msb(&mut self, val: u32, len: u32) {
        let rev = val.reverse_bits() >> (32 - len);
        self.write_lsb(rev, len);
    }

    fn flush(&mut self) {
        if self.nbits > 0 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf = 0;
            self.nbits = 0;
        }
    }
}

#[inline]
fn write_lit_len(bits: &mut BitWriter<'_>, sym: u32) {
    if sym <= 143 {
        bits.write_msb(0x30 + sym, 8);
    } else if sym <= 255 {
        bits.write_msb(0x190 + (sym - 144), 9);
    } else if sym <= 279 {
        bits.write_msb(sym - 256, 7);
    } else {
        bits.write_msb(0xc0 + (sym - 280), 8);
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn write_match(bits: &mut BitWriter<'_>, length: usize, distance: usize) {
    let len_idx = if length == 258 {
        28
    } else {
        let mut lo = 0usize;
        let mut hi = 27usize;
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if usize::from(LEN_BASE[mid]) <= length {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    };
    write_lit_len(bits, 257 + len_idx as u32);
    let extra = LEN_EXTRA[len_idx];
    if extra > 0 {
        bits.write_lsb(
            (length - usize::from(LEN_BASE[len_idx])) as u32,
            u32::from(extra),
        );
    }

    let mut dlo = 0usize;
    let mut dhi = 29usize;
    while dlo < dhi {
        let mid = (dlo + dhi).div_ceil(2);
        if usize::from(DIST_BASE[mid]) <= distance {
            dlo = mid;
        } else {
            dhi = mid - 1;
        }
    }
    bits.write_msb(dlo as u32, 5);
    let dextra = DIST_EXTRA[dlo];
    if dextra > 0 {
        bits.write_lsb(
            (distance - usize::from(DIST_BASE[dlo])) as u32,
            u32::from(dextra),
        );
    }
}

const HASH_BITS: usize = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const WINDOW_SIZE: usize = 32_768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MAX_CHAIN: usize = 16;

#[inline]
fn hash3(input: &[u8], pos: usize) -> usize {
    let v = (u32::from(input[pos]) << 16)
        | (u32::from(input[pos + 1]) << 8)
        | u32::from(input[pos + 2]);
    ((v.wrapping_mul(0x1e35_a7bd)) >> (32 - HASH_BITS)) as usize
}

fn deflate_fixed(input: &[u8], bits: &mut BitWriter<'_>) {
    let n = input.len();
    if n < 3 {
        for &b in input {
            write_lit_len(bits, u32::from(b));
        }
        return;
    }
    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; WINDOW_SIZE];
    let mut pos = 0usize;
    while pos < n {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if pos + 3 <= n {
            let h = hash3(input, pos);
            let mut cur = head[h];
            prev[pos & WINDOW_MASK] = cur;
            head[h] = pos as u32;
            let max_len = (n - pos).min(258);
            let mut steps = 0usize;
            while cur != u32::MAX && steps < MAX_CHAIN {
                let cand = cur as usize;
                let dist = pos - cand;
                if dist == 0 || dist > WINDOW_SIZE {
                    break;
                }
                if input[cand + best_len] == input[pos + best_len]
                    && input[cand] == input[pos]
                    && input[cand + 1] == input[pos + 1]
                    && input[cand + 2] == input[pos + 2]
                {
                    let mut len = 3usize;
                    while len < max_len && input[cand + len] == input[pos + len] {
                        len += 1;
                    }
                    if len > best_len {
                        best_len = len;
                        best_dist = dist;
                        if best_len >= 64 || best_len == max_len {
                            break;
                        }
                    }
                }
                cur = prev[cand & WINDOW_MASK];
                steps += 1;
            }
        }
        if best_len >= 3 {
            write_match(bits, best_len, best_dist);
            let end = (pos + best_len).min(n.saturating_sub(2));
            for p in (pos + 1)..end {
                let h = hash3(input, p);
                prev[p & WINDOW_MASK] = head[h];
                head[h] = p as u32;
            }
            pos += best_len;
        } else {
            write_lit_len(bits, u32::from(input[pos]));
            pos += 1;
        }
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent RFC 1952 + RFC 1951 fixed-Huffman decoder to verify our encoder round-trips
    /// every byte and CRC-32 accurately.
    fn gunzip_fixed(gz: &[u8]) -> Vec<u8> {
        assert!(gz.len() >= 18);
        assert_eq!(&gz[..3], &[0x1f, 0x8b, 0x08]);
        let payload = &gz[10..gz.len() - 8];
        let mut bit_pos = 0usize;
        let read_lsb = |n: usize, pos: &mut usize| -> u32 {
            let mut val = 0u32;
            for i in 0..n {
                let b = (payload[*pos / 8] >> (*pos % 8)) & 1;
                val |= u32::from(b) << i;
                *pos += 1;
            }
            val
        };
        let read_msb = |n: usize, pos: &mut usize| -> u32 {
            let mut val = 0u32;
            for _ in 0..n {
                let b = (payload[*pos / 8] >> (*pos % 8)) & 1;
                val = (val << 1) | u32::from(b);
                *pos += 1;
            }
            val
        };
        let bfinal = read_lsb(1, &mut bit_pos);
        let btype = read_lsb(2, &mut bit_pos);
        assert_eq!((bfinal, btype), (1, 1));
        let mut out = Vec::new();
        loop {
            let p7 = read_msb(7, &mut bit_pos);
            let sym = if p7 <= 0b001_0111 {
                256 + p7
            } else {
                let p8 = (p7 << 1) | read_msb(1, &mut bit_pos);
                if (0x30..=0xbf).contains(&p8) {
                    p8 - 0x30
                } else if (0xc0..=0xc7).contains(&p8) {
                    280 + (p8 - 0xc0)
                } else {
                    let p9 = (p8 << 1) | read_msb(1, &mut bit_pos);
                    144 + (p9 - 0x190)
                }
            };
            if sym < 256 {
                out.push(sym as u8);
            } else if sym == 256 {
                break;
            } else {
                let len_idx = (sym - 257) as usize;
                let extra = read_lsb(usize::from(LEN_EXTRA[len_idx]), &mut bit_pos) as usize;
                let length = usize::from(LEN_BASE[len_idx]) + extra;
                let dcode = read_msb(5, &mut bit_pos) as usize;
                let dextra = read_lsb(usize::from(DIST_EXTRA[dcode]), &mut bit_pos) as usize;
                let dist = usize::from(DIST_BASE[dcode]) + dextra;
                for _ in 0..length {
                    let b = out[out.len() - dist];
                    out.push(b);
                }
            }
        }
        let expected_crc = u32::from_le_bytes(gz[gz.len() - 8..gz.len() - 4].try_into().unwrap());
        let expected_len = u32::from_le_bytes(gz[gz.len() - 4..].try_into().unwrap());
        assert_eq!(crc32(&out), expected_crc);
        assert_eq!(out.len() as u32, expected_len);
        out
    }

    #[test]
    fn gzip_round_trips_and_compresses_guest_scripts_significantly() {
        let js = include_str!("../../page/guest.js").as_bytes();
        let compressed = gzip_if_smaller(js).expect("guest.js compresses smaller than identity");
        assert!(
            compressed.len() * 2 < js.len(),
            "expected >2x gzip compression on guest.js ({} -> {})",
            js.len(),
            compressed.len()
        );
        assert_eq!(gunzip_fixed(&compressed), js);

        // Edge cases: empty, 1-byte, high-entropy bytes, repeated run >258 bytes.
        for sample in [
            Vec::new(),
            vec![42u8],
            (0u8..=255).collect::<Vec<_>>(),
            vec![b'A'; 1000],
        ] {
            let gz = gzip(&sample);
            assert_eq!(gunzip_fixed(&gz), sample);
        }
    }

    #[test]
    fn accept_encoding_prefers_br_then_gzip_and_respects_q_zero() {
        let mut ae = AcceptEncoding::default();
        ae.add("gzip, deflate, br");
        assert_eq!(ae.choose(true, true), Encoding::Brotli);
        assert_eq!(ae.choose(false, true), Encoding::Gzip);
        assert_eq!(ae.choose(false, false), Encoding::Identity);

        let mut no_gzip = AcceptEncoding::default();
        no_gzip.add("gzip;q=0, br;q=0.8");
        assert_eq!(no_gzip.choose(true, true), Encoding::Brotli);
        assert_eq!(no_gzip.choose(false, true), Encoding::Identity);
    }
}
