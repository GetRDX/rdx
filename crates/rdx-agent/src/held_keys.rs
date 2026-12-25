//! The keys a driver pressed and the host was sent, which every driver keeps for the viewer's
//! release chords: pressing Escape with any configured release-chord modifier combination
//! (`Control+Alt+Shift`, `Control+Alt`, `Control+Shift`, or `Alt+Shift`) makes the core give
//! input up, so no driver ever sends one.

use crate::driver::{DriverError, DriverErrorKind};

const ESCAPE: u16 = 0x29;
const CONTROLS: [u16; 2] = [0xe0, 0xe4];
const SHIFTS: [u16; 2] = [0xe1, 0xe5];
const ALTS: [u16; 2] = [0xe2, 0xe6];
const METAS: [u16; 2] = [0xe3, 0xe7];

#[derive(Debug, Default)]
pub struct HeldKeys {
    held: Vec<u16>,
}

impl HeldKeys {
    /// Refuses any key press that would trigger a viewer release chord with what is held.
    pub fn check(&self, usage: u16, is_down: bool) -> Result<(), DriverError> {
        if let Some(chord) = release_chord_name(&self.held, usage, is_down) {
            return Err(DriverError::new(
                DriverErrorKind::Invalid,
                format!(
                    "{chord} is a viewer release chord: it gives input up and is never sent to \
                     the host."
                ),
            ));
        }
        Ok(())
    }

    /// What became of a key the driver was asked for. A key comes up whether or not its
    /// release reached the host; only one the host was sent stays down.
    pub fn settle(&mut self, usage: u16, is_down: bool, is_sent: bool) {
        if !is_down {
            self.held.retain(|held| *held != usage);
        } else if is_sent && !self.held.contains(&usage) {
            self.held.push(usage);
        }
    }

    /// The session is gone, and every key with it.
    pub fn clear(&mut self) {
        self.held.clear();
    }
}

/// Which viewer release chord pressing `usage` with `held` down would trigger (whichever side
/// of the keyboard each modifier is on), matching every `rdx_input::viewer::ReleaseChord`
/// variant so headed mode cannot lose its input lease under non-default `ShortcutKeys`.
fn release_chord_name(held: &[u16], usage: u16, is_down: bool) -> Option<&'static str> {
    if usage != ESCAPE || !is_down {
        return None;
    }
    let is_held = |usages: &[u16]| held.iter().any(|held_usage| usages.contains(held_usage));
    let control = is_held(&CONTROLS);
    let alt = is_held(&ALTS);
    let shift = is_held(&SHIFTS);
    let meta = is_held(&METAS);
    if control && alt && shift {
        Some("Control+Alt+Shift+Escape")
    } else if !meta && control && alt {
        Some("Control+Alt+Escape")
    } else if !meta && control && shift {
        Some("Control+Shift+Escape")
    } else if !meta && alt && shift {
        Some("Alt+Shift+Escape")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use rdx_input::viewer::{KeyboardState, ModifierSwap, Platform, ReleaseChord};
    use rdx_input::{KeyTransition, Message, PhysicalKey};

    use super::{release_chord_name, HeldKeys, ESCAPE};

    #[test]
    fn every_release_chord_variant_is_blocked_whichever_side_its_modifiers_are_on() {
        let (left_ctrl, left_shift, left_alt, left_meta) = (0xe0, 0xe1, 0xe2, 0xe3);
        let (right_ctrl, right_shift, right_alt, right_meta) = (0xe4, 0xe5, 0xe6, 0xe7);
        let blocked: [&[u16]; 8] = [
            // Standard (Control+Alt+Shift)
            &[left_ctrl, left_alt, left_shift],
            &[right_ctrl, left_alt, right_shift],
            &[right_ctrl, right_alt, right_shift, 0x04],
            &[left_ctrl, left_alt, left_shift, left_meta],
            // ControlAlt, ControlShift, AltShift (both modifier sides)
            &[left_ctrl, left_alt],
            &[right_ctrl, right_alt],
            &[left_ctrl, right_shift],
            &[right_alt, left_shift],
        ];
        for held in blocked {
            assert!(
                release_chord_name(held, ESCAPE, true).is_some(),
                "{held:x?}"
            );
            assert!(
                release_chord_name(held, ESCAPE, false).is_none(),
                "{held:x?} up"
            );
            assert!(
                release_chord_name(held, 0x04, true).is_none(),
                "{held:x?} a"
            );
        }
        // Single modifiers, plain Escape, and two-modifier chords with Meta held do not match
        // any viewer ReleaseChord.
        let allowed: [&[u16]; 7] = [
            &[],
            &[left_ctrl],
            &[right_alt],
            &[left_shift],
            &[left_ctrl, left_alt, left_meta],
            &[left_ctrl, left_shift, left_meta],
            &[right_alt, right_shift, right_meta],
        ];
        for held in allowed {
            assert!(
                release_chord_name(held, ESCAPE, true).is_none(),
                "{held:x?}"
            );
        }
    }

    #[test]
    fn held_keys_blocks_every_chord_that_drops_keyboard_state_input_lease() {
        let variants = [
            (ReleaseChord::ControlAltShift, &[0xe0u16, 0xe2, 0xe1][..]),
            (ReleaseChord::ControlAlt, &[0xe0, 0xe2]),
            (ReleaseChord::ControlShift, &[0xe4, 0xe5]),
            (ReleaseChord::AltShift, &[0xe6, 0xe1]),
        ];
        for (chord, modifiers) in variants {
            let mut keyboard = KeyboardState::new(Platform::Macos);
            keyboard.set_release_chord(chord);
            let mut held = HeldKeys::default();
            let swap = ModifierSwap::new(Platform::Macos, Some(Platform::Macos), false);
            for &modifier in modifiers {
                assert!(held.check(modifier, true).is_ok());
                held.settle(modifier, true, true);
                let _ = keyboard.key(
                    PhysicalKey::new(modifier).unwrap(),
                    KeyTransition::Down,
                    false,
                    swap,
                );
            }
            let messages = keyboard.key(
                PhysicalKey::new(ESCAPE).unwrap(),
                KeyTransition::Down,
                false,
                swap,
            );
            assert_eq!(messages, vec![Message::Release], "{chord:?}");
            assert!(
                held.check(ESCAPE, true).is_err(),
                "{chord:?} must be refused by HeldKeys"
            );
        }
    }
}
