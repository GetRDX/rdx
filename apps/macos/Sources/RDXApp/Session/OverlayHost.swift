import AppKit
import SwiftUI

/// A SwiftUI overlay above the video, in an `NSHostingView` of exactly its own size so that
/// it takes pointer events only where it draws. A hidden overlay leaves the layer tree
/// (`isHidden`), which leaves the Metal layer the window's only content.
///
/// Motion (viewer shell design, section 14): in over 120 ms with a 6 pt slide, out over
/// 200 ms; with Reduce Motion, opacity only over 80 ms.
@MainActor
final class OverlayHost: NSHostingView<AnyView> {
    /// Called, off the layout pass, when what the view needs changed.
    var onSizeChange: (() -> Void)?
    /// Whether it is, or is going to be, on screen.
    private(set) var wantsShown = true
    /// Only the pill ever takes the keyboard, and only by the chord: the card and the toast
    /// never do.
    var takesKeyboard = false
    private var generation = 0

    convenience init<Content: View>(_ content: Content) {
        self.init(rootView: AnyView(content))
        sizingOptions = [.intrinsicContentSize]
        wantsLayer = true
    }

    required init(rootView: AnyView) {
        super.init(rootView: rootView)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { return nil }

    override func invalidateIntrinsicContentSize() {
        super.invalidateIntrinsicContentSize()
        DispatchQueue.main.async { [weak self] in self?.onSizeChange?() }
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func hitTest(_ point: NSPoint) -> NSView? {
        wantsShown ? super.hitTest(point) : nil
    }

    override var acceptsFirstResponder: Bool { takesKeyboard }

    /// The video under an overlay may hide or reshape the system cursor; over the overlay it
    /// is the arrow.
    override func resetCursorRects() {
        addCursorRect(bounds, cursor: .arrow)
    }

    func setShown(_ isShown: Bool) {
        guard isShown != wantsShown else { return }
        wantsShown = isShown
        generation += 1
        let mine = generation
        let isReduced = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        if isShown {
            isHidden = false
            if !isReduced {
                let slide = CABasicAnimation(keyPath: "transform.translation.y")
                slide.fromValue = -6
                slide.toValue = 0
                slide.duration = 0.12
                slide.timingFunction = CAMediaTimingFunction(name: .easeOut)
                layer?.add(slide, forKey: "slide")
            }
            NSAnimationContext.runAnimationGroup { context in
                context.duration = isReduced ? 0.08 : 0.12
                context.timingFunction = CAMediaTimingFunction(name: .easeOut)
                animator().alphaValue = 1
            }
        } else {
            let duration = isReduced ? 0.08 : 0.2
            NSAnimationContext.runAnimationGroup { context in
                context.duration = duration
                context.timingFunction = CAMediaTimingFunction(name: .easeIn)
                animator().alphaValue = 0
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + duration) { [weak self] in
                // Only the newest request decides: a show that followed has made it visible.
                if let self, self.generation == mine { self.isHidden = true }
            }
        }
    }

    /// Hidden with no motion, for the first layout.
    func hideAtOnce() {
        wantsShown = false
        generation += 1
        alphaValue = 0
        isHidden = true
    }
}

/// The overlays a session window holds, each in a host of its own.
@MainActor
enum Overlays {
    static func pill(_ model: SessionModel) -> OverlayHost { OverlayHost(PillView(model: model)) }
    static func card(_ model: SessionModel) -> OverlayHost { OverlayHost(StateCardOverlay(model: model)) }
    static func stats(_ model: SessionModel) -> OverlayHost { OverlayHost(StatsPanel(model: model)) }
    static func toast(_ model: SessionModel) -> OverlayHost { OverlayHost(ToastOverlay(model: model)) }
}
