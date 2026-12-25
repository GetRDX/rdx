import AppKit
import XCTest
import RDXCore
@testable import RDXApp

final class SessionChromeTests: XCTestCase {
    // MARK: Clipboard

    func testAClipboardActionIsRunningFromItsStartToItsEnd() {
        var clipboard = ClipboardProgress()
        clipboard.apply(.started(direction: .send))
        XCTAssertEqual(clipboard.running, .send)
        clipboard.apply(.ended(direction: .send, status: .success, bytes: 12))
        XCTAssertNil(clipboard.running)
        XCTAssertEqual(clipboard.outcome, ClipboardOutcome(direction: .send, status: .success))
        XCTAssertFalse(clipboard.needsAccess)
        clipboard.apply(.started(direction: .receive))
        XCTAssertNil(clipboard.outcome, "the last result is not the running action's")
    }

    func testAnActionThatNeedsAccessKeepsOfferingItUntilAccessIsThere() {
        var clipboard = ClipboardProgress()
        clipboard.apply(.started(direction: .receive))
        clipboard.apply(.ended(direction: .receive, status: .setupRequired, bytes: 0))
        XCTAssertTrue(clipboard.needsAccess)
        clipboard.apply(.access(status: .denied))
        XCTAssertTrue(clipboard.needsAccess)
        clipboard.apply(.access(status: .success))
        XCTAssertFalse(clipboard.needsAccess)
        XCTAssertNil(clipboard.running)
    }

    func testAnyEndOfTheSessionEndsTheActionUnderWay() {
        var clipboard = ClipboardProgress()
        clipboard.apply(.started(direction: .send))
        clipboard.sessionEnded()
        XCTAssertNil(clipboard.running)
        XCTAssertEqual(clipboard.outcome, ClipboardOutcome(direction: .send, status: .unknown))
        clipboard.sessionEnded()
        XCTAssertEqual(clipboard.outcome, ClipboardOutcome(direction: .send, status: .unknown))
    }

    func testAnActionThatCouldNotStartEndsWithoutEverRunning() {
        var clipboard = ClipboardProgress()
        clipboard.apply(.ended(direction: .send, status: .failed, bytes: 0))
        XCTAssertNil(clipboard.running)
        XCTAssertEqual(clipboard.outcome, ClipboardOutcome(direction: .send, status: .failed))
    }

    /// An agent's ask refused while the person's action runs ends with the agent's number: it
    /// is not the end of the person's, which runs on to its own end. An agent's own action is
    /// shown from its start to its end as any other.
    func testAnEndOfAnotherActionDoesNotEndTheOneUnderWay() {
        var clipboard = ClipboardProgress()
        clipboard.apply(.started(direction: .send, operation: 0))
        clipboard.apply(.ended(direction: .receive, status: .failed, bytes: 0, operation: 4))
        XCTAssertEqual(clipboard.running, .send, "the person's still runs")
        XCTAssertNil(clipboard.outcome)
        clipboard.apply(.ended(direction: .send, status: .success, bytes: 3, operation: 0))
        XCTAssertNil(clipboard.running)
        XCTAssertEqual(clipboard.outcome, ClipboardOutcome(direction: .send, status: .success))

        clipboard.apply(.started(direction: .receive, operation: 5))
        XCTAssertEqual(clipboard.running, .receive)
        clipboard.apply(.ended(direction: .receive, status: .success, bytes: 3, operation: 5))
        XCTAssertNil(clipboard.running)
        XCTAssertEqual(clipboard.outcome, ClipboardOutcome(direction: .receive, status: .success))
    }

    // MARK: Layout

    func testTheAnchorStandsUnderTheSafeAreaThePillTwoBelowItAndTheToastEightBelowThePill() {
        let bounds = NSRect(x: 0, y: 0, width: 1000, height: 700)
        let anchor = ChromeLayout.anchorFrame(bounds: bounds, safeTop: 30, fraction: 0.5)
        XCTAssertEqual(anchor, NSRect(x: 486, y: 30, width: 28, height: 14))
        let pill = ChromeLayout.pillFrame(bounds: bounds, anchor: anchor, fraction: 0.5,
                                          size: NSSize(width: 300, height: 36))
        XCTAssertEqual(pill, NSRect(x: 350, y: 46, width: 300, height: 36))
        let toast = ChromeLayout.toastFrame(bounds: bounds, pill: pill, size: NSSize(width: 400, height: 40))
        XCTAssertEqual(toast, NSRect(x: 300, y: 90, width: 400, height: 40))
    }

    func testAMovedAnchorTakesThePillAlongAsFarAsTheWindowAllows() {
        let bounds = NSRect(x: 0, y: 0, width: 1000, height: 700)
        let anchor = ChromeLayout.anchorFrame(bounds: bounds, safeTop: 0, fraction: 0.1)
        XCTAssertEqual(anchor, NSRect(x: 86, y: 0, width: 28, height: 14))
        XCTAssertEqual(ChromeLayout.pillFrame(bounds: bounds, anchor: anchor, fraction: 0.1,
                                              size: NSSize(width: 300, height: 36)),
                       NSRect(x: 8, y: 16, width: 300, height: 36))
    }

    func testTheStatisticsPanelSitsTopRightUnderThePillSoItNeverCoversAButton() {
        let bounds = NSRect(x: 0, y: 0, width: 1000, height: 700)
        let anchor = ChromeLayout.anchorFrame(bounds: bounds, safeTop: 30, fraction: 0.5)
        let pill = ChromeLayout.pillFrame(bounds: bounds, anchor: anchor, fraction: 0.5,
                                          size: NSSize(width: 300, height: 57))
        XCTAssertEqual(ChromeLayout.statsFrame(bounds: bounds, pill: pill, size: NSSize(width: 200, height: 160)),
                       NSRect(x: 784, y: 111, width: 200, height: 160))
    }

    func testFitSizesTheContentToThePictureInPointsAndNeverOutgrowsTheScreen() {
        let available = NSSize(width: 1600, height: 900)
        func fit(_ width: Double, _ height: Double, scale: Double) -> NSSize {
            FitRule.contentSize(picture: NSSize(width: width, height: height), scale: scale, available: available)
        }
        func assertSize(_ size: NSSize, _ width: Double, _ height: Double, _ note: String = "",
                        file: StaticString = #filePath, line: UInt = #line) {
            XCTAssertEqual(size.width, width, accuracy: 0.001, note, file: file, line: line)
            XCTAssertEqual(size.height, height, accuracy: 0.001, note, file: file, line: line)
        }
        assertSize(fit(1920, 1080, scale: 2), 960, 540)
        assertSize(fit(3840, 2160, scale: 1), 1600, 900, "scaled down with its shape kept")
        assertSize(fit(3000, 1000, scale: 1), 1600, 1600.0 / 3, "limited by the width")
        assertSize(fit(400, 200, scale: 2), 480, 320, "the window's minimum")
    }

    // MARK: Toast

    func testAToastWaitsForARelease_staysEightSeconds_andIsHeldByThePointer() {
        var toast = ToastRules()
        toast.show(1)
        toast.update(now: 10, pointerOver: false, buttonHeld: true)
        XCTAssertNil(toast.visible, "a drag belongs to the remote desktop")
        toast.update(now: 1000, pointerOver: false, buttonHeld: false)
        XCTAssertEqual(toast.visible, 1)
        toast.update(now: 5000, pointerOver: true, buttonHeld: false)
        toast.update(now: 9000, pointerOver: true, buttonHeld: false)
        XCTAssertEqual(toast.visible, 1, "the pointer over it holds it")
        toast.update(now: 9500, pointerOver: false, buttonHeld: false)
        toast.update(now: 13499, pointerOver: false, buttonHeld: false)
        XCTAssertEqual(toast.visible, 1)
        toast.update(now: 13501, pointerOver: false, buttonHeld: false)
        XCTAssertNil(toast.visible)
    }

    func testANewerToastReplacesTheShownOneAndStartsItsTimeAgain() {
        var toast = ToastRules()
        toast.show(1)
        toast.update(now: 0, pointerOver: false, buttonHeld: false)
        toast.update(now: 7000, pointerOver: false, buttonHeld: false)
        toast.show(2)
        toast.update(now: 7100, pointerOver: false, buttonHeld: false)
        XCTAssertEqual(toast.visible, 2)
        toast.update(now: 14000, pointerOver: false, buttonHeld: false)
        XCTAssertEqual(toast.visible, 2)
        toast.withdraw()
        XCTAssertNil(toast.visible)
    }

    // MARK: Cursor

    func testTheLocalCursorFollowsTheHostOnlyWhileInputIsLiveAndTheHostSendsShapes() {
        let shape = HostCursor.shape(7)
        XCTAssertEqual(CursorLook.resolve(mode: .local, hasCursorFeature: true, input: .controlling, host: shape), .shape(7))
        XCTAssertEqual(CursorLook.resolve(mode: .local, hasCursorFeature: true, input: .controlling, host: .arrow), .arrow)
        XCTAssertEqual(CursorLook.resolve(mode: .remote, hasCursorFeature: true, input: .controlling, host: shape), .hidden)
        XCTAssertEqual(CursorLook.resolve(mode: .local, hasCursorFeature: false, input: .controlling, host: shape), .hidden,
                       "the host draws its own cursor into the video")
        for input in [InputState.released, .viewOnly, .paused] {
            XCTAssertEqual(CursorLook.resolve(mode: .remote, hasCursorFeature: false, input: input, host: shape), .arrow)
        }
        XCTAssertEqual(CursorLook.resolve(mode: .remote, hasCursorFeature: false, input: nil, host: shape), .arrow)
    }

    func testCursorPixelsAreMultipliedByTheirAlphaAndAMalformedShapeIsRefused() {
        func shape(width: UInt16 = 1, height: UInt16 = 1, scale: UInt8 = 1, rgba: [UInt8]) -> CursorShape {
            CursorShape(width: width, height: height, hotspotX: 0, hotspotY: 0, scale: scale, rgba: Data(rgba))
        }
        XCTAssertEqual(CursorPixels.premultiplied(shape(rgba: [200, 100, 50, 128])), [100, 50, 25, 128])
        XCTAssertEqual(CursorPixels.premultiplied(shape(rgba: [200, 100, 50, 0])), [0, 0, 0, 0])
        XCTAssertEqual(CursorPixels.premultiplied(shape(rgba: [200, 100, 50, 255])), [200, 100, 50, 255])
        XCTAssertNil(CursorPixels.premultiplied(shape(rgba: [1, 2, 3])), "one pixel short")
        XCTAssertNil(CursorPixels.premultiplied(shape(width: 0, rgba: [])))
        XCTAssertNil(CursorPixels.premultiplied(shape(scale: 0, rgba: [0, 0, 0, 0])))
        XCTAssertNil(CursorPixels.premultiplied(shape(width: 257, rgba: [UInt8](repeating: 0, count: 257 * 4))))
    }

    // MARK: Words and numbers

    func testASetupThatFailedNamesItsStepWithAFixedWord() {
        XCTAssertEqual(StartFailure.word(.InvalidTarget), "invalid_target")
        XCTAssertEqual(StartFailure.word(.Runtime), "runtime")
    }

    /// A hand form whose session fails before it ever presented could not be set up: it ends
    /// with a fixed word for the reason. A failure after presenting, or any other state, does not
    /// end it.
    func testAHandFormEndsOnAFailureBeforeTheFirstPictureOnly() {
        XCTAssertEqual(StartFailure.setupWord(.failed(reason: .unknownDevice), hasPresented: false), "unknown_device")
        XCTAssertEqual(StartFailure.setupWord(.failed(reason: .attempt(.handshakeTimeout)), hasPresented: false),
                       "attempt")
        XCTAssertNil(StartFailure.setupWord(.failed(reason: .unreachable), hasPresented: true))
        XCTAssertNil(StartFailure.setupWord(.connecting, hasPresented: false))
        XCTAssertNil(StartFailure.setupWord(.ended(reason: .hostEnded), hasPresented: false))
    }

    func testThePathWordJoinsTheSpokenLabelAndTheSwitchStateStaysOutOfTheVisibleText() {
        XCTAssertEqual(PillAccessibility.pathLabel(base: "Connection path", word: "Relayed"), "Connection path, Relayed")
        XCTAssertEqual(PillAccessibility.visibleText("Swap Control and Command, on"), "Swap Control and Command")
        XCTAssertEqual(PillAccessibility.visibleText("Local pointer, off"), "Local pointer")
        XCTAssertEqual(PillAccessibility.visibleText("Send Keys"), "Send Keys")
    }

    // MARK: The pill's machine

    func testThePillHidesOnceThePointerLeavesTheViewNotBeforeAndComesBackToTheTopBand() {
        let events = Recorder()
        let toolbar = Toolbar(events: events)
        toolbar.pillBounds(left: 350, top: 8, width: 300, height: 36)
        toolbar.presenting(isPresenting: true, nowMs: 0)
        toolbar.tick(nowMs: 4000)
        XCTAssertEqual(events.shown, [false])

        PillPointer.report(to: toolbar, at: NSPoint(x: 500, y: 1), width: 1000, buttonHeld: false, now: 5000)
        toolbar.tick(nowMs: 5100)
        XCTAssertEqual(events.shown, [false, true])

        PillPointer.report(to: toolbar, at: NSPoint(x: 500, y: 30), width: 1000, buttonHeld: false, now: 6000)
        toolbar.tick(nowMs: 9000)
        XCTAssertEqual(events.shown, [false, true], "near the pill keeps it")

        PillPointer.report(to: toolbar, at: nil, width: 1000, buttonHeld: false, now: 9100)
        toolbar.tick(nowMs: 9699)
        XCTAssertEqual(events.shown, [false, true])
        toolbar.tick(nowMs: 9701)
        XCTAssertEqual(events.shown, [false, true, false], "the pointer left the view")
    }
}

private final class Recorder: ToolbarEvents, @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: [Bool] = []
    var shown: [Bool] {
        lock.lock()
        defer { lock.unlock() }
        return recorded
    }
    func onToolbar(isShown: Bool) {
        lock.lock()
        defer { lock.unlock() }
        recorded.append(isShown)
    }
}
