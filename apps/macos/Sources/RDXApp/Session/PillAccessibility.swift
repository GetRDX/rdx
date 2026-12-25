import AppKit
import RDXCore

enum PillAccessibility {
    /// The Path control's spoken label carries the path word, which is all the control shows.
    static func pathLabel(base: String, word: String) -> String {
        base + ", " + word
    }

    /// A command's text for the eye. The core words a command for VoiceOver with its switch
    /// state ("Local pointer, off"); a menu row shows the state by its checkmark instead.
    static func visibleText(_ spoken: String) -> String {
        for suffix in [", on", ", off"] where spoken.hasSuffix(suffix) {
            return String(spoken.dropLast(suffix.count))
        }
        return spoken
    }
}

/// Feeding the pill's machine the pointer.
enum PillPointer {
    /// A point outside the view, which the machine reads as the pointer having left it.
    private static let outside = NSPoint(x: -1, y: -1)

    /// `point` is in points from the view's top-left corner, or nil when the pointer left.
    static func report(to toolbar: Toolbar, at point: NSPoint?, width: CGFloat, buttonHeld: Bool, now: UInt64) {
        let at = point ?? outside
        toolbar.pointer(x: Double(at.x), y: Double(at.y), width: Double(width), buttonHeld: buttonHeld, nowMs: now)
    }
}
