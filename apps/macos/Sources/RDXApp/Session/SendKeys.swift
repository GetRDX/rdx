import RDXCore

struct KeyEvent: Equatable {
    let usage: UInt16
    let transition: KeyTransition
}

/// A modifier the person latched in the Send Keys menu for the next key typed.
enum LatchedModifier: CaseIterable, Hashable {
    case control, shift, option, command

    /// The key the core names on an Apple keyboard.
    var key: ModifierKey {
        switch self {
        case .control: return .control
        case .shift: return .shift
        case .option: return .alt
        case .command: return .meta
        }
    }

    /// The HID usage of the left key.
    var usage: UInt16 {
        switch self {
        case .control: return 0xe0
        case .shift: return 0xe1
        case .option: return 0xe2
        case .command: return 0xe3
        }
    }
}

struct SendKeysItem: Equatable {
    let title: String
    /// Modifiers in the order they go down, then the key.
    let chord: [UInt16]
}

enum SendKeys {
    /// The keys a shell cannot type for the person: the ones this computer takes for itself
    /// or keeps from the remote session. A fixed list for each platform of the host.
    static func items(for host: HostPlatform?) -> [SendKeysItem] {
        let control = LatchedModifier.control.usage
        let shift = LatchedModifier.shift.usage
        let option = LatchedModifier.option.usage
        let command = LatchedModifier.command.usage
        let tab: UInt16 = 0x2b
        switch host {
        case .macos:
            return [
                SendKeysItem(title: "⌘Tab", chord: [command, tab]),
                SendKeysItem(title: "⌘Space", chord: [command, 0x2c]),
                SendKeysItem(title: "⌃Space", chord: [control, 0x2c]),
                SendKeysItem(title: "⌘Q", chord: [command, 0x14]),
                SendKeysItem(title: "⌃⌘Q", chord: [control, command, 0x14]),
                SendKeysItem(title: "Mission Control", chord: [control, 0x52]),
            ]
        case .windows:
            return [
                SendKeysItem(title: "Alt+Tab", chord: [option, tab]),
                SendKeysItem(title: "Windows key", chord: [command]),
                SendKeysItem(title: "Ctrl+Shift+Esc", chord: [control, shift, 0x29]),
                SendKeysItem(title: "Alt+F4", chord: [option, 0x3d]),
            ]
        case .linux:
            return [
                SendKeysItem(title: "Alt+Tab", chord: [option, tab]),
                SendKeysItem(title: "Super key", chord: [command]),
                SendKeysItem(title: "Alt+F4", chord: [option, 0x3d]),
            ]
        case nil:
            return []
        }
    }

    /// The macOS Skydive voice-command chord (`⌃Space`). Strictly gated on
    /// `isMicReadyForVoiceCommand` when triggered from the 1-tap mic+Skydive helper so host
    /// dictation never starts before the host confirms `MIC_STATE::Active`.
    static let skydiveTalkChord = SendKeysItem(title: "⌃Space", chord: [LatchedModifier.control.usage, 0x2c])

    /// Returns the Skydive `⌃Space` chord only once `isMicReadyForVoiceCommand(state:)` is true.
    static func voiceCommandChord(for micState: MicUiState) -> SendKeysItem? {
        isMicReadyForVoiceCommand(state: micState) ? skydiveTalkChord : nil
    }

    /// The key at the end goes down and up with every modifier before it held.
    static func events(for chord: [UInt16]) -> [KeyEvent] {
        guard let key = chord.last else { return [] }
        let modifiers = chord.dropLast()
        return modifiers.map { KeyEvent(usage: $0, transition: .down) }
            + [KeyEvent(usage: key, transition: .down), KeyEvent(usage: key, transition: .up)]
            + modifiers.reversed().map { KeyEvent(usage: $0, transition: .up) }
    }
}

/// Modifiers latched for the next key: they go down with it and up when it is released, and
/// serve that one key.
struct LatchedKeys {
    var modifiers: Set<LatchedModifier> = []
    private var serving: (code: UInt16, usages: [UInt16])?

    /// The modifiers to put down before the press of `code`.
    mutating func begin(code: UInt16, isRepeat: Bool) -> [KeyEvent] {
        guard !isRepeat, !modifiers.isEmpty else { return [] }
        let usages = modifiers.map(\.usage).sorted()
        modifiers.removeAll()
        serving = (code, usages)
        return usages.map { KeyEvent(usage: $0, transition: .down) }
    }

    /// Input was given up: the core put up what was held, the latched modifiers among it, so
    /// the key's release has nothing left to put up.
    mutating func cancelServing() {
        serving = nil
    }

    /// The modifiers to put up after the release of `code`.
    mutating func end(code: UInt16) -> [KeyEvent] {
        guard let served = serving, served.code == code else { return [] }
        serving = nil
        return served.usages.reversed().map { KeyEvent(usage: $0, transition: .up) }
    }
}
