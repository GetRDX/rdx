import AppKit
import RDXCore

/// The tab on the top edge of a window that shows one application's window: a small notch,
/// just above the picture where it covers none of the application, that shows the session's
/// pill and hides it again. It is a child window of the session window, so that it can stand
/// outside it and moves with it; where it stands is `AppStreamTabPlace`'s. It never becomes key
/// or activates the app by itself: a press is handed to the session window, which decides.
@MainActor
final class AppStreamTabPanel: NSPanel {
    let tabView = AppStreamTabView()

    init() {
        super.init(contentRect: NSRect(origin: .zero, size: AppStreamTabPlace.size),
                   styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true)
        isOpaque = false
        backgroundColor = .clear
        hasShadow = false
        isReleasedWhenClosed = false
        hidesOnDeactivate = false
        becomesKeyOnlyIfNeeded = true
        contentView = tabView
    }

    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    func stand(at place: AppStreamTabPlace) {
        if frame != place.frame { setFrame(place.frame, display: true) }
        tabView.isInside = place.isInside
    }
}

/// The tab's face: rounded where it stands free and square where it meets the window's edge, in
/// the system's colours for the app's appearance, faint until the pointer is over it.
@MainActor
final class AppStreamTabView: NSView {
    /// The tab was pressed, by the pointer or by VoiceOver.
    var onPress: (() -> Void)?
    var isInside = false {
        didSet { if isInside != oldValue { needsDisplay = true } }
    }
    /// What VoiceOver says of the tab: the core's word for what a press does now.
    var label = pillTabLabel(isOpen: false)
    /// Shows a red live-microphone dot on the top tab when microphone forwarding is live.
    var isMicActive = false {
        didSet {
            if isMicActive != oldValue {
                needsDisplay = true
                if !isHovered { alphaValue = isMicActive ? 0.92 : Self.restingAlpha }
            }
        }
    }

    private static let restingAlpha: CGFloat = 0.55
    private static let hoveredAlpha: CGFloat = 1
    private var tracking: NSTrackingArea?
    private var isHovered = false

    init() {
        super.init(frame: NSRect(origin: .zero, size: AppStreamTabPlace.size))
        alphaValue = Self.restingAlpha
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { return nil }

    override func draw(_ dirtyRect: NSRect) {
        let height = bounds.height
        // A rounded rectangle twice as high, cut by the bounds, rounds only the free edge.
        let shape = NSRect(x: bounds.minX, y: isInside ? bounds.minY : bounds.minY - height,
                           width: bounds.width, height: 2 * height)
        NSColor.windowBackgroundColor.setFill()
        NSBezierPath(roundedRect: shape, xRadius: height / 2, yRadius: height / 2).fill()
        let thickness = max(1, (height / 5).rounded())
        let grip = NSRect(x: bounds.minX + bounds.width * 0.3, y: bounds.midY - thickness / 2,
                          width: bounds.width * 0.4, height: thickness)
        NSColor.secondaryLabelColor.setFill()
        NSBezierPath(roundedRect: grip, xRadius: thickness / 2, yRadius: thickness / 2).fill()
        if isMicActive {
            let dotSize = min(6, max(4, height - 4))
            let dot = NSRect(x: bounds.maxX - dotSize - 5, y: bounds.midY - dotSize / 2,
                             width: dotSize, height: dotSize)
            NSColor.systemRed.setFill()
            NSBezierPath(ovalIn: dot).fill()
        }
    }

    override func updateTrackingAreas() {
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(rect: .zero, options: [.inVisibleRect, .activeAlways, .mouseEnteredAndExited],
                                  owner: self, userInfo: nil)
        tracking = area
        addTrackingArea(area)
        super.updateTrackingAreas()
    }

    override func resetCursorRects() {
        addCursorRect(bounds, cursor: .pointingHand)
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseEntered(with event: NSEvent) {
        isHovered = true
        alphaValue = Self.hoveredAlpha
    }
    override func mouseExited(with event: NSEvent) {
        isHovered = false
        alphaValue = isMicActive ? 0.92 : Self.restingAlpha
    }
    override func mouseDown(with event: NSEvent) { onPress?() }

    // MARK: Accessibility

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .button }
    override func accessibilityLabel() -> String? {
        isMicActive ? label + ", " + Words.microphone.micLive : label
    }

    override func accessibilityPerformPress() -> Bool {
        onPress?()
        return true
    }
}
