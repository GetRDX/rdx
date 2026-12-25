import RDXCore

/// What the host last said its cursor is.
enum HostCursor: Equatable {
    case arrow
    case shape(UInt32)
}

/// What the system cursor looks like over the picture.
enum CursorLook: Equatable {
    case arrow
    case hidden
    case shape(UInt32)

    /// The host's shape is drawn only while input is live, the mode is `Local` and the host
    /// answered the `cursor` feature. While input is live and the host draws its own cursor
    /// into the video (mode `Remote`, or no `cursor` feature), the system cursor hides over
    /// the picture. Any other time it is the arrow.
    static func resolve(mode: CursorMode, hasCursorFeature: Bool, input: InputState?, host: HostCursor) -> CursorLook {
        guard input == .controlling else { return .arrow }
        guard mode == .local, hasCursorFeature else { return .hidden }
        switch host {
        case .arrow: return .arrow
        case .shape(let id): return .shape(id)
        }
    }
}
