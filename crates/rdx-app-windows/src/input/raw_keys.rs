//! Raw keyboard records to the codes the core's `platform_key` takes on Windows: the scan
//! code in the low 16 bits and bit 16 for an extended key (the E0 prefix), so that the
//! layout does not matter.
//!
//! The rules are the documented ones of `RAWKEYBOARD` and of the set-1 scan codes; no real
//! keyboard has been watched yet (the unit's probe injected its keys and swallowed them, so
//! that none reached the desktop, and raw input then saw none of them), so each rule is
//! written to be harmless where a keyboard does otherwise:
//! - a record without a scan code, with the overrun code, or with no virtual key (`0xff`) is
//!   no key. The last is how Windows marks the shifts a keyboard makes up around Print
//!   Screen and the navigation keys, and the second half of Pause;
//! - E0 2A and E0 36 are those made-up shifts whatever their virtual key says: a real Shift
//!   has no prefix;
//! - an E1 record is the first half of Pause (E1 1D 45), which the wire does not carry, and
//!   a record with scan code 45 right behind it is its second half and never Num Lock.
//!
//! A key the system repeats arrives as its make record again. It is passed on as a press:
//! the core takes a press of a key that is down for a repeat.

/// `RI_KEY_BREAK`: the key went up.
pub const BREAK: u16 = 1;
/// `RI_KEY_E0`: the scan code has the E0 prefix.
pub const E0: u16 = 2;
/// `RI_KEY_E1`: the scan code has the E1 prefix.
pub const E1: u16 = 4;
/// In a code for `platform_key`, the bit that says the key is an extended one.
pub const EXTENDED: u32 = 0x1_0000;

/// `KEYBOARD_OVERRUN_MAKE_CODE`: the keyboard lost keys, and this record names none.
const OVERRUN: u16 = 0xff;
/// The virtual key of a record that is no key.
const NO_VIRTUAL_KEY: u16 = 0xff;
const LEFT_SHIFT: u16 = 0x2a;
const RIGHT_SHIFT: u16 = 0x36;
/// Num Lock's scan code, and that of Pause's second half.
const NUM_LOCK: u16 = 0x45;

/// The fields of a `RAWKEYBOARD` that say which key moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawKey {
    pub make: u16,
    pub flags: u16,
    pub vkey: u16,
}

/// A key as the core's `platform_key` takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub code: u32,
    pub is_down: bool,
}

/// Reads a keyboard's records in order.
#[derive(Default)]
pub struct RawKeys {
    /// The record before this one had the E1 prefix.
    is_after_e1: bool,
}

impl RawKeys {
    /// The key a record names, or None for a record that names none.
    pub fn read(&mut self, key: RawKey) -> Option<Key> {
        let is_after_e1 = std::mem::replace(&mut self.is_after_e1, key.flags & E1 != 0);
        let is_extended = key.flags & E0 != 0;
        let is_no_key = key.flags & E1 != 0
            || key.make == 0
            || key.make == OVERRUN
            || key.vkey >= NO_VIRTUAL_KEY
            || (is_after_e1 && key.make == NUM_LOCK)
            || (is_extended && (key.make == LEFT_SHIFT || key.make == RIGHT_SHIFT));
        if is_no_key {
            return None;
        }
        let extended = if is_extended { EXTENDED } else { 0 };
        Some(Key {
            code: u32::from(key.make) | extended,
            is_down: key.flags & BREAK == 0,
        })
    }
}
