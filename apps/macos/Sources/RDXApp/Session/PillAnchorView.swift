import AppKit
import RDXCore

/// Where a person left the pill's anchor, for the session windows that open later: a user
/// default of this app, as a fraction of the window's width. The core reads anything that is
/// not a fraction from 0 to 1 as the centre.
enum PillAnchorPlace {
    private static let key = "PillAnchor"

    static func saved() -> Double? {
        UserDefaults.standard.object(forKey: key) as? Double
    }

    static func save(_ fraction: Double) {
        UserDefaults.standard.set(fraction, forKey: key)
    }
}

/// The pill's anchor: a small chevron at the top edge that reveals the pill when the pointer
/// is over it and can be dragged along the edge. The pill's machine decides; this view only
/// draws and hands on its presses and drags. Nothing pressed or dragged here reaches the
/// remote computer: the video view never sees the press, and the window reports its moves to
/// the machine alone while the pointer is over chrome.
@MainActor
final class PillAnchorView: NSView {
    /// The primary button went down here, or moved while held, or came up: `x` is in the
    /// coordinates of the view this one stands in.
    var onPress: ((CGFloat) -> Void)?
    var onDrag: ((CGFloat) -> Void)?
    var onRelease: (() -> Void)?
    /// VoiceOver pressed it.
    var onActivate: (() -> Void)?

    /// Faint over the picture, clearer under the pointer; stays visible while mic is live.
    private static let restingAlpha: CGFloat = 0.55
    private static let micActiveAlpha: CGFloat = 0.92
    private static let hoveredAlpha: CGFloat = 1
    private static let pulseAnimationKey = "rdx.mic.pulse"
    private let chevron = NSImageView()
    private let micDot = CALayer()
    private var tracking: NSTrackingArea?
    private var isHeld = false
    private var isHovered = false
    private(set) var isMicActive = false

    override var isFlipped: Bool { true }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.withAlphaComponent(0.45).cgColor
        layer?.borderColor = NSColor.white.withAlphaComponent(0.16).cgColor
        layer?.borderWidth = 0.5
        alphaValue = Self.restingAlpha
        let symbol = NSImage(systemSymbolName: "chevron.compact.down", accessibilityDescription: nil)
        chevron.image = symbol?.withSymbolConfiguration(.init(pointSize: 10, weight: .semibold))
        chevron.contentTintColor = .white
        chevron.imageScaling = .scaleProportionallyDown
        addSubview(chevron)
        micDot.backgroundColor = NSColor.systemRed.cgColor
        micDot.isHidden = true
        layer?.addSublayer(micDot)
        isHidden = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { return nil }

    /// Shown while the session presents. Hidden while held, the hold ends there: no release
    /// would come to a hidden view.
    func setShown(_ isShown: Bool) {
        guard isHidden == isShown else { return }
        isHidden = !isShown
        if !isShown, isHeld {
            isHeld = false
            onRelease?()
        }
        if !isShown {
            isHovered = false
            updateAlpha()
            updateMicPulse()
        } else {
            updateMicPulse()
        }
    }

    /// Shows or hides the persistent pulsing red live-microphone dot beside the chevron
    /// whenever `toolbar.micActiveIndicator()` is true (even while the pill auto-hides).
    func setMicActive(_ isActive: Bool) {
        guard isMicActive != isActive else { return }
        isMicActive = isActive
        micDot.isHidden = !isActive
        needsLayout = true
        updateAlpha()
        updateMicPulse()
    }

    private func updateAlpha() {
        if isHeld || isHovered {
            alphaValue = Self.hoveredAlpha
        } else {
            alphaValue = isMicActive ? Self.micActiveAlpha : Self.restingAlpha
        }
    }

    private func updateMicPulse() {
        micDot.removeAnimation(forKey: Self.pulseAnimationKey)
        guard isMicActive, !isHidden, !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion else {
            micDot.opacity = 1
            return
        }
        let pulse = CABasicAnimation(keyPath: "opacity")
        pulse.fromValue = 1.0
        pulse.toValue = 0.25
        pulse.duration = 0.85
        pulse.autoreverses = true
        pulse.repeatCount = .infinity
        pulse.timingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
        micDot.add(pulse, forKey: Self.pulseAnimationKey)
    }

    override func layout() {
        super.layout()
        layer?.cornerRadius = bounds.height / 2
        if isMicActive {
            let dotSize: CGFloat = 6
            chevron.frame = NSRect(x: 2, y: 0, width: max(0, bounds.width - dotSize - 6), height: bounds.height)
            micDot.frame = NSRect(x: bounds.width - dotSize - 4, y: (bounds.height - dotSize) / 2,
                                  width: dotSize, height: dotSize)
            micDot.cornerRadius = dotSize / 2
        } else {
            chevron.frame = bounds
        }
    }

    override func updateTrackingAreas() {
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(rect: .zero, options: [.inVisibleRect, .activeInKeyWindow, .mouseEnteredAndExited],
                                  owner: self, userInfo: nil)
        tracking = area
        addTrackingArea(area)
        super.updateTrackingAreas()
    }

    override func resetCursorRects() {
        addCursorRect(bounds, cursor: .openHand)
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseEntered(with event: NSEvent) {
        isHovered = true
        updateAlpha()
    }

    override func mouseExited(with event: NSEvent) {
        isHovered = false
        updateAlpha()
    }

    private func x(_ event: NSEvent) -> CGFloat {
        (superview ?? self).convert(event.locationInWindow, from: nil).x
    }

    override func mouseDown(with event: NSEvent) {
        isHeld = true
        updateAlpha()
        onPress?(x(event))
    }

    override func mouseDragged(with event: NSEvent) {
        guard isHeld else { return }
        onDrag?(x(event))
    }

    override func mouseUp(with event: NSEvent) {
        guard isHeld else { return }
        isHeld = false
        let local = convert(event.locationInWindow, from: nil)
        isHovered = bounds.contains(local)
        updateAlpha()
        onRelease?()
    }

    // Other buttons over the anchor belong to it too, and do nothing.
    override func rightMouseDown(with event: NSEvent) {}
    override func otherMouseDown(with event: NSEvent) {}
    override func scrollWheel(with event: NSEvent) {}

    // MARK: Accessibility

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .button }
    override func accessibilityLabel() -> String? {
        isMicActive ? pillAnchorLabel() + ", " + Words.microphone.micLive : pillAnchorLabel()
    }

    override func accessibilityPerformPress() -> Bool {
        onActivate?()
        return true
    }
}
