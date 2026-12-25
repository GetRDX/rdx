//! Which key press the remote computer reads as one of its clipboard commands, and how long
//! a paste is held while the clipboard syncs.

use super::Platform;
use crate::PhysicalKey;
use std::time::Duration;

/// A key press the remote computer reads as one of its clipboard commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardChord {
    Copy,
    Cut,
    Paste,
}

/// Most input messages a viewer holds behind a paste key: sent at once, they stay below the
/// 32 control packets a host tolerates.
pub const PASTE_HOLD_LIMIT: usize = 16;
/// Longest a paste key waits for this computer's text to reach the host.
pub const PASTE_HOLD_AT_MOST: Duration = Duration::from_millis(1_000);

/// The chord `key` is on `host` as it goes down, with `held` the keys down on the host's side
/// (the swap applied, `key` itself may be among them). The host's primary modifier must be
/// held: Command on a macOS host, Control on the others. Shift may be held, Alt and the other
/// primary modifier may not. Callers pass only presses, since a repeat is never a chord. No
/// chord for a host whose platform is unknown.
pub fn clipboard_chord(
    host: Option<Platform>,
    held: impl IntoIterator<Item = PhysicalKey>,
    key: PhysicalKey,
) -> Option<ClipboardChord> {
    const CONTROL: [u16; 2] = [0xe0, 0xe4];
    const COMMAND: [u16; 2] = [0xe3, 0xe7];
    const ALT: [u16; 2] = [0xe2, 0xe6];
    let (primary, other) = match host? {
        Platform::Macos => (COMMAND, CONTROL),
        Platform::Windows | Platform::Linux => (CONTROL, COMMAND),
    };
    let chord = match key.usage() {
        0x06 => ClipboardChord::Copy,
        0x1b => ClipboardChord::Cut,
        0x19 => ClipboardChord::Paste,
        _ => return None,
    };
    let mut has_primary = false;
    for usage in held.into_iter().map(PhysicalKey::usage) {
        if other.contains(&usage) || ALT.contains(&usage) {
            return None;
        }
        has_primary |= primary.contains(&usage);
    }
    has_primary.then_some(chord)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        viewer::{KeyboardState, ModifierSwap},
        Action, KeyTransition, Message,
    };

    const TABLE: &str = include_str!("../../tests/fixtures/clipboard_chords.json");

    fn table() -> serde_json::Value {
        serde_json::from_str(TABLE).unwrap()
    }

    fn platform(name: &serde_json::Value) -> Option<Platform> {
        match name.as_str() {
            Some("macos") => Some(Platform::Macos),
            Some("windows") => Some(Platform::Windows),
            Some("linux") => Some(Platform::Linux),
            None => None,
            Some(other) => panic!("the table names an unknown host {other}"),
        }
    }

    fn usage(value: &serde_json::Value) -> PhysicalKey {
        PhysicalKey::new(u16::try_from(value.as_u64().unwrap()).unwrap()).unwrap()
    }

    #[test]
    fn every_case_of_the_shared_chord_table_is_the_chord_its_host_reads() {
        let table = table();
        assert_eq!(table["schema"], 1);
        for case in table["cases"].as_array().unwrap() {
            let held = case["held"].as_array().unwrap().iter().map(usage);
            let chord = match case["chord"].as_str() {
                Some("copy") => Some(ClipboardChord::Copy),
                Some("cut") => Some(ClipboardChord::Cut),
                Some("paste") => Some(ClipboardChord::Paste),
                None => None,
                Some(other) => panic!("the table names an unknown chord {other}"),
            };
            assert_eq!(
                clipboard_chord(platform(&case["host"]), held, usage(&case["key"])),
                chord,
                "{case}"
            );
        }
    }

    #[test]
    fn the_paste_hold_limits_are_the_shared_tables() {
        let table = table();
        assert_eq!(table["hold_limit"], PASTE_HOLD_LIMIT);
        assert_eq!(
            table["hold_at_most_ms"],
            u64::try_from(PASTE_HOLD_AT_MOST.as_millis()).unwrap()
        );
    }

    #[test]
    fn control_c_toward_a_mac_is_its_copy_only_when_the_swap_sends_command() {
        let control = PhysicalKey::new(0xe0).unwrap();
        let c = PhysicalKey::new(0x06).unwrap();
        for (enabled, chord) in [(true, Some(ClipboardChord::Copy)), (false, None)] {
            let swap = ModifierSwap::new(Platform::Linux, Some(Platform::Macos), enabled);
            let mut keyboard = KeyboardState::new(Platform::Linux);
            keyboard.key(control, KeyTransition::Down, false, swap);
            let made = keyboard.key(c, KeyTransition::Down, false, swap);
            let Some(Message::Input(Action::Key { key, .. })) = made.last() else {
                panic!("the press of C reached no host");
            };
            assert_eq!(
                clipboard_chord(Some(Platform::Macos), keyboard.held_wire(), *key),
                chord,
                "swap enabled: {enabled}"
            );
        }
    }
}
