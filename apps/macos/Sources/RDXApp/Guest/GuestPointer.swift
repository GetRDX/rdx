import CoreGraphics

/// A pixel of the host's picture, as the core takes the pointer.
struct GuestPixel: Equatable {
    let x: UInt16
    let y: UInt16
}

/// Where the host's picture lies in a view: as large as the view holds with its shape kept,
/// centred, and the rest is bars. The window draws the picture at `rect` and reads the
/// pointer through `pixel(at:clamped:)`, so that what is drawn and what is pointed at are the
/// same place.
struct GuestPictureLayout: Equatable {
    /// The picture's own size, in pixels.
    let width: Int
    let height: Int
    /// The view's size, in points.
    let view: CGSize

    var rect: CGRect {
        guard width > 0, height > 0, view.width > 0, view.height > 0 else { return .zero }
        // Products before the division, so that a picture that fills one edge is exactly as
        // long as the view there.
        let (w, h) = (CGFloat(width), CGFloat(height))
        let size = view.width * h <= view.height * w
            ? CGSize(width: view.width, height: view.width * h / w)
            : CGSize(width: view.height * w / h, height: view.height)
        return CGRect(x: (view.width - size.width) / 2, y: (view.height - size.height) / 2,
                      width: size.width, height: size.height)
    }

    /// The pixel under `point`, measured from the view's top left. Outside the picture there
    /// is none, or with `clamped` the nearest one on its edge.
    func pixel(at point: CGPoint, clamped: Bool) -> GuestPixel? {
        let rect = rect
        guard rect.width > 0, rect.height > 0, point.x.isFinite, point.y.isFinite else { return nil }
        guard clamped || rect.contains(point) else { return nil }
        let column = ((point.x - rect.minX) / rect.width * CGFloat(width)).rounded(.down)
        let row = ((point.y - rect.minY) / rect.height * CGFloat(height)).rounded(.down)
        return GuestPixel(x: Self.edge(column, width), y: Self.edge(row, height))
    }

    private static func edge(_ value: CGFloat, _ count: Int) -> UInt16 {
        UInt16(min(max(value, 0), CGFloat(count - 1)))
    }
}

/// What the window gives `GuestSession.pointer`.
struct GuestPointerSend: Equatable {
    let pixel: GuestPixel
    let down: Bool
}

/// The primary button over the picture, as the host is told of it. A press begins only in the
/// picture. A button held there is followed outside it, at the picture's edge, and its release
/// is always sent: the host is never left with a button down.
struct GuestPointerGesture {
    private var isHeld = false

    mutating func moved(to point: CGPoint, in layout: GuestPictureLayout) -> GuestPointerSend? {
        send(point, in: layout, down: isHeld)
    }

    mutating func pressed(at point: CGPoint, in layout: GuestPictureLayout) -> GuestPointerSend? {
        guard let sent = send(point, in: layout, down: true, clamped: false) else { return nil }
        isHeld = true
        return sent
    }

    mutating func released(at point: CGPoint, in layout: GuestPictureLayout) -> GuestPointerSend? {
        guard isHeld else { return nil }
        isHeld = false
        return send(point, in: layout, down: false, clamped: true)
    }

    private func send(_ point: CGPoint, in layout: GuestPictureLayout, down: Bool, clamped: Bool? = nil) -> GuestPointerSend? {
        layout.pixel(at: point, clamped: clamped ?? isHeld).map { GuestPointerSend(pixel: $0, down: down) }
    }
}
