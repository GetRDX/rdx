import AppKit
import XCTest
@testable import RDXApp

/// One application's window in the app (app-stream design): the window is sized to the host
/// window's points, the person's resize goes to the host and the host's size is never asked
/// back, and a press in the remote title bar moves the window once it travels more than 3 pt.
/// No session starts: what the host says and the window does are given as values.
final class AppStreamTests: XCTestCase {
    private let screen = NSSize(width: 1440, height: 870)

    private func size(_ width: CGFloat, _ height: CGFloat) -> NSSize { NSSize(width: width, height: height) }
    private func points(_ width: UInt16, _ height: UInt16) -> AppPoints { AppPoints(width: width, height: height) }

    // MARK: The window's size

    func testTheWindowTakesTheHostWindowsPointsAndShrinksWithItsShapeWhereTheScreenIsSmaller() {
        func fit(_ host: AppPoints) -> NSSize? { AppStreamFit.contentSize(host: host, available: screen) }
        XCTAssertEqual(fit(points(800, 600)), size(800, 600))
        XCTAssertEqual(fit(points(2880, 1000)), size(1440, 500), "limited by the width, its shape kept")
        XCTAssertEqual(fit(points(3000, 2001)), size(1304, 870), "whole points, never past the screen")
        XCTAssertNil(fit(points(0, 600)), "an opening window has no size yet")
    }

    func testAPictureAFewPixelsOffTheViewIsDrawnPixelForPixelAtTheTopLeftAndAnyOtherIsStretched() {
        let view = size(700, 465)
        func rect(_ picture: NSSize?, scale: CGFloat) -> NSRect {
            AppStreamFit.pictureRect(bounds: view, picture: picture, scale: scale)
        }
        XCTAssertEqual(rect(size(1398, 928), scale: 2), NSRect(x: 0, y: 0, width: 699, height: 464),
                       "two pixels short on a 2x view: no resampling")
        XCTAssertEqual(rect(size(1404, 934), scale: 2), NSRect(x: 0, y: 0, width: 702, height: 467),
                       "four pixels over: cropped at the right and bottom")
        XCTAssertEqual(rect(size(1395, 930), scale: 2), NSRect(origin: .zero, size: view), "five pixels off: stretched")
        XCTAssertEqual(rect(nil, scale: 2), NSRect(origin: .zero, size: view), "no picture yet")
    }

    func testTheTitleBarStripIsTheHostsHeightOrAStandardOneScaledLikeThePicture() {
        let host = points(1000, 800)
        func contains(_ y: CGFloat, reported: UInt16, content: NSSize) -> Bool {
            AppStreamFit.titleBarContains(y: y, reported: reported, host: host, content: content)
        }
        XCTAssertTrue(contains(27.5, reported: 0, content: size(1000, 800)), "a host that does not say: 28 pt")
        XCTAssertFalse(contains(28, reported: 0, content: size(1000, 800)))
        XCTAssertTrue(contains(25.5, reported: 52, content: size(500, 400)), "the host's 52 pt shown at half size")
        XCTAssertFalse(contains(26, reported: 52, content: size(500, 400)))
        XCTAssertFalse(contains(-1, reported: 52, content: size(500, 400)), "above the picture")
    }

    func testTheHostsSizeBecomesTheWindowsAndIsNeverAskedBack() {
        var sizing = AppWindowSizing()
        let host = points(900, 600)
        XCTAssertEqual(sizing.target(host: host, current: size(1280, 800), available: screen, isLiveResizing: false, now: 0),
                       size(900, 600))
        XCTAssertNil(sizing.resized(content: size(900, 600), now: 10), "the window's own resize to the host's size")
        XCTAssertNil(sizing.target(host: host, current: size(900, 600), available: screen, isLiveResizing: false, now: 20),
                     "nothing to change")
        // A host window larger than the screen is shown smaller, and the host is not asked to shrink.
        XCTAssertEqual(sizing.target(host: points(2880, 1000), current: size(900, 600), available: screen,
                                     isLiveResizing: false, now: 30), size(1440, 500))
        XCTAssertNil(sizing.resized(content: size(1440, 500), now: 40))
    }

    func testThePersonsResizeIsAskedForAndHeldAgainstOlderStatesUntilTheHostAnswers() {
        var sizing = AppWindowSizing()
        func target(_ host: AppPoints, current: NSSize, isLiveResizing: Bool = false, now: UInt64) -> NSSize? {
            sizing.target(host: host, current: current, available: screen, isLiveResizing: isLiveResizing, now: now)
        }
        _ = target(points(900, 600), current: size(1280, 800), now: 0)
        XCTAssertEqual(sizing.resized(content: size(1000.4, 700.6), now: 100), points(1000, 701))
        XCTAssertNil(target(points(900, 600), current: size(1000, 701), isLiveResizing: true, now: 200), "never during the drag")
        XCTAssertNil(target(points(900, 600), current: size(1000, 701), now: 300), "an older state does not undo it")
        XCTAssertNil(target(points(1000, 701), current: size(1000, 701), now: 900), "the host took it")

        // The application keeps a minimum of its own: once the hold is over, the host's size wins.
        XCTAssertEqual(sizing.resized(content: size(200, 100), now: 1000), points(200, 100))
        let held = 1000 + AppWindowSizing.holdMs
        XCTAssertNil(target(points(400, 300), current: size(200, 100), now: held - 1))
        XCTAssertEqual(target(points(400, 300), current: size(200, 100), now: held), size(400, 300))
        XCTAssertNil(sizing.resized(content: size(400, 300), now: held + 1), "the size taken from the host")

        XCTAssertEqual(sizing.resized(content: size(500, 400), now: held + 100), points(500, 400))
        XCTAssertEqual(sizing.resized(content: size(400, 300), now: held + 110), points(400, 300),
                       "back to the host's size while another is asked for: asked again, or the other would win")
    }

    // MARK: The remote title bar

    func testAPressInTheTitleBarIsAClickUntilItMovesMoreThanThreePointsThenItMovesTheWindow() {
        var press = TitleBarPress(at: NSPoint(x: 100, y: 500), windowOrigin: NSPoint(x: 40, y: 300))
        XCTAssertNil(press.moved(to: NSPoint(x: 103, y: 500)), "3 pt is still a click")
        XCTAssertFalse(press.isDragging)
        XCTAssertEqual(press.moved(to: NSPoint(x: 102, y: 503)), NSPoint(x: 42, y: 303))
        XCTAssertTrue(press.isDragging)
        XCTAssertEqual(press.moved(to: NSPoint(x: 100, y: 501)), NSPoint(x: 40, y: 301),
                       "a drag stays one when it comes back near its start")
    }

    // MARK: The tab

    /// The tab that shows and hides the pill stands centred on the window's top edge, just
    /// above it, so that it covers none of the application's window; where the screen leaves
    /// no room above (a zoomed window, or one moved to the top), it stands just inside instead.
    /// The screen's origin is at its bottom left.
    func testTheTabStandsCentredAboveTheWindowOrJustInsideWhereThereIsNoRoom() {
        let visible = NSRect(x: 0, y: 0, width: 1440, height: 870)
        func place(top: CGFloat) -> AppStreamTabPlace {
            AppStreamTabPlace.place(window: NSRect(x: 100, y: top - 600, width: 800, height: 600), visible: visible)
        }
        XCTAssertEqual(place(top: 700), AppStreamTabPlace(frame: NSRect(x: 482, y: 700, width: 36, height: 10), isInside: false))
        XCTAssertEqual(place(top: 860), AppStreamTabPlace(frame: NSRect(x: 482, y: 860, width: 36, height: 10), isInside: false),
                       "exactly room enough above")
        XCTAssertEqual(place(top: 865), AppStreamTabPlace(frame: NSRect(x: 482, y: 855, width: 36, height: 10), isInside: true))
        XCTAssertEqual(place(top: 870), AppStreamTabPlace(frame: NSRect(x: 482, y: 860, width: 36, height: 10), isInside: true),
                       "a zoomed window reaches the top of the screen")
    }
}
