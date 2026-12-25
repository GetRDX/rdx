import AppKit
import RDXCore

/// The alert shown where the interface's window did not open (issue #722): one sentence and
/// two buttons, every word the core's (`launchAlertWords`). Whether it is shown at all, and how
/// often, is the core's rule (`LaunchRecovery`); this only asks the question.
@MainActor
enum LaunchAlert {
    enum Answer {
        case repair
        case quit
    }

    /// Says the sentence and nothing else, and asks. Repair is the default button and is never
    /// run unasked; Escape answers Quit.
    static func ask(_ words: LaunchAlertWords) -> Answer {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = words.sentence
        alert.addButton(withTitle: words.repair)
        let quit = alert.addButton(withTitle: words.quit)
        // Quit is not titled Cancel, so Escape is told to answer it.
        quit.keyEquivalent = "\u{1b}"
        NSApplication.shared.activate(ignoringOtherApps: true)
        return alert.runModal() == .alertFirstButtonReturn ? .repair : .quit
    }
}

/// The small window shown while a repair runs: a spinner and the core's one line, no buttons.
/// The repair runs off the main thread, so the window stays live until it answers.
@MainActor
final class RepairProgress {
    private let panel: NSPanel

    init(line: String) {
        let spinner = NSProgressIndicator()
        spinner.style = .spinning
        spinner.isIndeterminate = true
        spinner.controlSize = .small
        spinner.setAccessibilityLabel(line)
        spinner.startAnimation(nil)

        let label = NSTextField(labelWithString: line)
        let row = NSStackView(views: [spinner, label])
        row.orientation = .horizontal
        row.alignment = .centerY
        row.translatesAutoresizingMaskIntoConstraints = false

        let content = NSView()
        content.addSubview(row)
        // The system's standard spacing around the row.
        let views = ["row": row]
        content.addConstraints(NSLayoutConstraint.constraints(withVisualFormat: "H:|-[row]-|", metrics: nil, views: views))
        content.addConstraints(NSLayoutConstraint.constraints(withVisualFormat: "V:|-[row]-|", metrics: nil, views: views))

        // Titled only for its shape: no title, and no way to close it before the repair ends.
        panel = NSPanel(
            contentRect: .zero, styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false)
        // A panel hides when the app is deactivated by default, which would leave a repair running
        // behind a window that is gone.
        panel.hidesOnDeactivate = false
        panel.titleVisibility = .hidden
        panel.titlebarAppearsTransparent = true
        for button in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
            panel.standardWindowButton(button)?.isHidden = true
        }
        panel.isMovableByWindowBackground = true
        panel.isReleasedWhenClosed = false
        panel.level = .floating
        panel.contentView = content
        panel.setContentSize(content.fittingSize)
        panel.center()
    }

    func show() {
        NSApplication.shared.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
    }

    func close() {
        panel.orderOut(nil)
    }
}
