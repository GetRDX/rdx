import XCTest
@testable import RDXApp

/// When a guest window may really close. The core lets go of a held button and says goodbye
/// to the host when it disconnects, which takes time; a window that closed (and let the app
/// end) before the session's end would leave the host's button down.
final class GuestWindowLifeTests: XCTestCase {
    func testTheFirstCloseDisconnectsAndWaitsForTheSessionsEndAndLaterOnesOnlyWait() {
        var life = GuestWindowLife()
        XCTAssertEqual(life.closeRequested(), .disconnectAndWait)
        XCTAssertEqual(life.closeRequested(), .wait)
        XCTAssertEqual(life.closeRequested(), .wait)
    }

    func testTheEndOfTheSessionClosesAWindowThatWasWaitingForIt() {
        var life = GuestWindowLife()
        _ = life.closeRequested()
        XCTAssertTrue(life.ended(), "a close waited for this end")
    }

    func testTheEndOfASessionNobodyAskedToCloseLeavesTheWindowOpenWithItsReason() {
        var life = GuestWindowLife()
        XCTAssertFalse(life.ended())
    }

    func testClosingAfterTheEndHasNothingLeftToWaitFor() {
        var life = GuestWindowLife()
        _ = life.ended()
        XCTAssertEqual(life.closeRequested(), .closeNow)
    }

    func testAnEndThatNeverComesIsGivenUpOnceAndOnlyForAWindowThatIsClosing() {
        var open = GuestWindowLife()
        XCTAssertFalse(open.givenUpWaiting(), "nothing waits on a window nobody closed")
        var closing = GuestWindowLife()
        _ = closing.closeRequested()
        XCTAssertTrue(closing.givenUpWaiting())
        XCTAssertFalse(closing.givenUpWaiting(), "the window is closed once")
    }
}
