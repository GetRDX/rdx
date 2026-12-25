import RDXCore

/// The fixed words of the app's windows and menus. They are `rdx-words`', which the Windows
/// app reads too, handed over by the core: this app holds no sentence of its own. The words
/// that take a name, a state or the keyboard come from the core's functions where they are
/// shown (`windowTitle`, `pathWord`, `modifierName` and the like).
enum Words {
    static let all = appWords()
    /// The words of the quality controls and of the poor-connection notice.
    static let quality = qualityWords()
    /// The words of the Sound control's popover.
    static let sound = soundWords()
    /// The GUI-safe words of viewer-to-host microphone forwarding (`rdx_words::mic::*`).
    static let microphone = microphoneWords()
    /// The words of the Display menu and the pill's Display popover.
    static let display = displayWords()
}
