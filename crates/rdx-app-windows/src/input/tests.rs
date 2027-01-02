//! The input rules of the session view, without a window.

use super::cursor::{self, Held, Pixels, Shape, Shown};
use super::hook::{
    hook_event_key, keeps_alt_f4_from_window, HookGate, HookInputs, HookStep, FLAG_EXTENDED,
    FLAG_UP,
};
use super::pointer::{wheel_pixels, wire_point, Buttons, MouseButton, Rect};
use super::raw_keys::{Key, RawKey, RawKeys, BREAK, E0, E1};

fn raw(make: u16, flags: u16, vkey: u16) -> RawKey {
    RawKey { make, flags, vkey }
}

fn down(code: u32) -> Option<Key> {
    Some(Key {
        code,
        is_down: true,
    })
}

fn up(code: u32) -> Option<Key> {
    Some(Key {
        code,
        is_down: false,
    })
}

/// Each physical key the two shapes of a scan code tell apart, as raw input reports it and as
/// the core's `platform_key` takes it: the scan code, and bit 16 for the E0 prefix. A row
/// that loses its prefix types the other key of the pair on the host.
#[test]
fn a_raw_record_is_the_scan_code_with_its_extended_bit_and_its_transition() {
    let rows = [
        ("Num Lock", raw(0x45, 0, 0x90), down(0x45)),
        ("Num Lock up", raw(0x45, BREAK, 0x90), up(0x45)),
        ("Scroll Lock", raw(0x46, 0, 0x91), down(0x46)),
        ("Print Screen", raw(0x37, E0, 0x2c), down(0x1_0037)),
        ("keypad *", raw(0x37, 0, 0x6a), down(0x37)),
        ("left Control", raw(0x1d, 0, 0x11), down(0x1d)),
        ("right Control", raw(0x1d, E0, 0x11), down(0x1_001d)),
        (
            "right Control up",
            raw(0x1d, E0 | BREAK, 0x11),
            up(0x1_001d),
        ),
        ("left Alt", raw(0x38, 0, 0x12), down(0x38)),
        ("right Alt", raw(0x38, E0, 0x12), down(0x1_0038)),
        ("left Windows", raw(0x5b, E0, 0x5b), down(0x1_005b)),
        ("right Windows", raw(0x5c, E0, 0x5c), down(0x1_005c)),
        ("Enter", raw(0x1c, 0, 0x0d), down(0x1c)),
        ("keypad Enter", raw(0x1c, E0, 0x0d), down(0x1_001c)),
        ("/", raw(0x35, 0, 0xbf), down(0x35)),
        ("keypad /", raw(0x35, E0, 0x6f), down(0x1_0035)),
        ("left Shift", raw(0x2a, 0, 0x10), down(0x2a)),
        ("right Shift", raw(0x36, 0, 0x10), down(0x36)),
    ];
    for (name, record, expected) in rows {
        assert_eq!(RawKeys::default().read(record), expected, "{name}");
    }
}

/// What a keyboard sends that is no key: the shifts it makes up around Print Screen and the
/// navigation keys (E0 2A and E0 36), its overrun code, and a record without a scan code.
/// Passed on, a made-up shift would hold Shift down on the host.
#[test]
fn records_that_are_no_key_are_dropped() {
    let rows = [
        ("made-up left shift", raw(0x2a, E0, 0xff)),
        ("made-up left shift up", raw(0x2a, E0 | BREAK, 0xff)),
        ("made-up shift with a key code", raw(0x2a, E0, 0x10)),
        ("made-up right shift", raw(0x36, E0, 0xff)),
        ("overrun", raw(0xff, 0, 0x41)),
        ("no scan code", raw(0, 0, 0xb3)),
        ("no virtual key", raw(0x1e, 0, 0xff)),
    ];
    for (name, record) in rows {
        assert_eq!(RawKeys::default().read(record), None, "{name}");
    }
}

/// Pause is E1 1D 45, and its second half has Num Lock's scan code. The wire has no Pause,
/// so the whole sequence is dropped, down and up, and Num Lock still works afterwards.
#[test]
fn pause_is_dropped_whole_and_is_never_num_lock() {
    let mut keys = RawKeys::default();
    assert_eq!(keys.read(raw(0x1d, E1, 0x13)), None);
    assert_eq!(keys.read(raw(0x45, 0, 0xff)), None);
    assert_eq!(keys.read(raw(0x1d, E1 | BREAK, 0x13)), None);
    assert_eq!(keys.read(raw(0x45, BREAK, 0xff)), None);
    assert_eq!(keys.read(raw(0x45, 0, 0x90)), down(0x45));

    // A keyboard driver that names the second half as a key must not type Num Lock either.
    let mut keys = RawKeys::default();
    assert_eq!(keys.read(raw(0x1d, E1, 0x13)), None);
    assert_eq!(keys.read(raw(0x45, 0, 0x90)), None);
    // Only the record right behind the E1 one is the sequence's.
    assert_eq!(keys.read(raw(0x1e, 0, 0x41)), down(0x1e));
    assert_eq!(keys.read(raw(0x45, 0, 0x90)), down(0x45));
}

/// The codes above against the core's own table: what the host is sent for each.
#[cfg(windows)]
#[test]
fn the_codes_name_the_keys_the_wire_carries() {
    use rdx_input::viewer::windows_key_usage;
    let rows = [
        (raw(0x45, 0, 0x90), Some(0x53)),
        (raw(0x46, 0, 0x91), Some(0x47)),
        (raw(0x37, E0, 0x2c), Some(0x46)),
        (raw(0x1d, E0, 0x11), Some(0xe4)),
        (raw(0x38, E0, 0x12), Some(0xe6)),
        (raw(0x5b, E0, 0x5b), Some(0xe3)),
        (raw(0x5c, E0, 0x5c), Some(0xe7)),
        (raw(0x1c, E0, 0x0d), Some(0x58)),
        (raw(0x35, E0, 0x6f), Some(0x54)),
        // Break (Control and Pause) is a key of its own that the wire does not carry.
        (raw(0x46, E0, 0x03), None),
    ];
    for (record, usage) in rows {
        let key = RawKeys::default().read(record).expect("a key");
        let found = windows_key_usage(
            (key.code & 0xffff) as u16,
            key.code & super::raw_keys::EXTENDED != 0,
        );
        assert_eq!(found.map(|key| key.usage()), usage, "{record:?}");
    }
}

const HELD: HookInputs = HookInputs {
    is_enabled: true,
    is_fullscreen: true,
    is_foreground: true,
    is_minimised: false,
    has_focus: true,
    held: Held::Controlling,
    is_session_live: true,
};

/// The hook slows every key of the desktop, so it is wanted only while every condition
/// holds: taking any one away must take the hook away. Only `Controlling` holds it: while
/// input is paused (a session recovering, for up to 30 s) the core sends nothing, and a
/// hook would swallow the Windows key and Alt+Tab for nobody.
#[test]
fn the_hook_is_wanted_only_while_the_view_controls_in_the_foreground() {
    assert!(HELD.wants_hook());
    let without = [
        HookInputs {
            is_enabled: false,
            ..HELD
        },
        HookInputs {
            is_fullscreen: false,
            ..HELD
        },
        HookInputs {
            is_foreground: false,
            ..HELD
        },
        HookInputs {
            is_minimised: true,
            ..HELD
        },
        HookInputs {
            has_focus: false,
            ..HELD
        },
        HookInputs {
            held: Held::Paused,
            ..HELD
        },
        HookInputs {
            held: Held::Released,
            ..HELD
        },
        HookInputs {
            held: Held::ViewOnly,
            ..HELD
        },
        HookInputs {
            is_session_live: false,
            ..HELD
        },
    ];
    for inputs in without {
        assert!(!inputs.wants_hook(), "{inputs:?}");
    }
}

#[test]
fn the_gate_installs_once_and_removes_at_the_first_condition_lost() {
    let lost = HookInputs {
        has_focus: false,
        ..HELD
    };
    let mut gate = HookGate::default();
    assert_eq!(gate.settle(lost), None);
    assert_eq!(gate.settle(HELD), Some(HookStep::Install));
    assert!(gate.is_installed());
    assert_eq!(gate.settle(HELD), None);
    assert_eq!(gate.settle(lost), Some(HookStep::Remove));
    assert!(!gate.is_installed());
    assert_eq!(gate.settle(lost), None);
    assert_eq!(gate.settle(HELD), Some(HookStep::Install));
}

/// A hook the system refused is not held: nothing is removed for it, and the next change
/// asks again.
#[test]
fn a_refused_install_is_not_taken_for_a_hook() {
    let mut gate = HookGate::default();
    assert_eq!(gate.settle(HELD), Some(HookStep::Install));
    gate.install_failed();
    assert!(!gate.is_installed());
    assert_eq!(
        gate.settle(HookInputs {
            is_foreground: false,
            ..HELD
        }),
        None
    );
    assert_eq!(gate.settle(HELD), Some(HookStep::Install));
}

/// A hook taken away around a call that blocks the window's thread is not held meanwhile
/// (raw input then gives the keys again), and the next settle installs it again.
#[test]
fn a_hook_suspended_for_a_blocking_call_is_installed_again() {
    let mut gate = HookGate::default();
    assert_eq!(gate.settle(HELD), Some(HookStep::Install));
    gate.suspended();
    assert!(!gate.is_installed());
    assert_eq!(gate.settle(HELD), Some(HookStep::Install));
    assert!(gate.is_installed());
}

/// `KBDLLHOOKSTRUCT::flags`' `LLKHF_INJECTED`.
const FLAG_INJECTED: u32 = 0x10;

/// While the hook is held it is the window's only source of keys, so each key must reach the
/// core with the code raw input gives the same key outside the hook's time: one that differs
/// types another key on the host, or none. Each row is a hook event beside the raw record of
/// the same key, where the two disagree in their flags: Num Lock and (on some systems) Right
/// Shift come extended from the hook only.
#[test]
fn a_hooked_key_has_the_code_raw_input_gives_the_same_key() {
    let rows = [
        ("A", (0x41, 0x1e, 0), raw(0x1e, 0, 0x41)),
        ("A up", (0x41, 0x1e, FLAG_UP), raw(0x1e, BREAK, 0x41)),
        (
            "A injected",
            (0x41, 0x1e, FLAG_INJECTED),
            raw(0x1e, 0, 0x41),
        ),
        ("F4", (0x73, 0x3e, 0), raw(0x3e, 0, 0x73)),
        ("left Control", (0xa2, 0x1d, 0), raw(0x1d, 0, 0x11)),
        (
            "right Control",
            (0xa3, 0x1d, FLAG_EXTENDED),
            raw(0x1d, E0, 0x11),
        ),
        ("left Alt", (0xa4, 0x38, 0), raw(0x38, 0, 0x12)),
        (
            "right Alt",
            (0xa5, 0x38, FLAG_EXTENDED),
            raw(0x38, E0, 0x12),
        ),
        ("left Shift", (0xa0, 0x2a, 0), raw(0x2a, 0, 0x10)),
        ("right Shift", (0xa1, 0x36, 0), raw(0x36, 0, 0x10)),
        (
            "right Shift, extended",
            (0xa1, 0x36, FLAG_EXTENDED),
            raw(0x36, 0, 0x10),
        ),
        (
            "right Shift up, extended",
            (0xa1, 0x36, FLAG_EXTENDED | FLAG_UP),
            raw(0x36, BREAK, 0x10),
        ),
        ("Num Lock", (0x90, 0x45, FLAG_EXTENDED), raw(0x45, 0, 0x90)),
        (
            "Num Lock up",
            (0x90, 0x45, FLAG_EXTENDED | FLAG_UP),
            raw(0x45, BREAK, 0x90),
        ),
        ("Enter", (0x0d, 0x1c, 0), raw(0x1c, 0, 0x0d)),
        (
            "keypad Enter",
            (0x0d, 0x1c, FLAG_EXTENDED),
            raw(0x1c, E0, 0x0d),
        ),
        (
            "Left arrow",
            (0x25, 0x4b, FLAG_EXTENDED),
            raw(0x4b, E0, 0x25),
        ),
        ("keypad 4 as Left", (0x25, 0x4b, 0), raw(0x4b, 0, 0x25)),
        ("keypad *", (0x6a, 0x37, 0), raw(0x37, 0, 0x6a)),
        ("Scroll Lock", (0x91, 0x46, 0), raw(0x46, 0, 0x91)),
        ("Break", (0x03, 0x46, FLAG_EXTENDED), raw(0x46, E0, 0x03)),
    ];
    for (name, (vk, scan, flags), record) in rows {
        let expected = RawKeys::default().read(record);
        assert!(expected.is_some(), "{name}");
        assert_eq!(hook_event_key(vk, scan, flags), expected, "{name}");
    }
}

/// The keys the system acts on (the Windows keys, Tab and Escape for Alt+Tab, Alt+Escape and
/// Control+Escape, and Print Screen) keep the codes they had when they were all the hook took,
/// by virtual key alone: also when a program injects one without a scan code, and Print
/// Screen also as SysRq (scan code 0x54, Alt held), which the wire does not carry.
#[test]
fn the_system_keys_are_known_by_their_virtual_key() {
    let rows = [
        ((0x5b, 0x5b, FLAG_EXTENDED), down(0x1_005b)),
        ((0x5c, 0x5c, FLAG_EXTENDED | FLAG_UP), up(0x1_005c)),
        ((0x09, 0x0f, 0), down(0x0f)),
        ((0x1b, 0x01, FLAG_UP), up(0x01)),
        ((0x2c, 0x37, FLAG_EXTENDED), down(0x1_0037)),
        ((0x2c, 0x54, 0), down(0x1_0037)),
        ((0x2c, 0x37, FLAG_EXTENDED | FLAG_UP), up(0x1_0037)),
        ((0x5b, 0, FLAG_INJECTED), down(0x1_005b)),
        ((0x09, 0, FLAG_INJECTED), down(0x0f)),
    ];
    for ((vk, scan, flags), expected) in rows {
        assert_eq!(
            hook_event_key(vk, scan, flags),
            expected,
            "{vk:#x} {scan:#x}"
        );
    }
}

/// What the hook sees that is no key is passed on to the system, never posted. A made-up
/// shift posted would hold Shift down on the host; Pause's scan code is Num Lock's; an
/// injected character's "scan code" is the character, and AltGr's fake Control is the
/// system's own.
#[test]
fn hook_events_that_are_no_key_are_passed_on() {
    let rows = [
        ("no scan code", (0x41, 0, FLAG_INJECTED)),
        ("no virtual key", (0xff, 0x2a, FLAG_EXTENDED)),
        ("overrun", (0x41, 0xff, 0)),
        ("made-up left shift", (0xa0, 0x2a, FLAG_EXTENDED)),
        ("made-up right shift as Shift", (0x10, 0x36, FLAG_EXTENDED)),
        ("Pause", (0x13, 0x45, 0)),
        ("Pause up", (0x13, 0x45, FLAG_UP)),
        ("an injected character", (0xe7, 0x61, FLAG_INJECTED)),
        ("AltGr's fake Control", (0xa2, 0x21d, 0)),
    ];
    for (name, (vk, scan, flags)) in rows {
        assert_eq!(hook_event_key(vk, scan, flags), None, "{name}");
    }
}

/// A key the wire has no usage for would reach nobody if the hook swallowed it, so it stays
/// the desktop's, as before the hook took every key: the volume keys keep working in
/// fullscreen. Every key the wire carries is forwarded.
#[cfg(windows)]
#[test]
fn keys_the_wire_does_not_carry_stay_with_the_desktop() {
    use super::hook::forwarded_key;
    let local = [
        ("volume up", (0xaf, 0x30, FLAG_EXTENDED)),
        ("mute", (0xad, 0x20, FLAG_EXTENDED)),
        ("play", (0xb3, 0x22, FLAG_EXTENDED)),
        ("Break", (0x03, 0x46, FLAG_EXTENDED)),
    ];
    for (name, (vk, scan, flags)) in local {
        assert!(hook_event_key(vk, scan, flags).is_some(), "{name}");
        assert_eq!(forwarded_key(vk, scan, flags), None, "{name}");
    }
    let forwarded = [
        (0x41, 0x1e, 0),
        (0x5b, 0x5b, FLAG_EXTENDED),
        (0x2c, 0x54, 0),
        (0x90, 0x45, FLAG_EXTENDED),
        (0xa1, 0x36, FLAG_EXTENDED),
        (0x7c, 0x64, FLAG_INJECTED),
    ];
    for (vk, scan, flags) in forwarded {
        assert_eq!(
            forwarded_key(vk, scan, flags),
            hook_event_key(vk, scan, flags),
            "{vk:#x}"
        );
        assert!(forwarded_key(vk, scan, flags).is_some(), "{vk:#x}");
    }
}

/// While the hook is held Alt+F4 is the remote computer's: the window must not take it for
/// its own close. With the hook not held it still closes, and no other key is touched.
#[test]
fn alt_f4_is_kept_from_the_window_only_while_the_hook_is_held() {
    assert!(keeps_alt_f4_from_window(true, 0x73));
    assert!(!keeps_alt_f4_from_window(false, 0x73));
    for other in [0x41, 0x09, 0x1b, 0x72, 0x74] {
        assert!(!keeps_alt_f4_from_window(true, other), "{other:#x}");
    }
}

const PICTURE: Rect = Rect {
    x: 100.0,
    y: 50.0,
    width: 800.0,
    height: 400.0,
};

/// The wire's pointer runs 0 to 65535 across the picture, not across the window: the bars
/// beside an aspect-fit picture are no part of the host's screen.
#[test]
fn a_position_is_measured_across_the_picture() {
    assert_eq!(wire_point(PICTURE, 100.0, 50.0, false), Some((0, 0)));
    assert_eq!(
        wire_point(PICTURE, 500.0, 250.0, false),
        Some((32768, 32768))
    );
    assert_eq!(
        wire_point(PICTURE, 900.0, 450.0, false),
        Some((65535, 65535))
    );
    assert_eq!(wire_point(PICTURE, 99.0, 250.0, false), None);
    assert_eq!(wire_point(PICTURE, 500.0, 451.0, false), None);
}

/// While a button is held the pointer is captured, and a position outside the picture is
/// its nearest edge, so a drag does not stop at the bars.
#[test]
fn a_captured_position_clamps_to_the_edge() {
    assert_eq!(wire_point(PICTURE, -40.0, 250.0, true), Some((0, 32768)));
    assert_eq!(
        wire_point(PICTURE, 2000.0, 900.0, true),
        Some((65535, 65535))
    );
    let empty = Rect {
        width: 0.0,
        ..PICTURE
    };
    assert_eq!(wire_point(empty, 100.0, 50.0, true), None);
}

/// The first press captures the pointer and the last release lets it go. A release of a
/// button that did not go down over the picture is not the host's.
#[test]
fn buttons_capture_from_the_first_press_to_the_last_release() {
    let mut buttons = Buttons::default();
    assert_eq!(buttons.release(MouseButton::Primary), None);
    assert!(buttons.press(MouseButton::Primary));
    assert!(!buttons.press(MouseButton::Secondary));
    assert!(buttons.is_any_down());
    assert_eq!(buttons.release(MouseButton::Primary), Some(false));
    assert_eq!(buttons.release(MouseButton::Primary), None);
    assert_eq!(buttons.release(MouseButton::Secondary), Some(true));
    assert!(!buttons.is_any_down());

    assert!(buttons.press(MouseButton::Middle));
    assert!(!buttons.press(MouseButton::Primary));
    assert!(!buttons.press(MouseButton::Back));
    assert!(!buttons.press(MouseButton::Forward));
    assert_eq!(
        buttons.take_all(),
        vec![
            MouseButton::Primary,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
        ]
    );
    assert!(!buttons.is_any_down());
}

/// The wire's wheel step is the web viewer's: pixels, positive down and right, 100 to a
/// notch. Windows counts 120 to a notch, positive up and right.
#[test]
fn a_wheel_notch_is_a_hundred_pixels_with_the_wire_s_signs() {
    assert_eq!(wheel_pixels(120, false), -100.0);
    assert_eq!(wheel_pixels(-120, false), 100.0);
    assert_eq!(wheel_pixels(120, true), 100.0);
    assert_eq!(wheel_pixels(-60, true), -50.0);
}

fn shape(width: u16, height: u16, scale: u8, rgba: &[u8]) -> Shape<'_> {
    Shape {
        width,
        height,
        hotspot_x: 0,
        hotspot_y: 0,
        scale,
        rgba,
    }
}

/// A shape at the display's own scale keeps its pixels, in the byte order a Windows bitmap
/// has.
#[test]
fn a_shape_at_the_display_s_scale_is_only_reordered() {
    let rgba = [1, 2, 3, 255, 4, 5, 6, 128];
    let pixels = cursor::for_display(
        Shape {
            hotspot_x: 1,
            ..shape(2, 1, 1, &rgba)
        },
        96,
    );
    assert_eq!(
        pixels,
        Some(Pixels {
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            bgra: vec![3, 2, 1, 255, 6, 5, 4, 128],
        })
    );
}

/// A Retina host's shape has two pixels to the point. On a display at 100 % it is drawn at
/// half its pixels with its hotspot halved, and at 150 % at three quarters; left as it is, the
/// cursor would be twice the host's size and click beside its tip.
#[test]
fn a_shape_is_sized_for_the_display_and_its_hotspot_with_it() {
    let rgba = vec![255u8; 32 * 32 * 4];
    let source = Shape {
        hotspot_x: 8,
        hotspot_y: 20,
        ..shape(32, 32, 2, &rgba)
    };
    let small = cursor::for_display(source, 96).expect("a shape");
    assert_eq!((small.width, small.height), (16, 16));
    assert_eq!((small.hotspot_x, small.hotspot_y), (4, 10));
    assert_eq!(small.bgra.len(), 16 * 16 * 4);
    let larger = cursor::for_display(source, 144).expect("a shape");
    assert_eq!((larger.width, larger.height), (24, 24));
    assert_eq!((larger.hotspot_x, larger.hotspot_y), (6, 15));
}

/// Pixels are averaged with their alpha multiplied in: a transparent pixel's colour must not
/// tint its neighbour, or a red cursor gets a green fringe.
#[test]
fn a_transparent_pixel_does_not_colour_its_neighbours() {
    let rgba = [
        255, 0, 0, 255, 0, 255, 0, 0, //
        255, 0, 0, 255, 0, 255, 0, 0,
    ];
    let pixels = cursor::for_display(shape(2, 2, 2, &rgba), 96).expect("a shape");
    assert_eq!((pixels.width, pixels.height), (1, 1));
    assert_eq!(pixels.bgra, vec![0, 0, 255, 128]);
}

#[test]
fn a_shape_whose_pixels_do_not_match_its_size_is_refused() {
    assert_eq!(cursor::for_display(shape(2, 2, 1, &[0; 12]), 96), None);
    assert_eq!(cursor::for_display(shape(0, 2, 1, &[]), 96), None);
    assert_eq!(cursor::for_display(shape(1, 1, 0, &[0; 4]), 96), None);
}

/// The mask says which pixels are see-through, one bit a pixel from the left, each row
/// padded to 16 bits. Without it a cursor with no opaque pixel is drawn as a black square.
#[test]
fn the_mask_marks_the_transparent_pixels() {
    let mut bgra = vec![0u8; 9 * 2 * 4];
    for opaque in [0usize, 8, 9] {
        bgra[opaque * 4 + 3] = 255;
    }
    let pixels = Pixels {
        width: 9,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        bgra,
    };
    assert_eq!(
        cursor::mask(&pixels),
        vec![0b0111_1111, 0b0111_1111, 0b0111_1111, 0b1111_1111]
    );
}

/// What the system cursor is over the window. The host's shape shows only while what is
/// clicked goes to the host; a host that draws its own cursor into the picture gets none of
/// ours over it; everywhere else it is the arrow.
#[test]
fn the_cursor_is_the_host_s_only_while_the_view_controls() {
    let rows = [
        (true, Held::Controlling, true, Some(7), Shown::Shape(7)),
        (true, Held::Controlling, true, None, Shown::Arrow),
        (true, Held::Controlling, false, None, Shown::Hidden),
        (true, Held::Controlling, false, Some(7), Shown::Hidden),
        (false, Held::Controlling, true, Some(7), Shown::Arrow),
        (false, Held::Controlling, false, None, Shown::Arrow),
        (true, Held::Released, true, Some(7), Shown::Arrow),
        (true, Held::Released, false, None, Shown::Arrow),
        (true, Held::Paused, true, Some(7), Shown::Arrow),
        (true, Held::ViewOnly, false, None, Shown::Arrow),
    ];
    for (over, held, feature, current, expected) in rows {
        assert_eq!(
            cursor::shown(over, held, feature, current),
            expected,
            "{over} {held:?} {feature} {current:?}"
        );
    }
}
