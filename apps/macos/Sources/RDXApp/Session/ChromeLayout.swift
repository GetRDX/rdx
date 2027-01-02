import AppKit
import RDXCore

/// Where the chrome sits over the video, in the flipped coordinates of the content view
/// (origin at the top left). The anchor stands at the top of the safe area, which clears a
/// camera housing in full screen, and the pill hangs 2 pt under it; 8 pt stand between the
/// pill and the toast, 16 for the window margin. Across the width both follow the anchor's
/// place, which the core lays out.
enum ChromeLayout {
    static let pillHeight: CGFloat = 36
    static let gap: CGFloat = 8
    static let anchorGap: CGFloat = 2
    static let margin: CGFloat = 16
    static let statsWidth: CGFloat = 260
    /// The widest the window's least size (480 pt) leaves a toast between its margins.
    static let toastMaxWidth: CGFloat = 448
    /// Room kept above a pill popover: the pill, the gap under the anchor, the window
    /// margin and the popover's arrow.
    private static let popoverReserved: CGFloat = pillHeight + anchorGap + margin + 24

    /// The most a pill popover may stand tall on a screen of `visibleHeight`. A longer
    /// menu scrolls inside that, and a shorter one stays its own height.
    static func popoverMaxHeight(visibleHeight: CGFloat) -> CGFloat {
        max(160, visibleHeight - popoverReserved)
    }

    /// The anchor at `fraction` of the width, at the top of the safe area.
    static func anchorFrame(bounds: NSRect, safeTop: CGFloat, fraction: Double) -> NSRect {
        let frame = pillAnchorFrame(viewWidth: Double(bounds.width), top: Double(safeTop), fraction: fraction)
        return NSRect(x: bounds.minX + frame.left, y: bounds.minY + frame.top, width: frame.width, height: frame.height)
    }

    /// Under the anchor, centred on it and kept inside the window.
    static func pillFrame(bounds: NSRect, anchor: NSRect, fraction: Double, size: NSSize) -> NSRect {
        let left = pillLeft(viewWidth: Double(bounds.width), pillWidth: Double(size.width), fraction: fraction)
        return NSRect(x: bounds.minX + left, y: anchor.maxY + anchorGap, width: size.width, height: size.height)
    }

    /// Below the pill's place whether or not the pill shows, so the two never overlap, and
    /// kept between the window's margins wherever the pill stands.
    static func toastFrame(bounds: NSRect, pill: NSRect, size: NSSize) -> NSRect {
        let width = min(size.width, bounds.width - 2 * margin)
        let left = min(max(pill.midX - width / 2, bounds.minX + margin), bounds.maxX - margin - width)
        return NSRect(x: left, y: pill.maxY + gap, width: width, height: size.height)
    }

    /// Top right, under the pill's row, so that on a narrow window it never covers a button.
    /// It is no taller than the window leaves room for: the panel scrolls inside the rest.
    static func statsFrame(bounds: NSRect, pill: NSRect, size: NSSize) -> NSRect {
        let top = pill.maxY + gap
        let room = max(0, bounds.maxY - margin - top)
        return NSRect(x: bounds.maxX - size.width - margin, y: top, width: size.width, height: min(size.height, room))
    }
}

/// Window > Fit to Remote Screen.
enum FitRule {
    static let minimum = NSSize(width: 480, height: 320)

    /// The content size that shows the picture pixel for pixel on a display of `scale`, kept
    /// inside `available` with the picture's shape, and never below the window's minimum.
    static func contentSize(picture: NSSize, scale: CGFloat, available: NSSize) -> NSSize {
        guard picture.width > 0, picture.height > 0, scale > 0,
              available.width > 0, available.height > 0 else { return minimum }
        let width = picture.width / scale
        let height = picture.height / scale
        let shrink = min(1, available.width / width, available.height / height)
        return NSSize(width: max(minimum.width, width * shrink), height: max(minimum.height, height * shrink))
    }
}

enum ScaleMode: String, CaseIterable, Sendable, Hashable {
    case fit
    case actualSize
    case fill

    var next: ScaleMode {
        switch self {
        case .fit: return .actualSize
        case .actualSize: return .fill
        case .fill: return .fit
        }
    }

    var label: String {
        switch self {
        case .fit: return "Fit"
        case .actualSize: return "1:1"
        case .fill: return "Fill"
        }
    }

    static func pictureRect(bounds: NSSize, picture: NSSize, scale: CGFloat, mode: ScaleMode) -> NSRect {
        guard bounds.width > 0, bounds.height > 0, picture.width > 0, picture.height > 0 else {
            return NSRect(origin: .zero, size: bounds)
        }
        let size: NSSize
        switch mode {
        case .fit:
            let factor = min(bounds.width / picture.width, bounds.height / picture.height)
            size = NSSize(width: picture.width * factor, height: picture.height * factor)
        case .actualSize:
            let backing = max(scale, 1)
            size = NSSize(width: picture.width / backing, height: picture.height / backing)
        case .fill:
            let factor = max(bounds.width / picture.width, bounds.height / picture.height)
            size = NSSize(width: picture.width * factor, height: picture.height * factor)
        }
        return NSRect(
            x: (bounds.width - size.width) / 2,
            y: (bounds.height - size.height) / 2,
            width: size.width,
            height: size.height
        )
    }

    static func presenterZoom(bounds: NSSize, picture: NSSize, scale: CGFloat, mode: ScaleMode) -> Double {
        guard bounds.width > 0, bounds.height > 0, picture.width > 0, picture.height > 0 else {
            return 1.0
        }
        let fitted = pictureRect(bounds: bounds, picture: picture, scale: scale, mode: .fit)
        let target = pictureRect(bounds: bounds, picture: picture, scale: scale, mode: mode)
        guard fitted.width > 0, target.width > 0 else { return 1.0 }
        let zoom = Double(target.width / fitted.width)
        return zoom.isFinite && zoom > 0 ? zoom : 1.0
    }
}
