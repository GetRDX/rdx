/// When a guest window may really close. Closing asks the core to disconnect, which lets go
/// of a held button and says goodbye to the host; that takes a moment, and the window and the
/// app stay until the session reports its end.
struct GuestWindowLife {
    private var isClosing = false
    private var hasEnded = false
    private var isClosed = false

    enum Close: Equatable {
        /// The session is over: the window closes now.
        case closeNow
        /// The first close: disconnect, and close when the session ends.
        case disconnectAndWait
        /// Disconnecting already: nothing more to do.
        case wait
    }

    mutating func closeRequested() -> Close {
        if hasEnded { return .closeNow }
        guard !isClosing else { return .wait }
        isClosing = true
        return .disconnectAndWait
    }

    /// The session ended. True when a close waited for it, so the window closes now; otherwise
    /// the window stays open with the reason.
    mutating func ended() -> Bool {
        hasEnded = true
        return takeClose()
    }

    /// A session that never reported its end within the bound: true once, for a window that
    /// is closing.
    mutating func givenUpWaiting() -> Bool {
        takeClose()
    }

    private mutating func takeClose() -> Bool {
        guard isClosing, !isClosed else { return false }
        isClosed = true
        return true
    }
}
