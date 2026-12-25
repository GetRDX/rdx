//! The keys a guest page sends: a browser's `KeyboardEvent.code` (W3C UI Events KeyboardEvent
//! code values) and the USB HID usage RDXI carries for it. Where the macOS table of
//! `rdx_input::viewer` names a code (the retired Electron viewer's), the usage here is the one it
//! gives, so a host sees the same key from a browser as from a native viewer. A code not here is
//! not sent: Power, the media and browser keys, and the IME and JIS keys.

use rdx_input::PhysicalKey;

/// The usage of a browser's key code, or `None` for one the page does not send.
pub(crate) fn usage(code: &str) -> Option<PhysicalKey> {
    let at = KEYS.binary_search_by_key(&code, |(code, _)| code).ok()?;
    PhysicalKey::new(KEYS[at].1)
}

/// (`KeyboardEvent.code`, HID usage), sorted by code, byte by byte. `OSLeft` and `OSRight` are
/// the names Firefox gave the Meta keys before version 118.
const KEYS: [(&str, u16); 120] = [
    ("AltLeft", 0xe2),
    ("AltRight", 0xe6),
    ("ArrowDown", 0x51),
    ("ArrowLeft", 0x50),
    ("ArrowRight", 0x4f),
    ("ArrowUp", 0x52),
    ("Backquote", 0x35),
    ("Backslash", 0x31),
    ("Backspace", 0x2a),
    ("BracketLeft", 0x2f),
    ("BracketRight", 0x30),
    ("CapsLock", 0x39),
    ("Comma", 0x36),
    ("ContextMenu", 0x65),
    ("ControlLeft", 0xe0),
    ("ControlRight", 0xe4),
    ("Delete", 0x4c),
    ("Digit0", 0x27),
    ("Digit1", 0x1e),
    ("Digit2", 0x1f),
    ("Digit3", 0x20),
    ("Digit4", 0x21),
    ("Digit5", 0x22),
    ("Digit6", 0x23),
    ("Digit7", 0x24),
    ("Digit8", 0x25),
    ("Digit9", 0x26),
    ("End", 0x4d),
    ("Enter", 0x28),
    ("Equal", 0x2e),
    ("Escape", 0x29),
    ("F1", 0x3a),
    ("F10", 0x43),
    ("F11", 0x44),
    ("F12", 0x45),
    ("F13", 0x68),
    ("F14", 0x69),
    ("F15", 0x6a),
    ("F16", 0x6b),
    ("F17", 0x6c),
    ("F18", 0x6d),
    ("F19", 0x6e),
    ("F2", 0x3b),
    ("F20", 0x6f),
    ("F21", 0x70),
    ("F22", 0x71),
    ("F23", 0x72),
    ("F24", 0x73),
    ("F3", 0x3c),
    ("F4", 0x3d),
    ("F5", 0x3e),
    ("F6", 0x3f),
    ("F7", 0x40),
    ("F8", 0x41),
    ("F9", 0x42),
    ("Home", 0x4a),
    ("Insert", 0x49),
    ("IntlBackslash", 0x64),
    ("KeyA", 0x04),
    ("KeyB", 0x05),
    ("KeyC", 0x06),
    ("KeyD", 0x07),
    ("KeyE", 0x08),
    ("KeyF", 0x09),
    ("KeyG", 0x0a),
    ("KeyH", 0x0b),
    ("KeyI", 0x0c),
    ("KeyJ", 0x0d),
    ("KeyK", 0x0e),
    ("KeyL", 0x0f),
    ("KeyM", 0x10),
    ("KeyN", 0x11),
    ("KeyO", 0x12),
    ("KeyP", 0x13),
    ("KeyQ", 0x14),
    ("KeyR", 0x15),
    ("KeyS", 0x16),
    ("KeyT", 0x17),
    ("KeyU", 0x18),
    ("KeyV", 0x19),
    ("KeyW", 0x1a),
    ("KeyX", 0x1b),
    ("KeyY", 0x1c),
    ("KeyZ", 0x1d),
    ("MetaLeft", 0xe3),
    ("MetaRight", 0xe7),
    ("Minus", 0x2d),
    ("NumLock", 0x53),
    ("Numpad0", 0x62),
    ("Numpad1", 0x59),
    ("Numpad2", 0x5a),
    ("Numpad3", 0x5b),
    ("Numpad4", 0x5c),
    ("Numpad5", 0x5d),
    ("Numpad6", 0x5e),
    ("Numpad7", 0x5f),
    ("Numpad8", 0x60),
    ("Numpad9", 0x61),
    ("NumpadAdd", 0x57),
    ("NumpadDecimal", 0x63),
    ("NumpadDivide", 0x54),
    ("NumpadEnter", 0x58),
    ("NumpadEqual", 0x67),
    ("NumpadMultiply", 0x55),
    ("NumpadSubtract", 0x56),
    ("OSLeft", 0xe3),
    ("OSRight", 0xe7),
    ("PageDown", 0x4e),
    ("PageUp", 0x4b),
    ("Pause", 0x48),
    ("Period", 0x37),
    ("PrintScreen", 0x46),
    ("Quote", 0x34),
    ("ScrollLock", 0x47),
    ("Semicolon", 0x33),
    ("ShiftLeft", 0xe1),
    ("ShiftRight", 0xe5),
    ("Slash", 0x38),
    ("Space", 0x2c),
    ("Tab", 0x2b),
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// The search needs the codes sorted, each once; every usage is one RDXI carries, and only
    /// Firefox's older names for the Meta keys share a usage, with the names of today.
    #[test]
    fn the_table_is_sorted_with_each_code_and_usage_once() {
        for pair in KEYS.windows(2) {
            assert!(pair[0].0 < pair[1].0, "{} before {}", pair[0].0, pair[1].0);
        }
        let mut codes_of: BTreeMap<u16, Vec<&str>> = BTreeMap::new();
        for (code, usage) in KEYS {
            assert!(PhysicalKey::new(usage).is_some(), "{code} 0x{usage:02x}");
            codes_of.entry(usage).or_default().push(code);
        }
        for (usage, codes) in codes_of {
            match usage {
                0xe3 => assert_eq!(codes, ["MetaLeft", "OSLeft"]),
                0xe7 => assert_eq!(codes, ["MetaRight", "OSRight"]),
                _ => assert_eq!(codes.len(), 1, "0x{usage:02x}: {codes:?}"),
            }
        }
    }

    /// A few codes against the usages the USB HID tables give them, and codes the page does not
    /// send: one left out, one the browser never names, and a known one in other letters.
    #[test]
    fn a_browser_s_code_gives_its_hid_usage_or_none() {
        for (code, wanted) in [
            ("KeyA", Some(0x04)),
            ("KeyZ", Some(0x1d)),
            ("Digit0", Some(0x27)),
            ("Semicolon", Some(0x33)),
            ("F24", Some(0x73)),
            ("NumpadEnter", Some(0x58)),
            ("IntlBackslash", Some(0x64)),
            ("ShiftRight", Some(0xe5)),
            ("OSLeft", Some(0xe3)),
            ("Power", None),
            ("Unidentified", None),
            ("keya", None),
            ("", None),
        ] {
            assert_eq!(usage(code).map(PhysicalKey::usage), wanted, "{code}");
        }
    }
}
