import AppKit
import RDXCore

/// The macOS virtual key codes (`kVK_*`) the shell reads itself. Every other key goes to the
/// core as it is.
enum MacKey {
    static let tab: UInt16 = 0x30
    static let capsLock: UInt16 = 0x39
    static let escape: UInt16 = 0x35
    static let t: UInt16 = 0x11
    static let m: UInt16 = 0x2e
}

/// What a `flagsChanged` event says about one modifier key.
enum ModifierChange: Equatable {
    case down
    case up
    /// A press and a release at once: Caps Lock reports one event for each press, whichever
    /// way the lock goes, and the host takes the press as the key.
    case tap
}

enum ModifierKeys {
    /// The device-dependent bits of `NSEvent.modifierFlags.rawValue` (`NX_DEVICE*KEYMASK`),
    /// which say which side of a pair is down.
    private static let deviceMasks: [UInt16: UInt] = [
        0x3b: 0x1, 0x38: 0x2, 0x3c: 0x4, 0x37: 0x8, 0x36: 0x10, 0x3a: 0x20, 0x3d: 0x40, 0x3e: 0x2000,
    ]

    static func change(keyCode: UInt16, rawFlags: UInt) -> ModifierChange? {
        if keyCode == MacKey.capsLock { return .tap }
        guard let mask = deviceMasks[keyCode] else { return nil }
        return rawFlags & mask == 0 ? .up : .down
    }
}

enum KeyRules {
    /// The modifiers that make a combination of keys. Caps Lock and the numeric-pad and
    /// function flags that come with arrow keys do not.
    private static let combining: NSEvent.ModifierFlags = [.control, .option, .command, .shift]

    /// The modifiers a session's own chords carry: `standard` is the chord's own (each has its
    /// own, as it always was), and every other choice replaces them with the pair it names
    /// (Alt is Option here).
    private static func modifiers(_ keys: ShortcutKeys, standard: NSEvent.ModifierFlags) -> NSEvent.ModifierFlags {
        switch keys {
        case .standard: return standard
        case .controlAlt: return [.control, .option]
        case .controlShift: return [.control, .shift]
        case .altShift: return [.option, .shift]
        }
    }

    /// What the Display menu's chords (a digit, an arrow) carry under `keys`.
    static func displayModifiers(_ keys: ShortcutKeys) -> NSEvent.ModifierFlags {
        modifiers(keys, standard: [.control, .option, .command])
    }

    /// Control+Option+Command+T pins and unpins the pill and moves the keyboard into it or
    /// back, under the standard shortcut keys. It is consumed here and never reaches the
    /// remote computer.
    static func isPillChord(keyCode: UInt16, flags: NSEvent.ModifierFlags, keys: ShortcutKeys) -> Bool {
        keyCode == MacKey.t && flags.intersection(combining) == modifiers(keys, standard: [.control, .option, .command])
    }

    /// Control+Option+Command+M under the standard shortcut keys (or `ShortcutKeys` + M)
    /// toggles microphone forwarding (or holds to talk when in Hold-to-Talk mode). Swallowed
    /// locally so neither key-down nor key-up reaches the remote computer.
    static func isMicChord(keyCode: UInt16, flags: NSEvent.ModifierFlags, keys: ShortcutKeys) -> Bool {
        keyCode == MacKey.m && flags.intersection(combining) == modifiers(keys, standard: [.control, .option, .command])
    }

    /// What the main menu keeps while the viewer takes the system's keys for the remote
    /// computer: Ctrl+Cmd+F, the way out of full screen, and the Display menu's chords
    /// (Ctrl+Opt+Cmd under the standard shortcut keys). Every other key, the menu's own Quit
    /// and Close included, goes to the remote computer. `characters` are the event's without
    /// modifiers, so that a layout that moves F is still read as F.
    static func keepsMenuKey(characters: String?, flags: NSEvent.ModifierFlags, keys: ShortcutKeys) -> Bool {
        let held = flags.intersection(combining)
        if held == displayModifiers(keys) { return true }
        return held == [.control, .command] && characters?.lowercased() == "f"
    }

    /// Ctrl+Opt+Shift+Escape under the standard shortcut keys, which gives input up until a
    /// click or Tab. The core reads it from the keys reported; the shell must know it too,
    /// since an ordinary loss of focus is followed by input being taken again and this is not.
    static func isReleaseChord(keyCode: UInt16, flags: NSEvent.ModifierFlags, keys: ShortcutKeys) -> Bool {
        keyCode == MacKey.escape && flags.intersection(combining) == modifiers(keys, standard: [.control, .option, .shift])
    }

    /// Whether input is taken again by something that is not a click or Tab: a menu shortcut
    /// that put the held keys up, or the window becoming key. After the release chord it is
    /// not; only a click or Tab ends that. After any other loss of focus it is.
    static func retakesInput(isReleasedByChord: Bool) -> Bool {
        !isReleasedByChord
    }

    /// Going full screen is an explicit act that takes input, as a click in the picture does,
    /// even after the release chord. It needs a presenting session and the key window; leaving
    /// full screen gives nothing up.
    static func fullScreenTakesInput(isEntering: Bool, isPresenting: Bool, isKeyWindow: Bool) -> Bool {
        isEntering && isPresenting && isKeyWindow
    }

    /// Tab, pressed alone while the view does not hold input, takes it (the pill's hint says
    /// "Click or Tab to the desktop to control"). Nothing else does but a click.
    static func takesInput(keyCode: UInt16, flags: NSEvent.ModifierFlags, input: InputState?) -> Bool {
        keyCode == MacKey.tab && input == .released && flags.intersection(combining).isEmpty
    }
}

/// Which keys the remote computer has seen go down. A key-up for any other key stays local:
/// a shortcut the app's menu took never went down there, and what a release of input put up
/// must not be put up twice.
struct KeyForwarder {
    private var down: Set<UInt16> = []

    /// The transition to report for a press, remembering that the key is down.
    mutating func pressed(_ code: UInt16, isRepeat: Bool) -> KeyTransition {
        down.insert(code)
        return isRepeat ? .repeat : .down
    }

    /// Whether the release is to be reported.
    mutating func released(_ code: UInt16) -> Bool {
        down.remove(code) != nil
    }

    /// Input was given up: the core put every key up, so none is down any more.
    mutating func releaseAll() {
        down.removeAll()
    }
}
