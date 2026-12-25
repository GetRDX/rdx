import CoreGraphics
import XCTest
@testable import RDXApp

/// The host's picture is 1920 by 1080 here, in a square view that letterboxes it: the picture
/// is 800 by 450 points with 175 points of bar above and below.
final class GuestPointerTests: XCTestCase {
    private let layout = GuestPictureLayout(width: 1920, height: 1080, view: CGSize(width: 800, height: 800))

    func testThePictureFitsTheViewKeepingItsShapeAndCentred() {
        XCTAssertEqual(layout.rect, CGRect(x: 0, y: 175, width: 800, height: 450))
        let tall = GuestPictureLayout(width: 1000, height: 2000, view: CGSize(width: 800, height: 600))
        XCTAssertEqual(tall.rect, CGRect(x: 250, y: 0, width: 300, height: 600))
        let exact = GuestPictureLayout(width: 1920, height: 1080, view: CGSize(width: 960, height: 540))
        XCTAssertEqual(exact.rect, CGRect(x: 0, y: 0, width: 960, height: 540))
    }

    func testAPlaceInThePictureIsThePixelUnderIt() {
        XCTAssertEqual(layout.pixel(at: CGPoint(x: 400, y: 400), clamped: false), GuestPixel(x: 960, y: 540))
        XCTAssertEqual(layout.pixel(at: CGPoint(x: 0, y: 175), clamped: false), GuestPixel(x: 0, y: 0))
        XCTAssertEqual(layout.pixel(at: CGPoint(x: 1, y: 176), clamped: false), GuestPixel(x: 2, y: 2))
        XCTAssertEqual(layout.pixel(at: CGPoint(x: 799.9, y: 624.9), clamped: false), GuestPixel(x: 1919, y: 1079))
    }

    func testOutsideThePictureThereIsNoPixelUnlessAskedToClamp() {
        for outside in [CGPoint(x: 400, y: 100), CGPoint(x: 400, y: 625), CGPoint(x: -1, y: 400), CGPoint(x: 800, y: 400)] {
            XCTAssertNil(layout.pixel(at: outside, clamped: false), "\(outside)")
        }
        XCTAssertEqual(layout.pixel(at: CGPoint(x: 400, y: 100), clamped: true), GuestPixel(x: 960, y: 0))
        XCTAssertEqual(layout.pixel(at: CGPoint(x: -50, y: 700), clamped: true), GuestPixel(x: 0, y: 1079))
        XCTAssertEqual(layout.pixel(at: CGPoint(x: 5000, y: 5000), clamped: true), GuestPixel(x: 1919, y: 1079))
    }

    func testNoPixelComesOfAnUnreadablePlaceOrAnEmptyPictureOrView() {
        XCTAssertNil(layout.pixel(at: CGPoint(x: CGFloat.nan, y: 400), clamped: true))
        XCTAssertNil(layout.pixel(at: CGPoint(x: 400, y: CGFloat.infinity), clamped: true))
        let empty = GuestPictureLayout(width: 0, height: 0, view: CGSize(width: 800, height: 800))
        XCTAssertNil(empty.pixel(at: CGPoint(x: 400, y: 400), clamped: true))
        let flat = GuestPictureLayout(width: 1920, height: 1080, view: .zero)
        XCTAssertNil(flat.pixel(at: .zero, clamped: true))
    }

    func testAPressInTheLetterboxSendsNothingAndNeitherDoesItsRelease() {
        var gesture = GuestPointerGesture()
        XCTAssertNil(gesture.pressed(at: CGPoint(x: 400, y: 100), in: layout))
        XCTAssertNil(gesture.released(at: CGPoint(x: 400, y: 400), in: layout))
        XCTAssertNil(gesture.moved(to: CGPoint(x: 400, y: 100), in: layout), "nothing moves the host's pointer from the bars")
    }

    func testAMoveCarriesTheButtonStateAndAReleaseAlwaysArrivesEvenOutsideThePicture() {
        var gesture = GuestPointerGesture()
        XCTAssertEqual(gesture.moved(to: CGPoint(x: 400, y: 400), in: layout),
                       GuestPointerSend(pixel: GuestPixel(x: 960, y: 540), down: false))
        XCTAssertEqual(gesture.pressed(at: CGPoint(x: 400, y: 400), in: layout),
                       GuestPointerSend(pixel: GuestPixel(x: 960, y: 540), down: true))
        XCTAssertEqual(gesture.moved(to: CGPoint(x: 400, y: 100), in: layout),
                       GuestPointerSend(pixel: GuestPixel(x: 960, y: 0), down: true),
                       "a drag out of the picture stays at its edge")
        XCTAssertEqual(gesture.released(at: CGPoint(x: 900, y: 100), in: layout),
                       GuestPointerSend(pixel: GuestPixel(x: 1919, y: 0), down: false),
                       "the host is never left holding a button")
        XCTAssertNil(gesture.released(at: CGPoint(x: 400, y: 400), in: layout), "a release with nothing held is dropped")
    }
}
