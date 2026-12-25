use crate::PhysicalKey;

/// The HID usage of a macOS virtual key code (`kVK_*`), for a shell that gets key codes and
/// not usages. None for a code with no key the wire carries. iOS delivers usages itself.
pub fn macos_key_usage(key_code: u16) -> Option<PhysicalKey> {
    let at = MACOS_KEYS
        .binary_search_by_key(&key_code, |(code, _)| *code)
        .ok()?;
    PhysicalKey::new(MACOS_KEYS[at].1)
}

const _: () = {
    let mut at = 1;
    while at < MACOS_KEYS.len() {
        assert!(
            MACOS_KEYS[at - 1].0 < MACOS_KEYS[at].0,
            "MACOS_KEYS must be sorted by key code, without repeats"
        );
        at += 1;
    }
};

/// (`kVK_*` code from Carbon's `Events.h`, HID usage), sorted by code. Each usage is the one
/// the retired Electron viewer's table sent for the DOM code named in the comment, so a host
/// sees the same key it saw from that viewer. Left out, because the wire
/// has no usage for them: Fn, the volume keys, and the JIS keys.
pub(super) const MACOS_KEYS: [(u16, u16); 110] = [
    (0x00, 0x04), // KeyA
    (0x01, 0x16), // KeyS
    (0x02, 0x07), // KeyD
    (0x03, 0x09), // KeyF
    (0x04, 0x0b), // KeyH
    (0x05, 0x0a), // KeyG
    (0x06, 0x1d), // KeyZ
    (0x07, 0x1b), // KeyX
    (0x08, 0x06), // KeyC
    (0x09, 0x19), // KeyV
    (0x0a, 0x64), // IntlBackslash
    (0x0b, 0x05), // KeyB
    (0x0c, 0x14), // KeyQ
    (0x0d, 0x1a), // KeyW
    (0x0e, 0x08), // KeyE
    (0x0f, 0x15), // KeyR
    (0x10, 0x1c), // KeyY
    (0x11, 0x17), // KeyT
    (0x12, 0x1e), // Digit1
    (0x13, 0x1f), // Digit2
    (0x14, 0x20), // Digit3
    (0x15, 0x21), // Digit4
    (0x16, 0x23), // Digit6
    (0x17, 0x22), // Digit5
    (0x18, 0x2e), // Equal
    (0x19, 0x26), // Digit9
    (0x1a, 0x24), // Digit7
    (0x1b, 0x2d), // Minus
    (0x1c, 0x25), // Digit8
    (0x1d, 0x27), // Digit0
    (0x1e, 0x30), // BracketRight
    (0x1f, 0x12), // KeyO
    (0x20, 0x18), // KeyU
    (0x21, 0x2f), // BracketLeft
    (0x22, 0x0c), // KeyI
    (0x23, 0x13), // KeyP
    (0x24, 0x28), // Enter
    (0x25, 0x0f), // KeyL
    (0x26, 0x0d), // KeyJ
    (0x27, 0x34), // Quote
    (0x28, 0x0e), // KeyK
    (0x29, 0x33), // Semicolon
    (0x2a, 0x31), // Backslash
    (0x2b, 0x36), // Comma
    (0x2c, 0x38), // Slash
    (0x2d, 0x11), // KeyN
    (0x2e, 0x10), // KeyM
    (0x2f, 0x37), // Period
    (0x30, 0x2b), // Tab
    (0x31, 0x2c), // Space
    (0x32, 0x35), // Backquote
    (0x33, 0x2a), // Backspace
    (0x35, 0x29), // Escape
    (0x36, 0xe7), // MetaRight
    (0x37, 0xe3), // MetaLeft
    (0x38, 0xe1), // ShiftLeft
    (0x39, 0x39), // CapsLock
    (0x3a, 0xe2), // AltLeft
    (0x3b, 0xe0), // ControlLeft
    (0x3c, 0xe5), // ShiftRight
    (0x3d, 0xe6), // AltRight
    (0x3e, 0xe4), // ControlRight
    (0x40, 0x6c), // F17
    (0x41, 0x63), // NumpadDecimal
    (0x43, 0x55), // NumpadMultiply
    (0x45, 0x57), // NumpadAdd
    (0x47, 0x53), // NumLock
    (0x4b, 0x54), // NumpadDivide
    (0x4c, 0x58), // NumpadEnter
    (0x4e, 0x56), // NumpadSubtract
    (0x4f, 0x6d), // F18
    (0x50, 0x6e), // F19
    (0x51, 0x67), // NumpadEqual
    (0x52, 0x62), // Numpad0
    (0x53, 0x59), // Numpad1
    (0x54, 0x5a), // Numpad2
    (0x55, 0x5b), // Numpad3
    (0x56, 0x5c), // Numpad4
    (0x57, 0x5d), // Numpad5
    (0x58, 0x5e), // Numpad6
    (0x59, 0x5f), // Numpad7
    (0x5a, 0x6f), // F20
    (0x5b, 0x60), // Numpad8
    (0x5c, 0x61), // Numpad9
    (0x60, 0x3e), // F5
    (0x61, 0x3f), // F6
    (0x62, 0x40), // F7
    (0x63, 0x3c), // F3
    (0x64, 0x41), // F8
    (0x65, 0x42), // F9
    (0x67, 0x44), // F11
    (0x69, 0x68), // F13
    (0x6a, 0x6b), // F16
    (0x6b, 0x69), // F14
    (0x6d, 0x43), // F10
    (0x6f, 0x45), // F12
    (0x71, 0x6a), // F15
    (0x72, 0x49), // Insert
    (0x73, 0x4a), // Home
    (0x74, 0x4b), // PageUp
    (0x75, 0x4c), // Delete
    (0x76, 0x3d), // F4
    (0x77, 0x4d), // End
    (0x78, 0x3b), // F2
    (0x79, 0x4e), // PageDown
    (0x7a, 0x3a), // F1
    (0x7b, 0x50), // ArrowLeft
    (0x7c, 0x4f), // ArrowRight
    (0x7d, 0x51), // ArrowDown
    (0x7e, 0x52), // ArrowUp
];

/// The HID usage of a Linux evdev key code (`KEY_*` in `linux/input-event-codes.h`), the
/// code a Wayland compositor and libinput report. An X11 or XKB keycode is the evdev code
/// plus 8: the shell takes 8 off before it calls this. None for a code with no key the wire
/// carries.
pub fn linux_key_usage(evdev_code: u16) -> Option<PhysicalKey> {
    let at = LINUX_KEYS
        .binary_search_by_key(&evdev_code, |(code, _)| *code)
        .ok()?;
    PhysicalKey::new(LINUX_KEYS[at].1)
}

/// The evdev code of a key the wire names, for a Linux host that types through a virtual
/// keyboard: the table read backwards.
pub fn linux_evdev_code(key: PhysicalKey) -> Option<u16> {
    let usage = match key.usage() {
        // Linux evdev maps both Backslash (0x31) and ISO Non-US Hash (0x32) to KEY_BACKSLASH (43).
        0x32 => 0x31,
        other => other,
    };
    LINUX_KEYS
        .iter()
        .find(|(_, entry)| *entry == usage)
        .map(|(code, _)| *code)
}

const _: () = {
    let mut at = 1;
    while at < LINUX_KEYS.len() {
        assert!(
            LINUX_KEYS[at - 1].0 < LINUX_KEYS[at].0,
            "LINUX_KEYS must be sorted by evdev code, without repeats"
        );
        at += 1;
    }
};

/// (evdev code, HID usage), sorted by code: the reverse of the kernel's own map from a USB
/// keyboard's usage to its evdev code (`hid_keyboard` in `drivers/hid/hid-input.c`), for
/// every usage the wire carries. Backslash and Non-US Hash share a code there; Backslash is
/// the usage for it, as on Windows. Left out: Power, which a viewer never sends to a host,
/// and the international and media keys, which the wire has no usage for. Pause has a code
/// of its own here, unlike a Windows scan code, so it is carried.
const LINUX_KEYS: [(u16, u16); 118] = [
    (1, 0x29),   // KEY_ESC
    (2, 0x1e),   // KEY_1
    (3, 0x1f),   // KEY_2
    (4, 0x20),   // KEY_3
    (5, 0x21),   // KEY_4
    (6, 0x22),   // KEY_5
    (7, 0x23),   // KEY_6
    (8, 0x24),   // KEY_7
    (9, 0x25),   // KEY_8
    (10, 0x26),  // KEY_9
    (11, 0x27),  // KEY_0
    (12, 0x2d),  // KEY_MINUS
    (13, 0x2e),  // KEY_EQUAL
    (14, 0x2a),  // KEY_BACKSPACE
    (15, 0x2b),  // KEY_TAB
    (16, 0x14),  // KEY_Q
    (17, 0x1a),  // KEY_W
    (18, 0x08),  // KEY_E
    (19, 0x15),  // KEY_R
    (20, 0x17),  // KEY_T
    (21, 0x1c),  // KEY_Y
    (22, 0x18),  // KEY_U
    (23, 0x0c),  // KEY_I
    (24, 0x12),  // KEY_O
    (25, 0x13),  // KEY_P
    (26, 0x2f),  // KEY_LEFTBRACE
    (27, 0x30),  // KEY_RIGHTBRACE
    (28, 0x28),  // KEY_ENTER
    (29, 0xe0),  // KEY_LEFTCTRL
    (30, 0x04),  // KEY_A
    (31, 0x16),  // KEY_S
    (32, 0x07),  // KEY_D
    (33, 0x09),  // KEY_F
    (34, 0x0a),  // KEY_G
    (35, 0x0b),  // KEY_H
    (36, 0x0d),  // KEY_J
    (37, 0x0e),  // KEY_K
    (38, 0x0f),  // KEY_L
    (39, 0x33),  // KEY_SEMICOLON
    (40, 0x34),  // KEY_APOSTROPHE
    (41, 0x35),  // KEY_GRAVE
    (42, 0xe1),  // KEY_LEFTSHIFT
    (43, 0x31),  // KEY_BACKSLASH, also the ISO key Non-US Hash (0x32)
    (44, 0x1d),  // KEY_Z
    (45, 0x1b),  // KEY_X
    (46, 0x06),  // KEY_C
    (47, 0x19),  // KEY_V
    (48, 0x05),  // KEY_B
    (49, 0x11),  // KEY_N
    (50, 0x10),  // KEY_M
    (51, 0x36),  // KEY_COMMA
    (52, 0x37),  // KEY_DOT
    (53, 0x38),  // KEY_SLASH
    (54, 0xe5),  // KEY_RIGHTSHIFT
    (55, 0x55),  // KEY_KPASTERISK
    (56, 0xe2),  // KEY_LEFTALT
    (57, 0x2c),  // KEY_SPACE
    (58, 0x39),  // KEY_CAPSLOCK
    (59, 0x3a),  // KEY_F1
    (60, 0x3b),  // KEY_F2
    (61, 0x3c),  // KEY_F3
    (62, 0x3d),  // KEY_F4
    (63, 0x3e),  // KEY_F5
    (64, 0x3f),  // KEY_F6
    (65, 0x40),  // KEY_F7
    (66, 0x41),  // KEY_F8
    (67, 0x42),  // KEY_F9
    (68, 0x43),  // KEY_F10
    (69, 0x53),  // KEY_NUMLOCK
    (70, 0x47),  // KEY_SCROLLLOCK
    (71, 0x5f),  // KEY_KP7
    (72, 0x60),  // KEY_KP8
    (73, 0x61),  // KEY_KP9
    (74, 0x56),  // KEY_KPMINUS
    (75, 0x5c),  // KEY_KP4
    (76, 0x5d),  // KEY_KP5
    (77, 0x5e),  // KEY_KP6
    (78, 0x57),  // KEY_KPPLUS
    (79, 0x59),  // KEY_KP1
    (80, 0x5a),  // KEY_KP2
    (81, 0x5b),  // KEY_KP3
    (82, 0x62),  // KEY_KP0
    (83, 0x63),  // KEY_KPDOT
    (86, 0x64),  // KEY_102ND
    (87, 0x44),  // KEY_F11
    (88, 0x45),  // KEY_F12
    (96, 0x58),  // KEY_KPENTER
    (97, 0xe4),  // KEY_RIGHTCTRL
    (98, 0x54),  // KEY_KPSLASH
    (99, 0x46),  // KEY_SYSRQ, Print Screen
    (100, 0xe6), // KEY_RIGHTALT, also AltGr
    (102, 0x4a), // KEY_HOME
    (103, 0x52), // KEY_UP
    (104, 0x4b), // KEY_PAGEUP
    (105, 0x50), // KEY_LEFT
    (106, 0x4f), // KEY_RIGHT
    (107, 0x4d), // KEY_END
    (108, 0x51), // KEY_DOWN
    (109, 0x4e), // KEY_PAGEDOWN
    (110, 0x49), // KEY_INSERT
    (111, 0x4c), // KEY_DELETE
    (117, 0x67), // KEY_KPEQUAL
    (119, 0x48), // KEY_PAUSE
    (125, 0xe3), // KEY_LEFTMETA
    (126, 0xe7), // KEY_RIGHTMETA
    (127, 0x65), // KEY_COMPOSE, the menu key
    (183, 0x68), // KEY_F13
    (184, 0x69), // KEY_F14
    (185, 0x6a), // KEY_F15
    (186, 0x6b), // KEY_F16
    (187, 0x6c), // KEY_F17
    (188, 0x6d), // KEY_F18
    (189, 0x6e), // KEY_F19
    (190, 0x6f), // KEY_F20
    (191, 0x70), // KEY_F21
    (192, 0x71), // KEY_F22
    (193, 0x72), // KEY_F23
    (194, 0x73), // KEY_F24
];

/// The HID usage of a Windows set-1 scan code and its E0 extended bit.
/// Unknown codes have no usage. The shell must reject raw-input E1 sequences
/// before calling this function; Pause cannot be represented by this pair.
pub fn windows_key_usage(scan_code: u16, extended: bool) -> Option<PhysicalKey> {
    let at = WINDOWS_KEYS
        .binary_search_by_key(&(scan_code, extended), |(code, _)| *code)
        .ok()?;
    PhysicalKey::new(WINDOWS_KEYS[at].1)
}

const _: () = {
    let mut at = 1;
    while at < WINDOWS_KEYS.len() {
        let previous = WINDOWS_KEYS[at - 1].0;
        let current = WINDOWS_KEYS[at].0;
        assert!(
            previous.0 < current.0 || (previous.0 == current.0 && !previous.1 && current.1),
            "WINDOWS_KEYS must be sorted by scan code and extended bit, without repeats"
        );
        at += 1;
    }
};

// Reverse of crates/rdx-win-desktop/src/keymap.rs. Backslash and Non-US Hash
// share a scan code; Backslash is the canonical usage for that physical key.
const WINDOWS_KEYS: [((u16, bool), u16); 117] = [
    ((0x01, false), 0x29),
    ((0x02, false), 0x1e),
    ((0x03, false), 0x1f),
    ((0x04, false), 0x20),
    ((0x05, false), 0x21),
    ((0x06, false), 0x22),
    ((0x07, false), 0x23),
    ((0x08, false), 0x24),
    ((0x09, false), 0x25),
    ((0x0a, false), 0x26),
    ((0x0b, false), 0x27),
    ((0x0c, false), 0x2d),
    ((0x0d, false), 0x2e),
    ((0x0e, false), 0x2a),
    ((0x0f, false), 0x2b),
    ((0x10, false), 0x14),
    ((0x11, false), 0x1a),
    ((0x12, false), 0x08),
    ((0x13, false), 0x15),
    ((0x14, false), 0x17),
    ((0x15, false), 0x1c),
    ((0x16, false), 0x18),
    ((0x17, false), 0x0c),
    ((0x18, false), 0x12),
    ((0x19, false), 0x13),
    ((0x1a, false), 0x2f),
    ((0x1b, false), 0x30),
    ((0x1c, false), 0x28),
    ((0x1c, true), 0x58),
    ((0x1d, false), 0xe0),
    ((0x1d, true), 0xe4),
    ((0x1e, false), 0x04),
    ((0x1f, false), 0x16),
    ((0x20, false), 0x07),
    ((0x21, false), 0x09),
    ((0x22, false), 0x0a),
    ((0x23, false), 0x0b),
    ((0x24, false), 0x0d),
    ((0x25, false), 0x0e),
    ((0x26, false), 0x0f),
    ((0x27, false), 0x33),
    ((0x28, false), 0x34),
    ((0x29, false), 0x35),
    ((0x2a, false), 0xe1),
    ((0x2b, false), 0x31),
    ((0x2c, false), 0x1d),
    ((0x2d, false), 0x1b),
    ((0x2e, false), 0x06),
    ((0x2f, false), 0x19),
    ((0x30, false), 0x05),
    ((0x31, false), 0x11),
    ((0x32, false), 0x10),
    ((0x33, false), 0x36),
    ((0x34, false), 0x37),
    ((0x35, false), 0x38),
    ((0x35, true), 0x54),
    ((0x36, false), 0xe5),
    ((0x37, false), 0x55),
    ((0x37, true), 0x46),
    ((0x38, false), 0xe2),
    ((0x38, true), 0xe6),
    ((0x39, false), 0x2c),
    ((0x3a, false), 0x39),
    ((0x3b, false), 0x3a),
    ((0x3c, false), 0x3b),
    ((0x3d, false), 0x3c),
    ((0x3e, false), 0x3d),
    ((0x3f, false), 0x3e),
    ((0x40, false), 0x3f),
    ((0x41, false), 0x40),
    ((0x42, false), 0x41),
    ((0x43, false), 0x42),
    ((0x44, false), 0x43),
    // Windows RAWKEYBOARD delivers Num Lock as (0x45, false) without E0 (rdx-app-windows's
    // low-level hook strips LLKHF_EXTENDED to match), while SendInput on a Windows host
    // requires KEYEVENTF_EXTENDEDKEY (extended(0x45)) to inject Num Lock rather than Pause.
    ((0x45, false), 0x53),
    ((0x46, false), 0x47),
    ((0x47, false), 0x5f),
    ((0x47, true), 0x4a),
    ((0x48, false), 0x60),
    ((0x48, true), 0x52),
    ((0x49, false), 0x61),
    ((0x49, true), 0x4b),
    ((0x4a, false), 0x56),
    ((0x4b, false), 0x5c),
    ((0x4b, true), 0x50),
    ((0x4c, false), 0x5d),
    ((0x4d, false), 0x5e),
    ((0x4d, true), 0x4f),
    ((0x4e, false), 0x57),
    ((0x4f, false), 0x59),
    ((0x4f, true), 0x4d),
    ((0x50, false), 0x5a),
    ((0x50, true), 0x51),
    ((0x51, false), 0x5b),
    ((0x51, true), 0x4e),
    ((0x52, false), 0x62),
    ((0x52, true), 0x49),
    ((0x53, false), 0x63),
    ((0x53, true), 0x4c),
    ((0x56, false), 0x64),
    ((0x57, false), 0x44),
    ((0x58, false), 0x45),
    ((0x59, false), 0x67),
    ((0x5b, true), 0xe3),
    ((0x5c, true), 0xe7),
    ((0x5d, true), 0x65),
    ((0x64, false), 0x68),
    ((0x65, false), 0x69),
    ((0x66, false), 0x6a),
    ((0x67, false), 0x6b),
    ((0x68, false), 0x6c),
    ((0x69, false), 0x6d),
    ((0x6a, false), 0x6e),
    ((0x6b, false), 0x6f),
    ((0x6c, false), 0x70),
    ((0x6d, false), 0x71),
    ((0x6e, false), 0x72),
    ((0x76, false), 0x73),
];
