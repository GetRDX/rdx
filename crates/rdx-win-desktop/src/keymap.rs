//! USB HID keyboard usages to Windows set-1 scan codes for `SendInput`.
//!
//! Scan codes follow the physical key, so the host's own keyboard layout
//! decides the character, matching what a local keyboard would produce.

/// A set-1 scan code; `extended` keys carry the `E0` prefix (`KEYEVENTF_EXTENDEDKEY`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanCode {
    pub code: u16,
    pub extended: bool,
}

const fn plain(code: u16) -> Option<ScanCode> {
    Some(ScanCode {
        code,
        extended: false,
    })
}

const fn extended(code: u16) -> Option<ScanCode> {
    Some(ScanCode {
        code,
        extended: true,
    })
}

const LETTERS: [u16; 26] = [
    0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19,
    0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
];
const DIGITS: [u16; 10] = [0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b];
const F1_TO_F12: [u16; 12] = [
    0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58,
];
const F13_TO_F24: [u16; 12] = [
    0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x76,
];
/// Keypad 1 through 9, then 0 (HID usages 0x59..=0x62).
const KEYPAD_DIGITS: [u16; 10] = [0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49, 0x52];

/// Returns `None` for usages Windows cannot inject as a single scan code
/// (for example Pause, whose make sequence starts with `E1`).
pub fn scan_code(usage: u16) -> Option<ScanCode> {
    match usage {
        0x04..=0x1d => plain(LETTERS[usize::from(usage - 0x04)]),
        0x1e..=0x27 => plain(DIGITS[usize::from(usage - 0x1e)]),
        0x3a..=0x45 => plain(F1_TO_F12[usize::from(usage - 0x3a)]),
        0x59..=0x62 => plain(KEYPAD_DIGITS[usize::from(usage - 0x59)]),
        0x68..=0x73 => plain(F13_TO_F24[usize::from(usage - 0x68)]),
        0x28 => plain(0x1c),
        0x29 => plain(0x01),
        0x2a => plain(0x0e),
        0x2b => plain(0x0f),
        0x2c => plain(0x39),
        0x2d => plain(0x0c),
        0x2e => plain(0x0d),
        0x2f => plain(0x1a),
        0x30 => plain(0x1b),
        0x31 | 0x32 => plain(0x2b),
        0x33 => plain(0x27),
        0x34 => plain(0x28),
        0x35 => plain(0x29),
        0x36 => plain(0x33),
        0x37 => plain(0x34),
        0x38 => plain(0x35),
        0x39 => plain(0x3a),
        0x46 => extended(0x37),
        0x47 => plain(0x46),
        0x49 => extended(0x52),
        0x4a => extended(0x47),
        0x4b => extended(0x49),
        0x4c => extended(0x53),
        0x4d => extended(0x4f),
        0x4e => extended(0x51),
        0x4f => extended(0x4d),
        0x50 => extended(0x4b),
        0x51 => extended(0x50),
        0x52 => extended(0x48),
        0x53 => extended(0x45),
        0x54 => extended(0x35),
        0x55 => plain(0x37),
        0x56 => plain(0x4a),
        0x57 => plain(0x4e),
        0x58 => extended(0x1c),
        0x63 => plain(0x53),
        0x64 => plain(0x56),
        0x65 => extended(0x5d),
        0x67 => plain(0x59),
        0xe0 => plain(0x1d),
        0xe1 => plain(0x2a),
        0xe2 => plain(0x38),
        0xe3 => extended(0x5b),
        0xe4 => extended(0x1d),
        0xe5 => plain(0x36),
        0xe6 => extended(0x38),
        0xe7 => extended(0x5c),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_keys_have_scan_codes() {
        let letter_a = scan_code(0x04).unwrap();
        assert_eq!((letter_a.code, letter_a.extended), (0x1e, false));
        assert_eq!(scan_code(0x1d).unwrap().code, 0x2c);
        assert_eq!(scan_code(0x27).unwrap().code, 0x0b);
        for (usage, code) in [
            (0x2d, 0x0c),
            (0x2e, 0x0d),
            (0x2f, 0x1a),
            (0x30, 0x1b),
            (0x31, 0x2b),
            (0x33, 0x27),
            (0x34, 0x28),
            (0x35, 0x29),
            (0x36, 0x33),
            (0x37, 0x34),
            (0x38, 0x35),
            (0x39, 0x3a),
            (0x64, 0x56),
        ] {
            assert_eq!(scan_code(usage), plain(code), "usage {usage:#x}");
        }
    }

    #[test]
    fn function_keys_cover_f1_to_f24() {
        assert_eq!(scan_code(0x3a), plain(0x3b));
        assert_eq!(scan_code(0x43), plain(0x44));
        assert_eq!(scan_code(0x44), plain(0x57));
        assert_eq!(scan_code(0x45), plain(0x58));
        assert_eq!(scan_code(0x68), plain(0x64));
        assert_eq!(scan_code(0x73), plain(0x76));
    }

    #[test]
    fn navigation_cluster_and_right_modifiers_are_extended() {
        for (usage, code) in [
            (0x46, 0x37),
            (0x49, 0x52),
            (0x4a, 0x47),
            (0x4b, 0x49),
            (0x4c, 0x53),
            (0x4d, 0x4f),
            (0x4e, 0x51),
            (0x4f, 0x4d),
            (0x50, 0x4b),
            (0x51, 0x50),
            (0x52, 0x48),
            (0x53, 0x45),
            (0x54, 0x35),
            (0x58, 0x1c),
            (0x65, 0x5d),
            (0xe3, 0x5b),
            (0xe4, 0x1d),
            (0xe6, 0x38),
            (0xe7, 0x5c),
        ] {
            assert_eq!(scan_code(usage), extended(code), "usage {usage:#x}");
        }
        for usage in [0xe0, 0xe1, 0xe2, 0xe5] {
            assert!(!scan_code(usage).unwrap().extended, "usage {usage:#x}");
        }
    }

    #[test]
    fn keypad_digits_use_their_own_scan_codes() {
        assert_eq!(scan_code(0x59), plain(0x4f));
        assert_eq!(scan_code(0x61), plain(0x49));
        assert_eq!(scan_code(0x62), plain(0x52));
        assert_eq!(scan_code(0x63), plain(0x53));
        assert_eq!(scan_code(0x55), plain(0x37));
    }

    #[test]
    fn keys_without_a_single_scan_code_are_unsupported() {
        assert_eq!(scan_code(0x48), None, "Pause needs an E1 sequence");
        assert_eq!(scan_code(0x00), None);
        assert_eq!(scan_code(0x66), None);
        assert_eq!(scan_code(0x74), None);
    }

    #[test]
    fn every_accepted_usage_maps_to_a_nonzero_code() {
        for usage in (0x04..=0x73).chain(0xe0..=0xe7) {
            if let Some(scan) = scan_code(usage) {
                assert_ne!(scan.code, 0, "usage {usage:#x}");
            }
        }
    }
}
