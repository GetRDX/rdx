use super::{
    linux_evdev_code, linux_key_usage, macos_key_usage, windows_key_usage, KeyboardState,
    ModifierSwap, Platform, ReleaseChord, WheelAccumulator, WheelUnit,
};
use crate::{Action, KeyTransition, Message, PhysicalKey};

#[path = "macos_host_pairs.rs"]
mod macos_host;
#[path = "../../../rdx-win-desktop/src/keymap.rs"]
mod windows_host;

fn key(usage: u16) -> PhysicalKey {
    PhysicalKey::new(usage).unwrap()
}

fn event(usage: u16, transition: KeyTransition) -> Message {
    Message::Input(Action::Key {
        key: key(usage),
        transition,
    })
}

fn swapped(viewer: Platform) -> ModifierSwap {
    let host = if viewer == Platform::Macos {
        Platform::Windows
    } else {
        Platform::Macos
    };
    ModifierSwap::new(viewer, Some(host), true)
}

#[test]
fn macos_physical_keys_agree_with_the_host_map() {
    // The Objective-C host cannot run in a portable Rust test. These expected pairs
    // come from crates/rdx-host/native/desktop_input.m and Carbon Events.h.
    for &(usage, code) in macos_host::MACOS_HOST_PAIRS {
        assert_eq!(macos_key_usage(code), Some(key(usage)), "code {code:#x}");
    }
    for code in 0..=0xff {
        if !macos_host::MACOS_HOST_PAIRS
            .iter()
            .any(|&(_, known)| known == code)
        {
            assert_eq!(macos_key_usage(code), None, "unsupported code {code:#x}");
        }
    }
    assert_eq!(macos_key_usage(u16::MAX), None);
}

#[test]
fn windows_physical_keys_round_trip_through_the_host_map() {
    for usage in (0x04..=0x73).chain(0xe0..=0xe7) {
        let Some(scan) = windows_host::scan_code(usage) else {
            continue;
        };
        // The host gives Backslash and Non-US Hash the same scan code.
        let expected = if usage == 0x32 { 0x31 } else { usage };
        // Windows RAWKEYBOARD delivers Num Lock without E0, whereas SendInput requires
        // KEYEVENTF_EXTENDEDKEY so scan 0x45 injects Num Lock rather than Pause.
        let viewer_extended = if usage == 0x53 {
            assert_eq!((scan.code, scan.extended), (0x45, true));
            false
        } else {
            scan.extended
        };
        let physical = windows_key_usage(scan.code, viewer_extended).unwrap();
        assert_eq!(physical.usage(), expected, "usage {usage:#x}");
        assert_eq!(windows_host::scan_code(physical.usage()), Some(scan));
    }
    for code in 0..=0xff {
        for extended in [false, true] {
            let known = (0x04..=0x73).chain(0xe0..=0xe7).any(|usage| {
                windows_host::scan_code(usage).is_some_and(|scan| {
                    let viewer_extended = if usage == 0x53 { false } else { scan.extended };
                    scan.code == code && viewer_extended == extended
                })
            });
            if !known {
                assert_eq!(windows_key_usage(code, extended), None);
            }
        }
    }
    assert_eq!(windows_key_usage(u16::MAX, false), None);
    assert_eq!(windows_key_usage(u16::MAX, true), None);
}

/// The kernel's own map from a HID keyboard usage to an evdev code (`hid_keyboard` in
/// `drivers/hid/hid-input.c`), usages 0x00 to 0x73 in its rows of 16, then the eight
/// modifiers 0xe0 to 0xe7. A USB keyboard's key reaches a Linux viewer as exactly this code.
const KERNEL_HID_KEYBOARD: [u16; 0x74] = [
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, //
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3, //
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, //
    27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, //
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106, //
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71, //
    72, 73, 82, 83, 86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190, //
    191, 192, 193, 194,
];
const KERNEL_HID_MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// A Linux viewer's evdev code must reach the host as the usage the keyboard itself sent,
/// for every key the wire carries; any other code sends nothing.
#[test]
fn linux_evdev_codes_are_the_usages_the_kernel_read_them_from() {
    let keys = (0x04..0x74u16).map(|usage| (usage, KERNEL_HID_KEYBOARD[usize::from(usage)]));
    let modifiers =
        (0xe0..=0xe7u16).map(|usage| (usage, KERNEL_HID_MODIFIERS[usize::from(usage - 0xe0)]));
    // Non-US Hash shares Backslash's code, as it shares its Windows scan code, and Power
    // is no key a viewer sends to a host.
    let carried = keys
        .chain(modifiers)
        .filter(|&(usage, _)| usage != 0x32 && usage != 0x66);
    let mut known = Vec::new();
    for (usage, code) in carried {
        assert_eq!(linux_key_usage(code), Some(key(usage)), "evdev code {code}");
        assert_eq!(
            linux_evdev_code(key(usage)),
            Some(code),
            "hid usage {usage:#x}"
        );
        known.push(code);
    }
    // ISO Non-US Hash (0x32) shares KEY_BACKSLASH (43) on Linux hosts.
    assert_eq!(linux_evdev_code(key(0x32)), Some(43));
    for code in (0..=0x2ff).filter(|code| !known.contains(code)) {
        assert_eq!(linux_key_usage(code), None, "evdev code {code}");
    }
    assert_eq!(linux_key_usage(u16::MAX), None);
}

#[test]
fn modifier_swap_follows_the_toolbar_truth_table() {
    use Platform::{Linux, Macos, Windows};
    for (viewer, host, offered) in [
        (Macos, Some(Macos), false),
        (Macos, Some(Windows), true),
        (Macos, Some(Linux), true),
        (Macos, None, false),
        (Windows, Some(Macos), true),
        (Windows, Some(Windows), false),
        (Windows, Some(Linux), false),
        (Windows, None, true),
        (Linux, Some(Macos), true),
        (Linux, Some(Windows), false),
        (Linux, Some(Linux), false),
        (Linux, None, true),
    ] {
        for enabled in [false, true] {
            let swap = ModifierSwap::new(viewer, host, enabled);
            assert_eq!(swap.offered(), offered);
            assert_eq!(swap.active(), offered && enabled);
            for usage in (0x04..=0x73).chain(0xe0..=0xe7) {
                let mapped = match usage {
                    0xe0 => 0xe3,
                    0xe3 => 0xe0,
                    0xe4 => 0xe7,
                    0xe7 => 0xe4,
                    other => other,
                };
                assert_eq!(
                    swap.map(key(usage)),
                    key(if offered && enabled { mapped } else { usage })
                );
            }
        }
    }
}

#[test]
fn windows_altgr_sends_right_alt_without_synthetic_command() {
    use KeyTransition::{Down, Repeat, Up};
    let mut keyboard = KeyboardState::new(Platform::Windows);
    let swap = swapped(Platform::Windows);
    let mut sent = Vec::new();
    for (usage, transition, alt_graph) in [
        (0xe0, Down, false),
        (0xe6, Down, true),
        (0x14, Down, true),
        (0x14, Up, false),
        (0xe0, Repeat, true),
        (0xe0, Up, false),
        (0xe6, Up, false),
    ] {
        sent.extend(keyboard.key(key(usage), transition, alt_graph, swap));
    }
    assert_eq!(
        sent,
        [
            event(0xe6, Down),
            event(0x14, Down),
            event(0x14, Up),
            event(0xe6, Up)
        ]
    );
}

/// The Control that Windows reports with AltGr, which stays local, is no Control of a
/// release chord: AltGr and Shift with Escape give input up under Alt + Shift, and AltGr with
/// Escape alone does not under Control + Alt. Both ways Windows reports it: a Control that
/// AltGr's Alt then claims, and a Control reported as AltGr's at once.
#[test]
fn the_control_that_altgr_reports_on_windows_is_no_control_of_a_release_chord() {
    use KeyTransition::{Down, Up};
    let swap = swapped(Platform::Windows);
    let altgr_ways: [&[(u16, bool)]; 2] = [
        &[(0xe0, false), (0xe6, true)],
        &[(0xe0, true), (0xe6, true)],
    ];
    for altgr in altgr_ways {
        let held = |chord, shift: bool| {
            let mut keyboard = KeyboardState::new(Platform::Windows);
            keyboard.set_release_chord(chord);
            for &(usage, alt_graph) in altgr {
                keyboard.key(key(usage), Down, alt_graph, swap);
            }
            if shift {
                keyboard.key(key(0xe1), Down, false, swap);
            }
            keyboard.key(key(0x29), Down, false, swap)
        };
        assert_eq!(
            held(ReleaseChord::AltShift, true),
            [Message::Release],
            "{altgr:?}"
        );
        let sent = held(ReleaseChord::ControlAlt, false);
        assert_eq!(sent.last(), Some(&event(0x29, Down)), "{altgr:?}");
    }
    // Let go of, the Control a later press of the key makes is a Control again.
    let mut keyboard = KeyboardState::new(Platform::Windows);
    keyboard.set_release_chord(ReleaseChord::ControlAlt);
    keyboard.key(key(0xe0), Down, false, swap);
    keyboard.key(key(0xe6), Down, true, swap);
    keyboard.key(key(0xe6), Up, false, swap);
    keyboard.key(key(0xe0), Up, false, swap);
    keyboard.key(key(0xe0), Down, false, swap);
    keyboard.key(key(0xe2), Down, false, swap);
    assert_eq!(
        keyboard.key(key(0x29), Down, false, swap).last(),
        Some(&Message::Release)
    );
}

#[test]
fn directly_reported_altgr_control_stays_local() {
    let mut keyboard = KeyboardState::new(Platform::Windows);
    let swap = swapped(Platform::Windows);
    assert!(keyboard
        .key(key(0xe0), KeyTransition::Down, true, swap)
        .is_empty());
    assert!(keyboard
        .key(key(0xe0), KeyTransition::Up, false, swap)
        .is_empty());
}

#[test]
fn deferred_control_precedes_the_next_input_or_its_own_release() {
    use KeyTransition::{Down, Up};
    let swap = swapped(Platform::Windows);
    for next in [0x06, 0xe6, 0xe0] {
        let mut keyboard = KeyboardState::new(Platform::Windows);
        assert!(keyboard.key(key(0xe0), Down, false, swap).is_empty());
        // Repeated downs must not settle a possible AltGr Control.
        assert!(keyboard.key(key(0xe0), Down, false, swap).is_empty());
        let transition = if next == 0xe0 { Up } else { Down };
        let usage = if next == 0xe0 { 0xe3 } else { next };
        assert_eq!(
            keyboard.key(key(next), transition, false, swap),
            [event(0xe3, Down), event(usage, transition)]
        );
    }
    // Buttons and wheel flush before their own event. Moves do not call this.
    let mut keyboard = KeyboardState::new(Platform::Windows);
    keyboard.key(key(0xe0), Down, false, swap);
    assert_eq!(keyboard.flush_pending(), [event(0xe3, Down)]);
    assert!(keyboard.flush_pending().is_empty());
    assert_eq!(keyboard.key(key(0xe0), Up, false, swap), [event(0xe3, Up)]);
}

#[test]
fn control_is_immediate_without_windows_swap() {
    for (platform, enabled, expected) in [
        (Platform::Windows, false, 0xe0),
        (Platform::Linux, true, 0xe3),
        (Platform::Macos, true, 0xe3),
    ] {
        let mut keyboard = KeyboardState::new(platform);
        let swap = if enabled {
            swapped(platform)
        } else {
            ModifierSwap::new(platform, None, false)
        };
        assert_eq!(
            keyboard.key(key(0xe0), KeyTransition::Down, false, swap),
            [event(expected, KeyTransition::Down)]
        );
    }
}

#[test]
fn held_keys_keep_the_press_mapping_across_toggle_changes() {
    use KeyTransition::{Down, Repeat, Up};
    let mut keyboard = KeyboardState::new(Platform::Windows);
    let on = swapped(Platform::Windows);
    let off = ModifierSwap::new(Platform::Windows, Some(Platform::Macos), false);
    keyboard.key(key(0xe0), Down, false, on);
    assert_eq!(
        keyboard.key(key(0x06), Down, false, off),
        [event(0xe3, Down), event(0x06, Down)]
    );
    assert!(keyboard.key(key(0xe3), Down, false, off).is_empty());
    assert!(keyboard.key(key(0xe3), Up, false, off).is_empty());
    assert!(keyboard.key(key(0xe0), Repeat, false, off).is_empty());
    assert_eq!(
        keyboard.key(key(0x06), Repeat, false, on),
        [event(0x06, Repeat)]
    );
    assert_eq!(keyboard.key(key(0x06), Up, false, on), [event(0x06, Up)]);
    assert_eq!(keyboard.key(key(0xe0), Up, false, off), [event(0xe3, Up)]);
    assert!(keyboard.key(key(0x06), Repeat, false, off).is_empty());
}

#[test]
fn clearing_input_forgets_pending_and_held_keys() {
    use KeyTransition::{Down, Up};
    let mut keyboard = KeyboardState::new(Platform::Windows);
    let swap = swapped(Platform::Windows);
    keyboard.key(key(0xe0), Down, false, swap);
    keyboard.clear();
    assert!(keyboard.flush_pending().is_empty());
    assert_eq!(
        keyboard.key(key(0x06), Down, false, swap),
        [event(0x06, Down)]
    );
    assert!(keyboard.key(key(0xe0), Up, false, swap).is_empty());
    keyboard.clear();
    assert!(keyboard.key(key(0x06), Up, false, swap).is_empty());
}

#[test]
fn release_chord_uses_physical_modifiers_and_keeps_escape_local() {
    use KeyTransition::{Down, Repeat, Up};
    for control in [0xe0, 0xe4] {
        for alt in [0xe2, 0xe6] {
            for shift in [0xe1, 0xe5] {
                let mut keyboard = KeyboardState::new(Platform::Windows);
                let swap = swapped(Platform::Windows);
                for usage in [control, alt, shift] {
                    keyboard.key(key(usage), Down, false, swap);
                }
                assert_eq!(
                    keyboard.key(key(0x29), Down, false, swap),
                    [Message::Release]
                );
                for usage in [0x29, control, alt, shift] {
                    assert!(keyboard.key(key(usage), Up, false, swap).is_empty());
                }
            }
        }
    }
    let swap = swapped(Platform::Windows);
    let mut keyboard = KeyboardState::new(Platform::Windows);
    assert_eq!(
        keyboard.key(key(0x29), Down, false, swap),
        [event(0x29, Down)]
    );
    for usage in [0xe0, 0xe2, 0xe1] {
        keyboard.key(key(usage), Down, false, swap);
    }
    assert_eq!(
        keyboard.key(key(0x29), Repeat, false, swap),
        [Message::Release]
    );
    for modifiers in [
        vec![],
        vec![0xe0, 0xe2],
        vec![0xe0, 0xe1],
        vec![0xe2, 0xe1],
        vec![0xe3, 0xe2, 0xe1],
    ] {
        let mut keyboard = KeyboardState::new(Platform::Windows);
        for usage in modifiers {
            keyboard.key(key(usage), Down, false, swap);
        }
        let sent = keyboard.key(key(0x29), Down, false, swap);
        assert_eq!(sent.last(), Some(&event(0x29, Down)));
        assert_eq!(keyboard.key(key(0x29), Up, false, swap), [event(0x29, Up)]);
    }
}

#[test]
fn a_suppressed_release_chord_sends_escape() {
    use KeyTransition::Down;
    let swap = swapped(Platform::Macos);
    let mut keyboard = KeyboardState::new(Platform::Macos);
    keyboard.suppress_release_chord();
    for usage in [0xe0, 0xe2, 0xe1] {
        keyboard.key(key(usage), Down, false, swap);
    }
    assert_eq!(
        keyboard.key(key(0x29), Down, false, swap),
        [event(0x29, Down)]
    );
}

/// A chord of two modifiers gives input up with exactly that pair held, left or right, and
/// with no other modifier: a third one, or the pair of another choice, sends Escape to the
/// host as typed. The three of the standard chord no longer release under a chord of two.
#[test]
fn a_release_chord_of_two_modifiers_releases_with_exactly_that_pair_held() {
    use KeyTransition::Down;
    let (control, alt, shift, meta) = ([0xe0, 0xe4], [0xe2, 0xe6], [0xe1, 0xe5], [0xe3, 0xe7]);
    let chords = [
        (ReleaseChord::ControlAlt, control, alt, [shift, meta]),
        (ReleaseChord::ControlShift, control, shift, [alt, meta]),
        (ReleaseChord::AltShift, alt, shift, [control, meta]),
    ];
    let swap = swapped(Platform::Windows);
    let press = |chord: ReleaseChord, held: &[u16]| {
        let mut keyboard = KeyboardState::new(Platform::Windows);
        keyboard.set_release_chord(chord);
        for &usage in held {
            keyboard.key(key(usage), Down, false, swap);
        }
        keyboard.key(key(0x29), Down, false, swap)
    };
    for (chord, first, second, others) in chords {
        for side in 0..2 {
            let pair = [first[side], second[1 - side]];
            assert_eq!(
                press(chord, &pair),
                [Message::Release],
                "{chord:?} {pair:x?}"
            );
            for other in others {
                let held = [pair[0], pair[1], other[side]];
                let sent = press(chord, &held);
                assert_eq!(sent.last(), Some(&event(0x29, Down)), "{chord:?} {held:x?}");
            }
        }
    }
    let sent = press(ReleaseChord::ControlAlt, &[0xe0, 0xe1]);
    assert_eq!(
        sent.last(),
        Some(&event(0x29, Down)),
        "another choice's pair"
    );
}

#[test]
fn wheel_preserves_fractions_normalizes_units_and_discards_excess() {
    let mut wheel = WheelAccumulator::default();
    for _ in 0..3 {
        assert_eq!(wheel.accumulate(0.25, -0.25, WheelUnit::Pixel, 500.0), None);
    }
    assert_eq!(
        wheel.accumulate(0.25, -0.25, WheelUnit::Pixel, 500.0),
        Some((1, -1))
    );
    assert_eq!(
        wheel.accumulate(2.0, -1.0, WheelUnit::Line, 500.0),
        Some((32, -16))
    );
    assert_eq!(
        wheel.accumulate(1.0, 100000.0, WheelUnit::Page, 500.0),
        Some((500, 4096))
    );
    assert_eq!(
        wheel.accumulate(-100000.0, 100000.0, WheelUnit::Pixel, 500.0),
        Some((-4096, 4096))
    );
    assert_eq!(wheel.accumulate(0.0, 0.0, WheelUnit::Pixel, 500.0), None);
    assert_eq!(wheel.accumulate(-0.75, 0.75, WheelUnit::Pixel, 500.0), None);
    assert_eq!(wheel.accumulate(0.5, -0.5, WheelUnit::Pixel, 500.0), None);
    assert_eq!(
        wheel.accumulate(-0.75, 0.75, WheelUnit::Pixel, 500.0),
        Some((-1, 1))
    );
}

#[test]
fn wheel_rejects_nonfinite_input_without_losing_remainders() {
    let mut wheel = WheelAccumulator::default();
    wheel.accumulate(0.5, -0.5, WheelUnit::Pixel, 500.0);
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for (dx, dy, height) in [
            (invalid, 0.0, 500.0),
            (0.0, invalid, 500.0),
            (0.0, 0.0, invalid),
        ] {
            assert_eq!(wheel.accumulate(dx, dy, WheelUnit::Pixel, height), None);
        }
    }
    assert_eq!(
        wheel.accumulate(0.5, -0.5, WheelUnit::Pixel, 500.0),
        Some((1, -1))
    );
    wheel.accumulate(0.5, 0.5, WheelUnit::Pixel, 500.0);
    wheel.clear();
    assert_eq!(wheel.accumulate(0.5, 0.5, WheelUnit::Pixel, 500.0), None);
}
