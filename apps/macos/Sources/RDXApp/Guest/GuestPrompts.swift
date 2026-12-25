import AppKit
import RDXCore

/// The two modal questions a guest link asks: where it goes, when it goes anywhere but this
/// build's own relay or this computer, and why a link opened nothing. Every word is the core's.
@MainActor
enum GuestPrompts {
    /// Asks, every time and with no way to remember an answer, whether to open a link that
    /// goes to `check.host`. True when the person chose to connect.
    static func confirm(_ check: GuestLinkCheck) -> Bool {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = check.question
        // The first button is the default one; Escape answers the second, titled Cancel.
        alert.addButton(withTitle: check.connectTitle)
        alert.addButton(withTitle: check.cancelTitle)
        NSApplication.shared.activate(ignoringOtherApps: true)
        return alert.runModal() == .alertFirstButtonReturn
    }

    /// Says `sentence` and nothing else.
    static func refuse(_ sentence: String) {
        let alert = NSAlert()
        alert.alertStyle = .informational
        alert.messageText = sentence
        alert.addButton(withTitle: Words.all.close)
        NSApplication.shared.activate(ignoringOtherApps: true)
        alert.runModal()
    }
}
