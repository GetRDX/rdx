//! The codes a virtual pointer and keyboard take: evdev's, which wlroots passes on as a real
//! device's.

use rdx_input::{Button, PhysicalKey};

/// `BTN_LEFT`, `BTN_RIGHT` and `BTN_MIDDLE` (linux/input-event-codes.h).
pub fn button_code(button: Button) -> u32 {
    match button {
        Button::Primary => 0x110,
        Button::Secondary => 0x111,
        Button::Middle => 0x112,
        Button::Back => 0x113,
        Button::Forward => 0x114,
    }
}

/// The evdev code of a key the wire names by its HID usage: the reverse of the table the
/// Linux viewer maps its keys with, plus the wire usages that share an evdev code or are
/// omitted from the viewer table (`0x32` Non-US Hash -> `KEY_BACKSLASH` 43, `0x66` Power ->
/// `KEY_POWER` 116).
pub fn key_code(key: PhysicalKey) -> Option<u32> {
    rdx_input::viewer::linux_evdev_code(key)
        .map(u32::from)
        .or_else(|| match key.usage() {
            0x32 => Some(43),  // KEY_BACKSLASH (Non-US Hash shares evdev 43)
            0x66 => Some(116), // KEY_POWER
            _ => None,
        })
}

/// The wheel's travel a step stands for, as the X11 host reads it, and the most steps one
/// wheel packet may make.
pub const PIXELS_PER_STEP: i32 = 40;
pub const MAX_STEPS: i32 = 8;

/// Whole steps of `delta`, carrying what is left over in `remainder`.
pub fn scroll_steps(remainder: &mut i32, delta: i16) -> i32 {
    let total = *remainder + i32::from(delta);
    *remainder = total % PIXELS_PER_STEP;
    (total / PIXELS_PER_STEP).clamp(-MAX_STEPS, MAX_STEPS)
}

/// The modifier state a virtual keyboard has to tell the compositor itself: wlroots takes a
/// virtual key without updating its modifiers, which change only by the keyboard's own
/// `modifiers` request. The masks are xkb's core modifiers, whose places every keymap keeps
/// (Shift 0, Lock 1, Control 2, Mod1 3, Mod2 4, Mod3 5, Mod4 6, Mod5 7).
#[derive(Debug, Default)]
pub struct Modifiers {
    /// Each held modifier key's evdev code and the mask it holds down.
    held: Vec<(u32, u32)>,
    locked: u32,
    /// The mask the right Alt key holds: Mod5 where the keymap makes it the third level's
    /// shift (AltGr), Mod1 otherwise.
    right_alt: u32,
}

const SHIFT: u32 = 1;
const LOCK: u32 = 1 << 1;
const CONTROL: u32 = 1 << 2;
const MOD1: u32 = 1 << 3;
const MOD2: u32 = 1 << 4;
const MOD4: u32 = 1 << 6;
const MOD5: u32 = 1 << 7;

impl Modifiers {
    /// The state for a keyboard given `keymap`, xkb's text of it.
    pub fn for_keymap(keymap: &str) -> Self {
        let is_alt_gr = keymap.split("key <RALT>").skip(1).any(|rest| {
            rest.split("};")
                .next()
                .is_some_and(|key| key.contains("ISO_Level3_Shift"))
        });
        Self {
            held: Vec::new(),
            locked: 0,
            right_alt: if is_alt_gr { MOD5 } else { MOD1 },
        }
    }

    /// Takes the key of evdev code `code` going down or up, and gives the depressed and
    /// locked masks to send where they changed.
    pub fn key(&mut self, code: u32, down: bool) -> Option<(u32, u32)> {
        let before = (self.depressed(), self.locked);
        let mask = match code {
            42 | 54 => SHIFT,
            29 | 97 => CONTROL,
            56 => MOD1,
            100 => self.right_alt,
            125 | 126 => MOD4,
            58 => LOCK,
            69 => MOD2,
            _ => return None,
        };
        let is_held = self.held.iter().any(|(held, _)| *held == code);
        if down && !is_held {
            self.held.push((code, mask));
            if matches!(code, 58 | 69) {
                self.locked ^= mask;
            }
        } else if !down {
            self.held.retain(|(held, _)| *held != code);
        }
        let after = (self.depressed(), self.locked);
        (after != before).then_some(after)
    }

    fn depressed(&self) -> u32 {
        self.held.iter().fold(0, |mask, (_, held)| mask | held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key the Linux viewer sends maps back to its own evdev code, and the wheel keeps
    /// what does not make a step for the next packet.
    #[test]
    fn keys_go_back_to_their_evdev_codes_and_the_wheel_keeps_its_fraction() {
        for code in 0u16..=255 {
            if let Some(key) = rdx_input::viewer::linux_key_usage(code) {
                let back = key_code(key).unwrap();
                // Backslash and Non-US Hash share code 43; the wire sends Backslash.
                assert_eq!(back, u32::from(code), "evdev {code}");
            }
        }
        let a = PhysicalKey::new(0x04).unwrap();
        assert_eq!(key_code(a), Some(30));
        // Every HID wire usage admitted by PhysicalKey::new maps to an evdev code, including
        // 0x32 (Non-US Hash -> KEY_BACKSLASH 43) and 0x66 (Power -> KEY_POWER 116).
        assert_eq!(key_code(PhysicalKey::new(0x32).unwrap()), Some(43));
        assert_eq!(key_code(PhysicalKey::new(0x66).unwrap()), Some(116));
        for usage in (0x04u16..=0x73).chain(0xe0..=0xe7) {
            let key = PhysicalKey::new(usage).unwrap();
            assert!(
                key_code(key).is_some(),
                "wire HID usage {usage:#x} must map to an evdev keycode"
            );
        }
        let mut remainder = 0;
        assert_eq!(scroll_steps(&mut remainder, 30), 0);
        assert_eq!(scroll_steps(&mut remainder, 30), 1);
        assert_eq!(remainder, 20);
        assert_eq!(scroll_steps(&mut remainder, -2000), -MAX_STEPS);
        assert_eq!(button_code(Button::Primary), 0x110);
        assert_eq!(button_code(Button::Secondary), 0x111);
        assert_eq!(button_code(Button::Middle), 0x112);
        assert_eq!(button_code(Button::Back), 0x113);
        assert_eq!(button_code(Button::Forward), 0x114);
    }

    /// Shift, Control, Alt and Super are told as held while their key is down and gone once
    /// it is up, Caps Lock and Num Lock lock and unlock on each press, other keys change
    /// nothing, and the right Alt is AltGr only where the keymap says so.
    #[test]
    fn the_modifiers_follow_the_keys_as_the_compositor_will_not() {
        let us = "key <RALT> { [ Alt_R, Meta_R ] };";
        let mut state = Modifiers::for_keymap(us);
        assert_eq!(state.key(30, true), None, "a");
        assert_eq!(state.key(42, true), Some((SHIFT, 0)));
        assert_eq!(state.key(30, true), None);
        assert_eq!(state.key(29, true), Some((SHIFT | CONTROL, 0)));
        assert_eq!(state.key(42, false), Some((CONTROL, 0)));
        assert_eq!(state.key(29, false), Some((0, 0)));
        assert_eq!(state.key(29, false), None, "an up without a down");
        assert_eq!(state.key(125, true), Some((MOD4, 0)));
        assert_eq!(state.key(125, false), Some((0, 0)));
        assert_eq!(state.key(100, true), Some((MOD1, 0)));
        assert_eq!(state.key(100, false), Some((0, 0)));
        // Both shifts down: one let go leaves Shift held.
        state.key(42, true);
        state.key(54, true);
        assert_eq!(state.key(42, false), None);
        assert_eq!(state.key(54, false), Some((0, 0)));
        assert_eq!(state.key(58, true), Some((LOCK, LOCK)));
        assert_eq!(state.key(58, false), Some((0, LOCK)));
        assert_eq!(state.key(58, true), Some((LOCK, 0)));
        assert_eq!(state.key(58, false), Some((0, 0)));
        assert_eq!(state.key(69, true), Some((MOD2, MOD2)));
        let de = "key <RALT> {\n type= \"TWO_LEVEL\",\n symbols[1]= [ ISO_Level3_Shift, Multi_key ]\n };";
        let mut state = Modifiers::for_keymap(de);
        assert_eq!(state.key(100, true), Some((MOD5, 0)));
        assert_eq!(state.key(56, true), Some((MOD5 | MOD1, 0)));
    }
}
