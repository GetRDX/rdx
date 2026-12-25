/// When the poor-connection toast shows and when it leaves (viewer shell design, section 5).
/// One at a time: a newer one replaces the shown one. It waits while a mouse button is held
/// and appears at the release, it stays 8 s of the time the pointer is not over it, and the
/// core withdrawing the condition removes it. Times are the shell's monotonic milliseconds.
struct ToastRules {
    static let shownFor: UInt64 = 8000

    private(set) var visible: Int?
    private var pending: Int?
    private var shownTime: UInt64 = 0
    private var last: (time: UInt64, isPointerOver: Bool)?

    mutating func show(_ id: Int) {
        pending = id
    }

    mutating func withdraw() {
        pending = nil
        visible = nil
    }

    mutating func update(now: UInt64, pointerOver: Bool, buttonHeld: Bool) {
        if visible != nil, let last, !last.isPointerOver {
            shownTime += now >= last.time ? now - last.time : 0
        }
        last = (now, pointerOver)
        if visible != nil, shownTime >= Self.shownFor { visible = nil }
        if let id = pending, !buttonHeld {
            visible = id
            pending = nil
            shownTime = 0
        }
    }

    /// The next monotonic timestamp in milliseconds at which `update` can change toast
    /// visibility, or nil when idle (no toast shown or pending, or hovering over a visible toast).
    func nextDeadlineMs(now: UInt64, pointerOver: Bool, buttonHeld: Bool) -> UInt64? {
        if pending != nil {
            return buttonHeld ? now + 100 : now
        }
        guard visible != nil, !pointerOver else { return nil }
        var elapsed = shownTime
        if let last, !last.isPointerOver, now >= last.time {
            elapsed += now - last.time
        }
        guard elapsed < Self.shownFor else { return now }
        return now + (Self.shownFor - elapsed)
    }
}
