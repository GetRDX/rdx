import RDXCore

/// Everything that must hold for the viewer to take the system's own keys (⌘Tab, ⌘Space,
/// Mission Control, ⌘Q and the like) for the remote computer.
struct SystemKeyInputs: Equatable {
    /// The person's setting for system shortcuts.
    var isEnabled: Bool
    var isFullscreen: Bool
    /// The session window is the key window and the app is the active one.
    var isKeyWindow: Bool
    var isAppActive: Bool
    /// The video view has the keyboard, not the pill.
    var hasKeyboard: Bool
    /// What the core said of input.
    var input: InputState?
    /// The session has not failed or ended.
    var isSessionLive: Bool

    var wantsCapture: Bool {
        isEnabled && isFullscreen && isKeyWindow && isAppActive && hasKeyboard
            && input == .controlling && isSessionLive
    }
}

enum SystemKeyStep: Equatable {
    case capture
    case release
}

/// Follows whether the system's keys are taken, and says what to do when that must change.
/// The Windows app's `HookGate` is its counterpart.
struct SystemKeyGate {
    private(set) var isCapturing = false

    /// What to do now that the inputs are these. The caller does it at once. A step the system
    /// refused is not tried again until the inputs change: the keys then stay the system's,
    /// as they were before this.
    mutating func settle(_ inputs: SystemKeyInputs) -> SystemKeyStep? {
        let isWanted = inputs.wantsCapture
        guard isWanted != isCapturing else { return nil }
        isCapturing = isWanted
        return isWanted ? .capture : .release
    }
}
