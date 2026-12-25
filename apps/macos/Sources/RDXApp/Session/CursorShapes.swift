import AppKit
import RDXCore

enum CursorPixels {
    /// The core bounds a shape at 256 on either edge; the shell checks it again, since it
    /// builds an image from bytes the host sent.
    static let largestEdge = 256

    /// The shape's pixels with the alpha multiplied in, which is what Core Graphics draws, or
    /// nil when the shape is no well-formed image: an edge of zero or over the bound, a scale
    /// of zero, or a pixel count that does not match.
    static func premultiplied(_ shape: CursorShape) -> [UInt8]? {
        let width = Int(shape.width)
        let height = Int(shape.height)
        guard (1...largestEdge).contains(width), (1...largestEdge).contains(height), shape.scale > 0,
              shape.rgba.count == width * height * 4 else { return nil }
        var pixels = [UInt8](shape.rgba)
        for index in stride(from: 0, to: pixels.count, by: 4) {
            let alpha = Int(pixels[index + 3])
            for channel in 0..<3 {
                pixels[index + channel] = UInt8((Int(pixels[index + channel]) * alpha + 127) / 255)
            }
        }
        return pixels
    }
}

/// The host's cursor shapes as system cursors. The core keeps the 32 it used last and says
/// when it lets one go, so a `Show` names a shape held here.
@MainActor
final class CursorShapes {
    private var cursors: [UInt32: NSCursor] = [:]
    private(set) var host: HostCursor = .arrow
    /// A cursor that draws nothing, for the picture while the host's own cursor is in it.
    private let hidden: NSCursor = {
        let image = NSImage(size: NSSize(width: 16, height: 16), flipped: false) { _ in true }
        return NSCursor(image: image, hotSpot: .zero)
    }()

    func apply(_ event: CursorEvent) {
        switch event {
        case .shape(let id, let shape):
            // A shape that cannot be drawn shows the arrow and ends nothing.
            if let cursor = Self.cursor(from: shape) {
                cursors[id] = cursor
                host = .shape(id)
            } else {
                cursors[id] = nil
                host = .arrow
            }
        case .show(let id):
            host = cursors[id] == nil ? .arrow : .shape(id)
        case .default:
            host = .arrow
        case .forget(let id):
            cursors[id] = nil
            if host == .shape(id) { host = .arrow }
        }
    }

    /// A new session starts with none of the last one's shapes.
    func reset() {
        cursors.removeAll()
        host = .arrow
    }

    func cursor(for look: CursorLook) -> NSCursor {
        switch look {
        case .arrow: return .arrow
        case .hidden: return hidden
        case .shape(let id): return cursors[id] ?? .arrow
        }
    }

    private static func cursor(from shape: CursorShape) -> NSCursor? {
        guard let pixels = CursorPixels.premultiplied(shape),
              let provider = CGDataProvider(data: Data(pixels) as CFData),
              let image = CGImage(
                width: Int(shape.width), height: Int(shape.height), bitsPerComponent: 8, bitsPerPixel: 32,
                bytesPerRow: Int(shape.width) * 4, space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
        else { return nil }
        let scale = CGFloat(shape.scale)
        let size = NSSize(width: CGFloat(shape.width) / scale, height: CGFloat(shape.height) / scale)
        let hotSpot = NSPoint(x: min(CGFloat(shape.hotspotX) / scale, size.width),
                              y: min(CGFloat(shape.hotspotY) / scale, size.height))
        return NSCursor(image: NSImage(cgImage: image, size: size), hotSpot: hotSpot)
    }
}
