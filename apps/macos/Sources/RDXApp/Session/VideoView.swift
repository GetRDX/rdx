import AppKit
import RDXCore

/// The view the presenter's Metal layer fills, and the keyboard, pointer and wheel of the
/// remote session.
@MainActor
final class VideoView: NSView {
    weak var owner: SessionWindow?
    /// The system cursor over the picture.
    var cursor: NSCursor = .arrow {
        didSet {
            if cursor === oldValue { return }
            window?.invalidateCursorRects(for: self)
        }
    }
    private var tracking: NSTrackingArea?
    private var pressed: Set<Int> = []
    private var wheel = WheelAccumulator()
    private var keys = KeyForwarder()
    /// A press in an application's title bar, with its mouse-down, which goes to the host only
    /// once the press ends without having moved the window.
    private var titleBarPress: (press: TitleBarPress, down: NSEvent)?

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    /// The window moves only as the shell decides (`TitleBarPress`), also where the content
    /// lies under the window's hidden title bar.
    override var mouseDownCanMoveWindow: Bool { false }

    override func updateTrackingAreas() {
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(rect: .zero,
                                  options: [.inVisibleRect, .activeInKeyWindow, .mouseMoved, .mouseEnteredAndExited],
                                  owner: self, userInfo: nil)
        tracking = area
        addTrackingArea(area)
        super.updateTrackingAreas()
    }

    override func resetCursorRects() {
        addCursorRect(bounds, cursor: cursor)
    }

    override func layout() {
        super.layout()
        owner?.resized()
    }

    override func isAccessibilityElement() -> Bool { true }

    // MARK: Keys

    override func keyDown(with event: NSEvent) {
        guard let owner else { return }
        if KeyRules.isPillChord(keyCode: event.keyCode, flags: event.modifierFlags, keys: owner.model.shortcutKeys) {
            if !event.isARepeat { owner.togglePillChord() }
            return
        }
        if KeyRules.isMicChord(keyCode: event.keyCode, flags: event.modifierFlags, keys: owner.model.shortcutKeys) {
            if !event.isARepeat { owner.micChordPressed() }
            return
        }
        if KeyRules.takesInput(keyCode: event.keyCode, flags: event.modifierFlags, input: owner.model.input) {
            owner.takeInput()
            return
        }
        if KeyRules.isReleaseChord(keyCode: event.keyCode, flags: event.modifierFlags, keys: owner.model.shortcutKeys) { owner.releaseChordTyped() }
        owner.key(code: event.keyCode, transition: keys.pressed(event.keyCode, isRepeat: event.isARepeat))
    }

    override func keyUp(with event: NSEvent) {
        if keys.released(event.keyCode) { owner?.key(code: event.keyCode, transition: .up) }
    }

    // The rule for key equivalents while the video has the keyboard: the app's own menu is
    // asked first and keeps what it has an item for (Quit, Close, full screen); every other
    // combination goes to the remote computer. A shortcut added to the menu is therefore
    // taken from the remote session, so add one only when it must stay local.
    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard event.type == .keyDown, window?.firstResponder === self else { return false }
        if NSApplication.shared.mainMenu?.performKeyEquivalent(with: event) == true {
            // The remote computer saw the modifiers go down and never sees the key: put them
            // up now, or Control and Command would stay held there after Ctrl+Cmd+F. The
            // key's own release is not sent, as it never went down.
            releaseHeldKeys()
            owner?.menuCommandRan()
            return true
        }
        keyDown(with: event)
        return true
    }

    override func flagsChanged(with event: NSEvent) {
        guard let change = ModifierKeys.change(keyCode: event.keyCode, rawFlags: event.modifierFlags.rawValue)
        else { return }
        let code = event.keyCode
        switch change {
        case .tap:
            owner?.modifierKey(code: code, transition: .down)
            owner?.modifierKey(code: code, transition: .up)
        case .down:
            owner?.modifierKey(code: code, transition: keys.pressed(code, isRepeat: false))
        case .up:
            if keys.released(code) { owner?.modifierKey(code: code, transition: .up) }
        }
    }

    // MARK: Pointer

    private func position(_ event: NSEvent, clamp: Bool) -> (UInt16, UInt16)? {
        owner?.point(convert(event.locationInWindow, from: nil), clamp: clamp)
    }

    private var isAnyButtonHeld: Bool { NSEvent.pressedMouseButtons != 0 }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseMoved(with event: NSEvent) {
        let local = convert(event.locationInWindow, from: nil)
        owner?.pointerMoved(to: local, buttonHeld: isAnyButtonHeld)
        // Over the pill or the toast the pointer belongs to them, not to the remote computer.
        if owner?.isOverChrome(local) == true { return }
        if let (x, y) = position(event, clamp: !pressed.isEmpty) { owner?.pointer(x: x, y: y) }
    }
    override func mouseDragged(with event: NSEvent) {
        if var held = titleBarPress, let window {
            if let origin = held.press.moved(to: window.convertPoint(toScreen: event.locationInWindow)) {
                window.setFrameOrigin(origin)
            }
            titleBarPress = held
            return
        }
        mouseMoved(with: event)
    }
    override func rightMouseDragged(with event: NSEvent) { mouseMoved(with: event) }
    override func otherMouseDragged(with event: NSEvent) { mouseMoved(with: event) }

    override func mouseExited(with event: NSEvent) {
        owner?.pointerMoved(to: nil, buttonHeld: isAnyButtonHeld)
    }

    private func button(_ event: NSEvent, down: Bool) {
        if down {
            window?.makeFirstResponder(self)
            // A click takes input back after the release chord or after the pill had the keyboard.
            owner?.takeInput()
        }
        let button: Button
        switch event.buttonNumber {
        case 0: button = .primary
        case 1: button = .secondary
        case 2: button = .middle
        case 3: button = .back
        case 4: button = .forward
        default: return
        }
        guard down || pressed.contains(event.buttonNumber),
              let (x, y) = position(event, clamp: !down) else { return }
        if down {
            pressed.insert(event.buttonNumber)
            owner?.desktopClicked()
        } else {
            pressed.remove(event.buttonNumber)
        }
        owner?.button(button, down: down, x: x, y: y)
    }
    /// The remote window's title bar is in the picture of an application's window: a press there
    /// waits, and becomes a click on the host or a move of this window.
    override func mouseDown(with event: NSEvent) {
        guard let window, owner?.isInAppTitleBar(convert(event.locationInWindow, from: nil)) == true else {
            button(event, down: true)
            return
        }
        window.makeFirstResponder(self)
        owner?.takeInput()
        let press = TitleBarPress(at: window.convertPoint(toScreen: event.locationInWindow), windowOrigin: window.frame.origin)
        titleBarPress = (press, event)
    }

    override func mouseUp(with event: NSEvent) {
        guard let held = titleBarPress else {
            button(event, down: false)
            return
        }
        titleBarPress = nil
        if held.press.isDragging { return }
        button(held.down, down: true)
        button(event, down: false)
    }

    override func rightMouseDown(with event: NSEvent) { button(event, down: true) }
    override func rightMouseUp(with event: NSEvent) { button(event, down: false) }
    override func otherMouseDown(with event: NSEvent) { button(event, down: true) }
    override func otherMouseUp(with event: NSEvent) { button(event, down: false) }

    override func scrollWheel(with event: NSEvent) {
        let local = convert(event.locationInWindow, from: nil)
        guard owner?.isOverChrome(local) != true,
              let (x, y) = position(event, clamp: false),
              let (dx, dy) = wheel.steps(deltaX: event.scrollingDeltaX, deltaY: event.scrollingDeltaY,
                                        precise: event.hasPreciseScrollingDeltas) else { return }
        owner?.wheel(x: x, y: y, dx: dx, dy: dy)
    }

    // MARK: Input held and given up

    /// Puts up what the remote computer holds and takes input again where this view still
    /// has the keyboard.
    func releaseHeldKeys() {
        keys.releaseAll()
        wheel = WheelAccumulator()
        owner?.focus(false)
        if window?.firstResponder === self, KeyRules.retakesInput(isReleasedByChord: owner?.isReleasedByChord ?? false) {
            owner?.focus(true)
        }
    }

    func releaseInput() {
        owner?.micChordReleased()
        titleBarPress = nil
        pressed.removeAll()
        wheel = WheelAccumulator()
        keys.releaseAll()
        owner?.focus(false)
    }

    override func becomeFirstResponder() -> Bool {
        owner?.focus(true)
        let isAccepted = super.becomeFirstResponder()
        if isAccepted { owner?.videoKeyboardChanged(true) }
        return isAccepted
    }

    override func resignFirstResponder() -> Bool {
        releaseInput()
        let isAccepted = super.resignFirstResponder()
        if isAccepted { owner?.videoKeyboardChanged(false) }
        return isAccepted
    }
}
