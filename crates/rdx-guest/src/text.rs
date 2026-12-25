//! The same alphabet and trailing-bit rule as an RDX invitation.

const BASE32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub(crate) fn encode(bytes: &[u8]) -> String {
    let mut text = vec![0u8; (bytes.len() * 8).div_ceil(5)];
    let mut length = 0;
    let mut accumulator = 0u16;
    let mut bits = 0;
    for byte in bytes {
        accumulator = (accumulator << 8) | u16::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text[length] = BASE32[usize::from((accumulator >> bits) & 31)];
            length += 1;
        }
        accumulator &= (1 << bits) - 1;
    }
    if bits > 0 {
        text[length] = BASE32[usize::from(accumulator << (5 - bits))];
        length += 1;
    }
    debug_assert_eq!(length, text.len());
    String::from_utf8(text).expect("the base32 alphabet is ASCII")
}

pub(crate) fn decode_exact(text: &[u8], record: &mut [u8]) -> Result<(), ()> {
    let mut accumulator = 0u16;
    let mut bits = 0;
    let mut length = 0;
    for byte in text {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return Err(()),
        };
        accumulator = (accumulator << 5) | u16::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            let Some(slot) = record.get_mut(length) else {
                return Err(());
            };
            *slot = (accumulator >> bits) as u8;
            length += 1;
            accumulator &= (1 << bits) - 1;
        }
    }
    if bits >= 5 || accumulator != 0 || length != record.len() {
        return Err(());
    }
    Ok(())
}
