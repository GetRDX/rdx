import CoreGraphics
import Foundation
import RDXCore
import XCTest
@testable import RDXApp

final class GuestImageTests: XCTestCase {
    /// Reads `image` back as RGBA, top row first, through the same colour space.
    private func rgba(_ image: CGImage) throws -> [UInt8] {
        var bytes = [UInt8](repeating: 0, count: image.width * image.height * 4)
        let space = try XCTUnwrap(CGColorSpace(name: CGColorSpace.sRGB))
        try bytes.withUnsafeMutableBytes { buffer in
            let context = try XCTUnwrap(CGContext(
                data: buffer.baseAddress, width: image.width, height: image.height, bitsPerComponent: 8,
                bytesPerRow: image.width * 4, space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
            context.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        }
        return bytes
    }

    /// The host's bytes are blue, green, red, alpha, rows from the top: a swap of the channels
    /// or of the rows would show the host's screen in the wrong colours or upside down.
    func testTheHostsBytesShowInTheirColoursWithTheTopRowFirst() throws {
        let picture = GuestPicture(width: 2, height: 2, bgra: Data([
            0, 0, 255, 255, /**/ 0, 255, 0, 255,    // red, green
            255, 0, 0, 255, /**/ 10, 20, 30, 255,   // blue, then R 30 G 20 B 10
        ]))
        let image = try XCTUnwrap(GuestImage.make(picture))
        XCTAssertEqual(try rgba(image), [
            255, 0, 0, 255, 0, 255, 0, 255,
            0, 0, 255, 255, 30, 20, 10, 255,
        ])
    }

    func testAPictureWhoseBytesAreNotItsSizeIsNoImage() {
        XCTAssertNil(GuestImage.make(GuestPicture(width: 2, height: 2, bgra: Data(count: 15))))
        XCTAssertNil(GuestImage.make(GuestPicture(width: 2, height: 2, bgra: Data(count: 17))))
        XCTAssertNil(GuestImage.make(GuestPicture(width: 0, height: 2, bgra: Data())))
    }
}
