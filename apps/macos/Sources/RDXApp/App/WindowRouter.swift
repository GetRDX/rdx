import RDXCore

extension SessionState {
    /// Whether the session can still present: only a session that has not ended keeps the
    /// app from giving way to another build's launch.
    var isRunning: Bool {
        switch self {
        case .connecting, .presenting, .recovering: return true
        case .failed, .ended: return false
        }
    }

    var isPresenting: Bool {
        if case .presenting = self { return true }
        return false
    }
}

/// One session window, as the router knows it. A guest link's window is one too, with no
/// owner's number.
struct SessionSlot: Equatable {
    /// The shell's own number for the window.
    let id: Int
    /// The owner's number for the window, app-wide, when the owner opened it.
    let admitted: UInt64?
    var isRunning = true
    /// The person (or Quit) asked for it to close; it stays until the core reports the end.
    var isClosing = false
}

/// What the app does with the windows it keeps: the decisions, apart from AppKit. Windows
/// are the shell's; this holds only what it must answer from.
struct WindowRouter {
    private(set) var sessions: [SessionSlot] = []
    private var nextID = 1

    /// What the owner's request to show an admitted session comes to.
    enum Admit: Equatable {
        /// A window for it is opened.
        case open
        /// The window it had is shown the next attempt.
        case nextAttempt(Int)
        /// The window is closing: nothing is shown in it.
        case ignore
    }

    func admit(window: UInt64) -> Admit {
        guard let slot = slot(admitted: window) else { return .open }
        return slot.isClosing ? .ignore : .nextAttempt(slot.id)
    }

    func slot(admitted window: UInt64) -> SessionSlot? {
        sessions.first { $0.admitted == window }
    }

    mutating func add(admitted: UInt64?) -> Int {
        let id = nextID
        nextID += 1
        sessions.append(SessionSlot(id: id, admitted: admitted))
        return id
    }

    mutating func setRunning(_ id: Int, _ isRunning: Bool) {
        update(id) { $0.isRunning = isRunning }
    }

    mutating func setClosing(_ id: Int) {
        update(id) { $0.isClosing = true }
    }

    mutating func remove(_ id: Int) {
        sessions.removeAll { $0.id == id }
    }

    /// What the instance is told: the windows that are open (every session window, an ended
    /// one included, which keeps the app), and the sessions among them that have not ended.
    var counts: (open: UInt32, running: UInt32) {
        (UInt32(sessions.count), UInt32(sessions.filter(\.isRunning).count))
    }

    private mutating func update(_ id: Int, _ change: (inout SessionSlot) -> Void) {
        guard let index = sessions.firstIndex(where: { $0.id == id }) else { return }
        change(&sessions[index])
    }
}
