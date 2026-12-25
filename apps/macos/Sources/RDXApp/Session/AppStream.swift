import AppKit
import RDXCore

/// The host window's size in points, as the host's state of it gives it.
struct AppPoints: Equatable {
    var width: UInt16
    var height: UInt16
}

/// How a window that shows one application's window (`rdx stream`, the app-stream design) is
/// sized: the host window's points, kept inside the screen with its shape.
enum AppStreamFit {
    /// The title bar's height where the host does not say it (0): a standard macOS title bar.
    static let standardTitleBar: CGFloat = 28
    /// The least content size of the window: the application keeps its own minimum, which the
    /// host reports back as the size it made.
    static let minimumContent = NSSize(width: 64, height: 64)
    /// The edges the host takes, in points (`rdx_input::app_window::MAX_POINTS`).
    private static let maximumPoints: CGFloat = 16384

    /// The window's content size for a host window of `host` points: those points where
    /// `available` holds them, otherwise smaller with the same shape, in whole points. None for
    /// a window that has no size yet.
    static func contentSize(host: AppPoints, available: NSSize) -> NSSize? {
        guard host.width > 0, host.height > 0, available.width >= 1, available.height >= 1 else { return nil }
        let width = CGFloat(host.width)
        let height = CGFloat(host.height)
        let shrink = min(1, available.width / width, available.height / height)
        return NSSize(width: wholePoints(width * shrink, within: available.width),
                      height: wholePoints(height * shrink, within: available.height))
    }

    /// How many drawable pixels, on either axis, the picture may differ from the view and still
    /// be drawn unscaled. The host forces its capture sizes even and derives the height from
    /// the width, so the picture is a pixel or two off the view's size.
    static let unscaledTolerance: CGFloat = 4

    /// Where an application's picture is drawn in a view of `bounds` points at `scale` pixels
    /// to the point. A picture within `unscaledTolerance` pixels of the view on both axes is
    /// drawn at the top left, one picture pixel to a drawable pixel: stretching it by a pixel
    /// or two would resample every pixel and blur fine text. Larger than the view, it is
    /// cropped at the right and bottom; smaller, the view's background shows beside it. Any
    /// other difference, or no picture yet, is stretched over the whole view.
    static func pictureRect(bounds: NSSize, picture: NSSize?, scale: CGFloat) -> NSRect {
        let whole = NSRect(origin: .zero, size: bounds)
        guard let picture, picture.width > 0, picture.height > 0, scale > 0 else { return whole }
        let isNear = abs(picture.width - (bounds.width * scale).rounded()) <= unscaledTolerance
            && abs(picture.height - (bounds.height * scale).rounded()) <= unscaledTolerance
        guard isNear else { return whole }
        return NSRect(x: 0, y: 0, width: picture.width / scale, height: picture.height / scale)
    }

    /// `value` in whole points, at least 1 and no more than `limit` holds. A product such as
    /// 2001 × (870 / 2001) can land a hair under the whole edge it stands for, which counts as
    /// that edge.
    private static func wholePoints(_ value: CGFloat, within limit: CGFloat) -> CGFloat {
        let nearest = value.rounded()
        let whole = abs(value - nearest) < 0.001 ? nearest : value.rounded(.down)
        return max(1, min(limit.rounded(.down), whole))
    }

    /// Whether `y` points below the top of a picture of `content` points falls in the remote
    /// window's title bar, which the host gives in its own points (`reported`, 0 when unknown).
    static func titleBarContains(y: CGFloat, reported: UInt16, host: AppPoints, content: NSSize) -> Bool {
        let barPoints = reported == 0 ? standardTitleBar : CGFloat(reported)
        let scale = host.height > 0 ? content.height / CGFloat(host.height) : 1
        return y >= 0 && y < barPoints * scale
    }

    /// The host points to ask for a content size of `content`: whole points within the host's
    /// range.
    static func points(of content: NSSize) -> AppPoints? {
        guard content.width.isFinite, content.height.isFinite else { return nil }
        let width = min(maximumPoints, max(1, content.width.rounded()))
        let height = min(maximumPoints, max(1, content.height.rounded()))
        return AppPoints(width: UInt16(width), height: UInt16(height))
    }

    /// Two content sizes are the same window size when they differ by less than half a point.
    static func isSame(_ one: NSSize, _ other: NSSize) -> Bool {
        abs(one.width - other.width) < 0.5 && abs(one.height - other.height) < 0.5
    }
}

/// The two ways a window that shows one application's window changes size, kept apart so
/// that neither feeds the other: the host says the size its window has, and the window takes
/// it; the person resizes the window, and the host is asked for that size. A size the window
/// took from the host is never asked back, and a size the person asked for is held against the
/// host's older states for `holdMs`, after which the host's size wins (an application that
/// keeps a minimum of its own makes another size than the one asked for).
struct AppWindowSizing {
    /// How long the person's size stands against a host state that shows another. The core
    /// sends a size once it held still 300 ms, at most one each 500 ms; the host applies one at
    /// most each 500 ms and says so within 250 ms.
    static let holdMs: UInt64 = 1500
    /// The size the person asked for last and when, until the host made it or the hold ended.
    private var asked: (size: AppPoints, at: UInt64)?
    /// The content size the window last took from the host.
    private var taken: NSSize?

    /// The window's content became `content` at `now`, by anything but taking the host's
    /// size: the size to ask the host for, or None.
    mutating func resized(content: NSSize, now: UInt64) -> AppPoints? {
        if asked == nil, let taken, AppStreamFit.isSame(content, taken) { return nil }
        guard let size = AppStreamFit.points(of: content), size != asked?.size else { return nil }
        asked = (size, now)
        return size
    }

    /// The content size the window should take for a host window of `host` points, or None
    /// where it keeps its size: while the person drags its edge, while a size they asked for may
    /// still come, and where it has that size already.
    mutating func target(host: AppPoints, current: NSSize, available: NSSize, isLiveResizing: Bool,
                         now: UInt64) -> NSSize? {
        guard !isLiveResizing, let fit = AppStreamFit.contentSize(host: host, available: available) else { return nil }
        if let asked {
            guard asked.size == host || now >= asked.at + Self.holdMs else { return nil }
            self.asked = nil
        }
        taken = fit
        return AppStreamFit.isSame(fit, current) ? nil : fit
    }
}

/// A press in the remote window's title bar, which is part of the picture: a click goes to
/// the host, and a press that travels more than `dragDistance` moves this window instead.
/// Points are on the screen, which stays still while the window moves under the pointer.
struct TitleBarPress {
    static let dragDistance: CGFloat = 3
    private let start: NSPoint
    private let windowOrigin: NSPoint
    private(set) var isDragging = false

    init(at start: NSPoint, windowOrigin: NSPoint) {
        self.start = start
        self.windowOrigin = windowOrigin
    }

    /// The pointer is at `point`: the window's origin once the press is a drag, None while it
    /// is still a click.
    mutating func moved(to point: NSPoint) -> NSPoint? {
        let dx = point.x - start.x
        let dy = point.y - start.y
        if !isDragging, hypot(dx, dy) > Self.dragDistance { isDragging = true }
        return isDragging ? NSPoint(x: windowOrigin.x + dx, y: windowOrigin.y + dy) : nil
    }
}

/// The look of a window that shows one application's window: the window's own title bar,
/// buttons and separator are gone and the content fills the frame, which keeps the system's
/// rounded corners, shadow and edges. The title stays for Mission Control, the Window menu
/// and Command-`.
@MainActor
enum AppStreamLook {
    private static let buttons: [NSWindow.ButtonType] = [.closeButton, .miniaturizeButton, .zoomButton]

    static func apply(to window: NSWindow) {
        window.styleMask.insert(.fullSizeContentView)
        window.titlebarAppearsTransparent = true
        window.titleVisibility = .hidden
        window.titlebarSeparatorStyle = .none
        for button in buttons { window.standardWindowButton(button)?.isHidden = true }
    }

    static func remove(from window: NSWindow) {
        window.styleMask.remove(.fullSizeContentView)
        window.titlebarAppearsTransparent = false
        window.titleVisibility = .visible
        window.titlebarSeparatorStyle = .automatic
        for button in buttons { window.standardWindowButton(button)?.isHidden = false }
    }
}

/// Where the tab that shows and hides the pill stands, on the screen (origin at its bottom
/// left): centred on the window's top edge and just above it, where it covers none of the
/// application's window, or just inside that edge where the screen leaves no room above.
struct AppStreamTabPlace: Equatable {
    static let size = NSSize(width: 36, height: 10)
    var frame: NSRect
    var isInside: Bool

    static func place(window: NSRect, visible: NSRect) -> AppStreamTabPlace {
        let isInside = window.maxY + size.height > visible.maxY
        let origin = NSPoint(x: window.midX - size.width / 2, y: isInside ? window.maxY - size.height : window.maxY)
        return AppStreamTabPlace(frame: NSRect(origin: origin, size: size), isInside: isInside)
    }
}

enum AppStream {
    /// Whether `session` was started for an application, which the core knows from the start:
    /// the window must know before it first shows, and the host's first state of the window
    /// comes later.
    static func isStreaming(_ session: ViewerSession) -> Bool {
        session.isAppStream()
    }
}
