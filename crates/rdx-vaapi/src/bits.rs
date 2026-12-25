//! Bits of an H.264 NAL unit: fixed-width fields and Exp-Golomb codes (ITU-T H.264 7.2, 9.1),
//! and the emulation prevention bytes that keep a start code out of a unit's payload (7.4.1).

use crate::error::StreamError;

/// What a header that ends before its last field reads as.
const TRUNCATED: StreamError = StreamError::NeedsKeyFrame("a header ends early");
/// An Exp-Golomb code with more leading zeros than a 32-bit value has.
const OVERLONG: StreamError = StreamError::NeedsKeyFrame("a header holds an overlong code");

/// Writes the RBSP of a NAL unit, header byte included, without emulation prevention.
#[derive(Default)]
pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    /// Bits used in the last byte; 0 when it is full or there is none.
    used: u8,
}

impl BitWriter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The low `count` bits of `value`, most significant first. `count` is at most 32.
    pub(crate) fn bits(&mut self, value: u32, count: u8) {
        debug_assert!(count <= 32);
        for shift in (0..count).rev() {
            self.push((value >> shift) & 1 == 1);
        }
    }

    pub(crate) fn flag(&mut self, value: bool) {
        self.push(value);
    }

    /// ue(v).
    pub(crate) fn ue(&mut self, value: u32) {
        self.code(u64::from(value));
    }

    /// se(v).
    pub(crate) fn se(&mut self, value: i32) {
        let magnitude = u64::from(value.unsigned_abs());
        self.code(2 * magnitude - u64::from(value > 0));
    }

    /// The Exp-Golomb code of codeNum `code_num` (9.1).
    fn code(&mut self, code_num: u64) {
        let code = code_num + 1;
        let length = 64 - code.leading_zeros() as u8;
        for _ in 1..length {
            self.push(false);
        }
        for shift in (0..length).rev() {
            self.push((code >> shift) & 1 == 1);
        }
    }

    /// rbsp_trailing_bits: a one, then zeros to the byte boundary.
    pub(crate) fn trailing(&mut self) {
        self.push(true);
        self.used = 0;
    }

    /// The bytes written, a last partial byte padded with zeros.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn push(&mut self, bit: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if bit {
            let last = self.bytes.len() - 1;
            self.bytes[last] |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) % 8;
    }
}

/// `unit` with an emulation prevention byte (0x03) after every two zero bytes that a byte of
/// 0x00 to 0x03 follows, and after two zero bytes that end it (7.4.1, 7.4.1.1). The encoder's
/// driver escapes what it sends; the tests escape the units they build to read them as they
/// travel.
#[cfg(test)]
pub(crate) fn escape(unit: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(unit.len() + unit.len() / 64 + 1);
    let mut zeros = 0;
    for &byte in unit {
        if zeros >= 2 && byte <= 3 {
            escaped.push(3);
            zeros = 0;
        }
        escaped.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    if zeros >= 2 {
        escaped.push(3);
    }
    escaped
}

/// Reads a NAL unit as it travels, emulation prevention bytes included, and counts positions
/// in the unescaped bits, as VA-API's slice data offset is counted.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// The next byte of `data` to load.
    next: usize,
    current: u8,
    /// Bits of `current` not read yet.
    left: u8,
    /// Zero bytes loaded in a row.
    zeros: u8,
    /// Unescaped bits read.
    read: usize,
    /// Emulation prevention bytes (0x03) skipped so far.
    emu_prev_skipped: u32,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next: 0,
            current: 0,
            left: 0,
            zeros: 0,
            read: 0,
            emu_prev_skipped: 0,
        }
    }

    /// Skips `count` bits.
    pub(crate) fn skip(&mut self, mut count: usize) -> Result<(), StreamError> {
        while count > 0 {
            let step = count.min(32) as u8;
            let _ = self.bits(step)?;
            count -= usize::from(step);
        }
        Ok(())
    }

    /// Aligns to the next byte boundary by reading any remaining bits in the current byte.
    pub(crate) fn byte_align(&mut self) -> Result<(), StreamError> {
        if self.left > 0 {
            let _ = self.bits(self.left)?;
        }
        Ok(())
    }

    /// Emulation prevention bytes skipped while reading so far.
    pub(crate) fn emu_prev_skipped(&self) -> u32 {
        self.emu_prev_skipped
    }

    /// Raw byte offset in `data` corresponding to the current byte-aligned position.
    pub(crate) fn raw_byte_position(&self) -> usize {
        if self.left == 0 {
            self.next
        } else {
            self.next.saturating_sub(1)
        }
    }

    /// `count` bits, at most 32.
    pub(crate) fn bits(&mut self, count: u8) -> Result<u32, StreamError> {
        debug_assert!(count <= 32);
        let mut value = 0u64;
        for _ in 0..count {
            value = (value << 1) | u64::from(self.bit()?);
        }
        Ok(value as u32)
    }

    pub(crate) fn flag(&mut self) -> Result<bool, StreamError> {
        self.bit()
    }

    /// ue(v).
    pub(crate) fn ue(&mut self) -> Result<u32, StreamError> {
        let mut leading = 0u8;
        while !self.bit()? {
            leading += 1;
            if leading > 31 {
                return Err(OVERLONG);
            }
        }
        let suffix = u64::from(self.bits(leading)?);
        Ok(((1u64 << leading) - 1 + suffix) as u32)
    }

    /// se(v).
    pub(crate) fn se(&mut self) -> Result<i32, StreamError> {
        let code = i64::from(self.ue()?);
        let value = if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        };
        Ok(value as i32)
    }

    /// ue(v) that must not exceed `max`.
    pub(crate) fn ue_max(&mut self, max: u32) -> Result<u32, StreamError> {
        match self.ue()? {
            value if value <= max => Ok(value),
            _ => Err(StreamError::NeedsKeyFrame("a header field is out of range")),
        }
    }

    /// Unescaped bits read so far, the NAL header's included.
    pub(crate) fn position(&self) -> usize {
        self.read
    }

    /// more_rbsp_data() (7.2): whether anything but the stop bit and the zeros after it is left.
    pub(crate) fn more_data(&self) -> bool {
        let Some(last) = self.data.iter().rposition(|&byte| byte != 0) else {
            return false;
        };
        let stop_bit = last * 8 + 7 - self.data[last].trailing_zeros() as usize;
        let at = if self.left == 0 {
            self.next * 8
        } else {
            (self.next - 1) * 8 + usize::from(8 - self.left)
        };
        at < stop_bit
    }

    fn bit(&mut self) -> Result<bool, StreamError> {
        if self.left == 0 {
            self.load()?;
        }
        self.left -= 1;
        self.read += 1;
        Ok((self.current >> self.left) & 1 == 1)
    }

    fn load(&mut self) -> Result<(), StreamError> {
        let mut byte = *self.data.get(self.next).ok_or(TRUNCATED)?;
        self.next += 1;
        if self.zeros >= 2 && byte == 3 {
            self.emu_prev_skipped += 1;
            byte = *self.data.get(self.next).ok_or(TRUNCATED)?;
            self.next += 1;
            self.zeros = 0;
        }
        self.zeros = if byte == 0 {
            self.zeros.saturating_add(1)
        } else {
            0
        };
        self.current = byte;
        self.left = 8;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exp-Golomb codes of H.264 Table 9-2 and 9-3, as bit strings.
    const UE: [(u32, &str); 6] = [
        (0, "1"),
        (1, "010"),
        (2, "011"),
        (3, "00100"),
        (6, "00111"),
        (7, "0001000"),
    ];
    const SE: [(i32, &str); 5] = [
        (0, "1"),
        (1, "010"),
        (-1, "011"),
        (2, "00100"),
        (-3, "00111"),
    ];

    fn packed(bit_string: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; bit_string.len().div_ceil(8)];
        for (index, bit) in bit_string.bytes().enumerate() {
            if bit == b'1' {
                bytes[index / 8] |= 0x80 >> (index % 8);
            }
        }
        bytes
    }

    #[test]
    fn exp_golomb_codes_match_the_standard_tables_both_ways() {
        for (value, code) in UE {
            let mut writer = BitWriter::new();
            writer.ue(value);
            assert_eq!(writer.into_bytes(), packed(code), "ue({value})");
            let bytes = packed(code);
            let mut reader = BitReader::new(&bytes);
            assert_eq!(reader.ue(), Ok(value), "ue({value})");
            assert_eq!(reader.position(), code.len());
        }
        for (value, code) in SE {
            let mut writer = BitWriter::new();
            writer.se(value);
            assert_eq!(writer.into_bytes(), packed(code), "se({value})");
            let bytes = packed(code);
            assert_eq!(BitReader::new(&bytes).se(), Ok(value), "se({value})");
        }
    }

    #[test]
    fn the_largest_codes_round_trip_and_a_longer_one_is_refused() {
        let mut writer = BitWriter::new();
        writer.ue(u32::MAX - 1);
        writer.se(i32::MIN + 1);
        writer.se(i32::MAX);
        // Long runs of zero bits: read back as a unit travels, escaped.
        let bytes = escape(&writer.into_bytes());
        let mut reader = BitReader::new(&bytes);
        assert_eq!(reader.ue(), Ok(u32::MAX - 1));
        assert_eq!(reader.se(), Ok(i32::MIN + 1));
        assert_eq!(reader.se(), Ok(i32::MAX));

        let overlong = [0, 0, 0, 0, 0x80];
        assert_eq!(BitReader::new(&overlong).ue(), Err(OVERLONG));
    }

    #[test]
    fn a_header_that_ends_early_needs_a_key_frame() {
        let mut reader = BitReader::new(&[0xff]);
        assert_eq!(reader.bits(8), Ok(0xff));
        assert_eq!(reader.flag(), Err(TRUNCATED));
        assert_eq!(BitReader::new(&[0x00]).ue(), Err(TRUNCATED));
    }

    #[test]
    fn the_reader_skips_emulation_prevention_bytes_and_counts_unescaped_bits() {
        let raw = [0x65, 0, 0, 1, 0, 0, 0, 0x80];
        let escaped = [0x65, 0, 0, 3, 1, 0, 0, 3, 0, 0x80];
        assert_eq!(escape(&raw), escaped);
        let mut reader = BitReader::new(&escaped);
        for byte in raw {
            assert_eq!(reader.bits(8), Ok(u32::from(byte)));
        }
        assert_eq!(reader.position(), raw.len() * 8);
    }

    #[test]
    fn fields_are_written_most_significant_bit_first_across_bytes() {
        let mut writer = BitWriter::new();
        writer.bits(0b101, 3);
        writer.bits(0x1ff, 9);
        writer.flag(true);
        writer.trailing();
        assert_eq!(writer.into_bytes(), [0b1011_1111, 0b1111_1100]);

        let mut aligned = BitWriter::new();
        aligned.bits(0xab, 8);
        aligned.trailing();
        assert_eq!(aligned.into_bytes(), [0xab, 0x80]);
    }

    #[test]
    fn long_zero_runs_saturate_counter_without_overflow_and_still_unescape() {
        let mut payload = vec![0u8; 300];
        payload.extend_from_slice(&[0x03, 0x01]);
        let mut reader = BitReader::new(&payload);
        for _ in 0..300 {
            assert_eq!(reader.bits(8), Ok(0));
        }
        // Emulation prevention byte 0x03 after >=256 zero bytes must still be skipped.
        assert_eq!(reader.bits(8), Ok(0x01));
        assert_eq!(reader.emu_prev_skipped(), 1);
    }
}
