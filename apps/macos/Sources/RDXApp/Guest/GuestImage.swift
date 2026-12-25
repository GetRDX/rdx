import CoreGraphics
import Foundation
import RDXCore

enum GuestImage {
    /// The picture as an image the window can show: the core's bytes are 8-bit BGRA, top row
    /// first, four bytes a pixel with no padding and every alpha 255, which is a little-endian
    /// 32-bit word with its alpha first and unused. A picture whose bytes are not its size is
    /// no image: the core never gives one, and a short buffer must not be read.
    static func make(_ picture: GuestPicture) -> CGImage? {
        let width = Int(picture.width), height = Int(picture.height)
        guard width > 0, height > 0, picture.bgra.count == width * height * 4,
              let provider = CGDataProvider(data: picture.bgra as CFData),
              let space = CGColorSpace(name: CGColorSpace.sRGB) else { return nil }
        let layout = CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.noneSkipFirst.rawValue
        return CGImage(width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: width * 4,
                       space: space, bitmapInfo: CGBitmapInfo(rawValue: layout), provider: provider,
                       decode: nil, shouldInterpolate: true, intent: .defaultIntent)
    }
}
