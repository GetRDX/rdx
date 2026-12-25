import RDXFrameSink

/// What the app is called on this channel. In the app these literals stand here and nowhere
/// else: no other Swift file writes them out.
///
/// The app is a standalone application with an identity of its own. It never shares or takes
/// over the retired Electron viewer's bundle identifier, and the development and release channels
/// never share one either. The channel is chosen when the app is compiled: `Package.swift`
/// defines `RDX_RELEASE_CHANNEL` when `RDX_BUILD_CHANNEL` is `release`, as
/// `scripts/app/bundle.py --channel release` builds it, and the development identity otherwise.
public enum Identity {
#if RDX_RELEASE_CHANNEL
    /// The release channel's bundle identifier.
    public static let bundleIdentifier = "dev.panicisreal.rdx.app.release"
    /// The name of the executable inside the bundle, and of the app.
    public static let executableName = "RDX"
#else
    /// The development channel's bundle identifier.
    public static let bundleIdentifier = "dev.panicisreal.rdx.app.development"
    /// The name of the executable inside the bundle, and of the app.
    public static let executableName = "RDX Development"
#endif
}

/// The version of the frame interface (`rdx_frame_sink.h`) this app was compiled against.
public enum FrameInterface {
    public static let abiVersion: UInt32 = RDX_FRAME_SINK_ABI_VERSION
}
