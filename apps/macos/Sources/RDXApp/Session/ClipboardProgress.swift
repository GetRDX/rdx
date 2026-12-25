import RDXCore

/// How a clipboard action ended. `direction` is nil for the answer to a request for access.
struct ClipboardOutcome: Equatable {
    let direction: ClipboardDirection?
    let status: ClipboardStatus
}

/// Where the pill's clipboard menu stands, from the events the core gave and from the end of
/// the session. The text never comes here.
struct ClipboardProgress: Equatable {
    private(set) var running: ClipboardDirection?
    /// The number of the action under way, as its `Started` gave it.
    private var runningOperation: UInt64?
    private(set) var needsAccess = false
    private(set) var outcome: ClipboardOutcome?

    var isRunning: Bool { running != nil }

    mutating func apply(_ event: ClipboardEvent) {
        switch event {
        case .started(let direction, let operation):
            running = direction
            runningOperation = operation
            // What the last action came to is not this one's result.
            outcome = nil
        case .ended(let direction, let status, _, let operation):
            // The end of another action, such as an agent's ask refused while this one runs,
            // is not this one's.
            if running != nil && operation != runningOperation { return }
            running = nil
            runningOperation = nil
            outcome = ClipboardOutcome(direction: direction, status: status)
            if status == .setupRequired { needsAccess = true }
            if status == .success { needsAccess = false }
        case .access(let status):
            outcome = ClipboardOutcome(direction: nil, status: status)
            needsAccess = status != .success
        // The window shows these as toasts of their own.
        case .keysNotice:
            break
        }
    }

    /// An action under way when the session ends gets no `Ended` from the core, and it is not
    /// known whether the destination's clipboard changed.
    mutating func sessionEnded() {
        guard let direction = running else { return }
        running = nil
        runningOperation = nil
        outcome = ClipboardOutcome(direction: direction, status: .unknown)
    }
}
