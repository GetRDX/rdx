//! Zero-dependency RFC 1952 Gzip (RFC 1951 LZ77 + fixed Huffman Deflate) pre-compression and
//! `Accept-Encoding` negotiation for static guest-page assets in `rdx-guest-splice`.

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

    pub(super) fn etag_tag(self) -> &'static str {
        match self {
            Self::Identity => "id",
            Self::Gzip => "gz",
            Self::Brotli => "br",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(super) struct AcceptEncoding {
    pub(super) br: bool,
    pub(super) gzip: bool,
    br_q: f32,
    gzip_q: f32,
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
                            if parsed.is_finite() {
                                q = parsed.clamp(0.0, 1.0);
                            }
                        }
                    }
                }
            }
            match coding.as_str() {
                "br" => {
                    if q <= 0.0 {
                        self.br_denied = true;
                        self.br = false;
                        self.br_q = 0.0;
                    } else if !self.br_denied {
                        self.br = true;
                        self.br_q = self.br_q.max(q);
                    }
                }
                "gzip" | "x-gzip" => {
                    if q <= 0.0 {
                        self.gzip_denied = true;
                        self.gzip = false;
                        self.gzip_q = 0.0;
                    } else if !self.gzip_denied {
                        self.gzip = true;
                        self.gzip_q = self.gzip_q.max(q);
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn choose(self, has_br: bool, has_gzip: bool) -> Encoding {
        let can_br = self.br && has_br;
        let can_gzip = self.gzip && has_gzip;
        match (can_br, can_gzip) {
            (true, true) => {
                if self.gzip_q > self.br_q {
                    Encoding::Gzip
                } else {
                    Encoding::Brotli
                }
            }
            (true, false) => Encoding::Brotli,
            (false, true) => Encoding::Gzip,
            (false, false) => Encoding::Identity,
        }
    }
}

pub(super) fn gzip_if_smaller(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() < 64 {
        return None;
    }
    let compressed = gzip(input);
    (compressed.len() < input.len()).then_some(compressed)
}

pub(super) fn gzip(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 2 + 24);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);

    let mut bits = BitWriter::new(&mut out);
    deflate_blocks(input, &mut bits);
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
fn fixed_lit_len_bits(sym: usize) -> u32 {
    if sym <= 143 {
        8
    } else if sym <= 255 {
        9
    } else if sym <= 279 {
        7
    } else {
        8
    }
}

#[inline]
fn write_fixed_lit_len(bits: &mut BitWriter<'_>, sym: u32) {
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

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[inline]
fn length_code(length: usize) -> usize {
    if length == 258 {
        return 28;
    }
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
}

#[inline]
fn dist_code(distance: usize) -> usize {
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
    dlo
}

#[derive(Clone, Copy)]
enum Token {
    Lit(u8),
    Match { length: u16, distance: u16 },
}

fn build_code_lengths(freqs: &[u32], max_bits: u8) -> Vec<u8> {
    let mut lengths = vec![0u8; freqs.len()];
    let mut active: Vec<(u64, usize)> = freqs
        .iter()
        .enumerate()
        .filter_map(|(sym, &f)| (f > 0).then_some((u64::from(f), sym)))
        .collect();
    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[active[0].1] = 1;
        return lengths;
    }
    active.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let leaf_count = active.len();
    let max_depth = usize::from(max_bits);
    let mut prev: Vec<(u64, Vec<u16>)> = Vec::new();
    let mut merged: Vec<(u64, Vec<u16>)> = Vec::new();

    for level in 0..max_depth {
        merged.clear();
        let mut li = 0usize;
        let mut pi = 0usize;
        while li < leaf_count && pi < prev.len() {
            if active[li].0 <= prev[pi].0 {
                merged.push((active[li].0, vec![active[li].1 as u16]));
                li += 1;
            } else {
                merged.push(prev[pi].clone());
                pi += 1;
            }
        }
        while li < leaf_count {
            merged.push((active[li].0, vec![active[li].1 as u16]));
            li += 1;
        }
        while pi < prev.len() {
            merged.push(prev[pi].clone());
            pi += 1;
        }
        if level + 1 == max_depth {
            break;
        }
        let pairs = merged.len() / 2;
        let mut next = Vec::with_capacity(pairs);
        for i in 0..pairs {
            let a = &merged[i * 2];
            let b = &merged[i * 2 + 1];
            let mut leaves = Vec::with_capacity(a.1.len() + b.1.len());
            leaves.extend_from_slice(&a.1);
            leaves.extend_from_slice(&b.1);
            next.push((a.0 + b.0, leaves));
        }
        prev = next;
    }

    let take = (2 * leaf_count - 2).min(merged.len());
    for (_, leaves) in &merged[..take] {
        for &sym in leaves {
            lengths[usize::from(sym)] += 1;
        }
    }
    lengths
}

fn canonical_codes(lengths: &[u8], max_bits: usize) -> Vec<u16> {
    let mut bl_count = vec![0u16; max_bits + 1];
    for &len in lengths {
        if len > 0 {
            bl_count[usize::from(len)] += 1;
        }
    }
    let mut next_code = vec![0u16; max_bits + 1];
    let mut code = 0u16;
    for bits in 1..=max_bits {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = vec![0u16; lengths.len()];
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let b = usize::from(len);
            codes[sym] = next_code[b];
            next_code[b] += 1;
        }
    }
    codes
}

fn rle_encode_lengths(lengths: &[u8]) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::with_capacity(lengths.len());
    let mut i = 0usize;
    let n = lengths.len();
    while i < n {
        let cur = lengths[i];
        let mut run = 1usize;
        while i + run < n && lengths[i + run] == cur {
            run += 1;
        }
        if cur == 0 {
            let mut rem = run;
            while rem >= 11 {
                let take = rem.min(138);
                out.push((18, (take - 11) as u8, 7));
                rem -= take;
            }
            if rem >= 3 {
                out.push((17, (rem - 3) as u8, 3));
                rem = 0;
            }
            for _ in 0..rem {
                out.push((0, 0, 0));
            }
        } else {
            out.push((cur, 0, 0));
            let mut rem = run - 1;
            while rem >= 3 {
                let take = rem.min(6);
                out.push((16, (take - 3) as u8, 2));
                rem -= take;
            }
            for _ in 0..rem {
                out.push((cur, 0, 0));
            }
        }
        i += run;
    }
    out
}

fn flush_block(tokens: &[Token], is_final: bool, bits: &mut BitWriter<'_>) {
    let mut lit_freqs = [0u32; 286];
    let mut dist_freqs = [0u32; 30];
    for &tok in tokens {
        match tok {
            Token::Lit(b) => lit_freqs[usize::from(b)] += 1,
            Token::Match { length, distance } => {
                lit_freqs[257 + length_code(usize::from(length))] += 1;
                dist_freqs[dist_code(usize::from(distance))] += 1;
            }
        }
    }
    lit_freqs[256] = 1;

    let fixed_cost: u64 = lit_freqs
        .iter()
        .enumerate()
        .map(|(s, &f)| u64::from(f) * u64::from(fixed_lit_len_bits(s)))
        .sum::<u64>()
        + dist_freqs.iter().map(|&f| u64::from(f) * 5).sum::<u64>();

    let lit_lengths = build_code_lengths(&lit_freqs, 15);
    let mut dist_lengths = build_code_lengths(&dist_freqs, 15);
    if dist_lengths.iter().all(|&l| l == 0) {
        dist_lengths[0] = 1;
    }

    let hlit = lit_lengths
        .iter()
        .rposition(|&l| l > 0)
        .map_or(257, |i| (i + 1).max(257));
    let hdist = dist_lengths
        .iter()
        .rposition(|&l| l > 0)
        .map_or(1, |i| (i + 1).max(1));

    let mut combined = Vec::with_capacity(hlit + hdist);
    combined.extend_from_slice(&lit_lengths[..hlit]);
    combined.extend_from_slice(&dist_lengths[..hdist]);
    let rle = rle_encode_lengths(&combined);

    let mut cl_freqs = [0u32; 19];
    for &(sym, _, _) in &rle {
        cl_freqs[usize::from(sym)] += 1;
    }
    let cl_lengths = build_code_lengths(&cl_freqs, 7);
    let hclen = CL_ORDER
        .iter()
        .rposition(|&sym| cl_lengths[sym] > 0)
        .map_or(4, |i| (i + 1).max(4));

    let mut dyn_cost: u64 = 14 + (hclen as u64) * 3;
    for &(sym, _, extra_bits) in &rle {
        dyn_cost += u64::from(cl_lengths[usize::from(sym)]) + u64::from(extra_bits);
    }
    for (s, &f) in lit_freqs.iter().enumerate() {
        dyn_cost += u64::from(f) * u64::from(lit_lengths[s]);
    }
    for (s, &f) in dist_freqs.iter().enumerate() {
        dyn_cost += u64::from(f) * u64::from(dist_lengths[s]);
    }

    bits.write_lsb(u32::from(is_final), 1);
    if dyn_cost < fixed_cost {
        bits.write_lsb(2, 2);
        bits.write_lsb((hlit - 257) as u32, 5);
        bits.write_lsb((hdist - 1) as u32, 5);
        bits.write_lsb((hclen - 4) as u32, 4);
        for &sym in &CL_ORDER[..hclen] {
            bits.write_lsb(u32::from(cl_lengths[sym]), 3);
        }
        let cl_codes = canonical_codes(&cl_lengths, 7);
        for &(sym, extra_val, extra_bits) in &rle {
            let idx = usize::from(sym);
            bits.write_msb(u32::from(cl_codes[idx]), u32::from(cl_lengths[idx]));
            if extra_bits > 0 {
                bits.write_lsb(u32::from(extra_val), u32::from(extra_bits));
            }
        }
        let lit_codes = canonical_codes(&lit_lengths, 15);
        let dist_codes = canonical_codes(&dist_lengths, 15);
        for &tok in tokens {
            match tok {
                Token::Lit(b) => {
                    let sym = usize::from(b);
                    bits.write_msb(u32::from(lit_codes[sym]), u32::from(lit_lengths[sym]));
                }
                Token::Match { length, distance } => {
                    let li = length_code(usize::from(length));
                    let lsym = 257 + li;
                    bits.write_msb(u32::from(lit_codes[lsym]), u32::from(lit_lengths[lsym]));
                    let lextra = LEN_EXTRA[li];
                    if lextra > 0 {
                        bits.write_lsb(u32::from(length - LEN_BASE[li]), u32::from(lextra));
                    }
                    let di = dist_code(usize::from(distance));
                    bits.write_msb(u32::from(dist_codes[di]), u32::from(dist_lengths[di]));
                    let dextra = DIST_EXTRA[di];
                    if dextra > 0 {
                        bits.write_lsb(u32::from(distance - DIST_BASE[di]), u32::from(dextra));
                    }
                }
            }
        }
        bits.write_msb(u32::from(lit_codes[256]), u32::from(lit_lengths[256]));
    } else {
        bits.write_lsb(1, 2);
        for &tok in tokens {
            match tok {
                Token::Lit(b) => write_fixed_lit_len(bits, u32::from(b)),
                Token::Match { length, distance } => {
                    let li = length_code(usize::from(length));
                    write_fixed_lit_len(bits, 257 + li as u32);
                    let lextra = LEN_EXTRA[li];
                    if lextra > 0 {
                        bits.write_lsb(u32::from(length - LEN_BASE[li]), u32::from(lextra));
                    }
                    let di = dist_code(usize::from(distance));
                    bits.write_msb(di as u32, 5);
                    let dextra = DIST_EXTRA[di];
                    if dextra > 0 {
                        bits.write_lsb(u32::from(distance - DIST_BASE[di]), u32::from(dextra));
                    }
                }
            }
        }
        write_fixed_lit_len(bits, 256);
    }
}

const HASH_BITS: usize = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const WINDOW_SIZE: usize = 32_768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MAX_CHAIN: usize = 64;
const LAZY_THRESHOLD: usize = 32;
const NICE_MATCH: usize = 128;
const MAX_BLOCK_TOKENS: usize = 32_768;

#[inline]
fn hash3(input: &[u8], pos: usize) -> usize {
    let v = (u32::from(input[pos]) << 16)
        | (u32::from(input[pos + 1]) << 8)
        | u32::from(input[pos + 2]);
    ((v.wrapping_mul(0x1e35_a7bd)) >> (32 - HASH_BITS)) as usize
}

#[inline]
fn insert_and_find(
    input: &[u8],
    pos: usize,
    head: &mut [u32],
    prev: &mut [u32],
    chain_limit: usize,
) -> (usize, usize) {
    let n = input.len();
    if pos + 3 > n {
        return (0, 0);
    }
    let h = hash3(input, pos);
    let mut cur = head[h];
    prev[pos & WINDOW_MASK] = cur;
    head[h] = pos as u32;
    let max_len = (n - pos).min(258);
    let mut best_len = 0usize;
    let mut best_dist = 0usize;
    let mut steps = 0usize;
    while cur != u32::MAX && steps < chain_limit {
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
                if best_len >= NICE_MATCH || best_len == max_len {
                    break;
                }
            }
        }
        cur = prev[cand & WINDOW_MASK];
        steps += 1;
    }
    (best_len, best_dist)
}

fn deflate_blocks(input: &[u8], bits: &mut BitWriter<'_>) {
    let n = input.len();
    if n < 3 {
        let tokens: Vec<Token> = input.iter().map(|&b| Token::Lit(b)).collect();
        flush_block(&tokens, true, bits);
        return;
    }
    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; WINDOW_SIZE];
    let mut tokens = Vec::with_capacity(MAX_BLOCK_TOKENS.min(n));
    let mut pos = 0usize;
    let mut pending: Option<(usize, usize)> = None;

    while pos < n {
        let (best_len, best_dist) = match pending.take() {
            Some(m) => m,
            None => insert_and_find(input, pos, &mut head, &mut prev, MAX_CHAIN),
        };
        if best_len >= 3 {
            if best_len < LAZY_THRESHOLD && pos + 1 + 3 <= n {
                let (next_len, next_dist) =
                    insert_and_find(input, pos + 1, &mut head, &mut prev, MAX_CHAIN / 2);
                if next_len > best_len {
                    tokens.push(Token::Lit(input[pos]));
                    pos += 1;
                    pending = Some((next_len, next_dist));
                    if tokens.len() >= MAX_BLOCK_TOKENS && pos < n {
                        flush_block(&tokens, false, bits);
                        tokens.clear();
                    }
                    continue;
                }
                tokens.push(Token::Match {
                    length: best_len as u16,
                    distance: best_dist as u16,
                });
                let end = (pos + best_len).min(n.saturating_sub(2));
                for p in (pos + 2)..end {
                    let h = hash3(input, p);
                    prev[p & WINDOW_MASK] = head[h];
                    head[h] = p as u32;
                }
                pos += best_len;
            } else {
                tokens.push(Token::Match {
                    length: best_len as u16,
                    distance: best_dist as u16,
                });
                let end = (pos + best_len).min(n.saturating_sub(2));
                for p in (pos + 1)..end {
                    let h = hash3(input, p);
                    prev[p & WINDOW_MASK] = head[h];
                    head[h] = p as u32;
                }
                pos += best_len;
            }
        } else {
            tokens.push(Token::Lit(input[pos]));
            pos += 1;
        }
        if tokens.len() >= MAX_BLOCK_TOKENS && pos < n {
            flush_block(&tokens, false, bits);
            tokens.clear();
        }
    }
    flush_block(&tokens, true, bits);
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if c & 1 != 0 {
                c = 0xedb8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl<'a> BitReader<'a> {
        fn read_lsb(&mut self, n: usize) -> u32 {
            let mut val = 0u32;
            for i in 0..n {
                let b = (self.data[self.pos / 8] >> (self.pos % 8)) & 1;
                val |= u32::from(b) << i;
                self.pos += 1;
            }
            val
        }

        fn read_msb_bit(&mut self) -> u32 {
            let b = (self.data[self.pos / 8] >> (self.pos % 8)) & 1;
            self.pos += 1;
            u32::from(b)
        }
    }

    struct HuffDecoder {
        table: Vec<(u8, u16, u16)>,
    }

    impl HuffDecoder {
        fn from_lengths(lengths: &[u8], max_bits: usize) -> Self {
            let codes = canonical_codes(lengths, max_bits);
            let mut table = Vec::new();
            for (sym, &len) in lengths.iter().enumerate() {
                if len > 0 {
                    table.push((len, codes[sym], sym as u16));
                }
            }
            Self { table }
        }

        fn decode(&self, reader: &mut BitReader<'_>) -> u16 {
            let mut code = 0u16;
            for len in 1..=15u8 {
                code = (code << 1) | (reader.read_msb_bit() as u16);
                if let Some(&(_, _, sym)) =
                    self.table.iter().find(|&&(l, c, _)| l == len && c == code)
                {
                    return sym;
                }
            }
            panic!("invalid huffman code");
        }
    }

    fn gunzip(gz: &[u8]) -> Vec<u8> {
        assert!(gz.len() >= 18);
        assert_eq!(&gz[..3], &[0x1f, 0x8b, 0x08]);
        let mut reader = BitReader {
            data: &gz[10..gz.len() - 8],
            pos: 0,
        };
        let mut out = Vec::new();
        loop {
            let bfinal = reader.read_lsb(1);
            let btype = reader.read_lsb(2);
            let (lit_dec, dist_dec) = match btype {
                1 => {
                    let mut lit_lengths = [0u8; 288];
                    for (s, slot) in lit_lengths.iter_mut().enumerate() {
                        *slot = fixed_lit_len_bits(s) as u8;
                    }
                    let dist_lengths = [5u8; 32];
                    (
                        HuffDecoder::from_lengths(&lit_lengths, 9),
                        HuffDecoder::from_lengths(&dist_lengths, 5),
                    )
                }
                2 => {
                    let hlit = reader.read_lsb(5) as usize + 257;
                    let hdist = reader.read_lsb(5) as usize + 1;
                    let hclen = reader.read_lsb(4) as usize + 4;
                    let mut cl_lengths = [0u8; 19];
                    for &sym in &CL_ORDER[..hclen] {
                        cl_lengths[sym] = reader.read_lsb(3) as u8;
                    }
                    let cl_dec = HuffDecoder::from_lengths(&cl_lengths, 7);
                    let mut combined = Vec::with_capacity(hlit + hdist);
                    while combined.len() < hlit + hdist {
                        let sym = cl_dec.decode(&mut reader);
                        match sym {
                            0..=15 => combined.push(sym as u8),
                            16 => {
                                let prev = *combined.last().expect("prev code length");
                                let rep = reader.read_lsb(2) as usize + 3;
                                combined.extend(std::iter::repeat_n(prev, rep));
                            }
                            17 => {
                                let rep = reader.read_lsb(3) as usize + 3;
                                combined.extend(std::iter::repeat_n(0u8, rep));
                            }
                            18 => {
                                let rep = reader.read_lsb(7) as usize + 11;
                                combined.extend(std::iter::repeat_n(0u8, rep));
                            }
                            _ => panic!("invalid cl sym"),
                        }
                    }
                    (
                        HuffDecoder::from_lengths(&combined[..hlit], 15),
                        HuffDecoder::from_lengths(&combined[hlit..hlit + hdist], 15),
                    )
                }
                _ => panic!("unsupported btype {btype}"),
            };
            loop {
                let sym = lit_dec.decode(&mut reader);
                if sym < 256 {
                    out.push(sym as u8);
                } else if sym == 256 {
                    break;
                } else {
                    let li = usize::from(sym - 257);
                    let extra = reader.read_lsb(usize::from(LEN_EXTRA[li])) as usize;
                    let length = usize::from(LEN_BASE[li]) + extra;
                    let di = usize::from(dist_dec.decode(&mut reader));
                    let dextra = reader.read_lsb(usize::from(DIST_EXTRA[di])) as usize;
                    let dist = usize::from(DIST_BASE[di]) + dextra;
                    for _ in 0..length {
                        let b = out[out.len() - dist];
                        out.push(b);
                    }
                }
            }
            if bfinal == 1 {
                break;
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
            compressed.len() * 3 < js.len(),
            "expected >3x dynamic gzip compression on guest.js ({} -> {})",
            js.len(),
            compressed.len()
        );
        assert_eq!(gunzip(&compressed), js);

        let css = include_str!("../../page/guest.css").as_bytes();
        let compressed_css =
            gzip_if_smaller(css).expect("guest.css compresses smaller than identity");
        assert_eq!(gunzip(&compressed_css), css);

        for sample in [
            Vec::new(),
            vec![42u8],
            (0u8..=255).collect::<Vec<_>>(),
            vec![b'A'; 1000],
            b"abc".repeat(20_000),
        ] {
            let gz = gzip(&sample);
            assert_eq!(gunzip(&gz), sample);
        }
    }

    #[test]
    fn accept_encoding_prefers_br_then_gzip_and_respects_q_values() {
        let mut ae = AcceptEncoding::default();
        ae.add("gzip, deflate, br");
        assert_eq!(ae.choose(true, true), Encoding::Brotli);
        assert_eq!(ae.choose(false, true), Encoding::Gzip);
        assert_eq!(ae.choose(false, false), Encoding::Identity);

        let mut no_gzip = AcceptEncoding::default();
        no_gzip.add("gzip;q=0, br;q=0.8");
        assert_eq!(no_gzip.choose(true, true), Encoding::Brotli);
        assert_eq!(no_gzip.choose(false, true), Encoding::Identity);

        let mut prefer_gzip = AcceptEncoding::default();
        prefer_gzip.add("br;q=0.4, gzip;q=0.9");
        assert_eq!(prefer_gzip.choose(true, true), Encoding::Gzip);
        assert_eq!(prefer_gzip.choose(true, false), Encoding::Brotli);

        let mut xgzip = AcceptEncoding::default();
        xgzip.add("x-gzip");
        assert_eq!(xgzip.choose(false, true), Encoding::Gzip);
    }
}
