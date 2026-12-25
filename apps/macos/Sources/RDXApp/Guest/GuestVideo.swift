import AppKit
import RDXCore
import RDXFrameSink
import RDXPresenter

/// What the presenter tells a guest window: the decoded picture's size, which the presenter
/// reports on one of its own threads and the window reads on the main queue.
final class GuestVideoEvents {
    @MainActor weak var video: GuestVideo?

    func picture(width: UInt32, height: UInt32) {
        DispatchQueue.main.async { [weak self] in self?.video?.sized(width: width, height: height) }
    }
}

/// The host's HEVC or H.264 frames in a guest window: the presenter and frame sink an owner's
/// session window shows its picture with, attached to the guest session's port. The session
/// chooses a video codec only while it is attached, and only one the presenter's sink says it
/// decodes (HEVC where this Mac's hardware does), so a window without one stays on JPEG.
///
/// The presenter's layer goes into the view it is made for, above that view's other views, and
/// shows only while the session presents video: the session ends an attempt when a JPEG picture
/// follows it, and the layer hides at once. The attempt the session ends with stays shown under
/// the window's sentence until the window closes.
@MainActor
final class GuestVideo {
    private let events = GuestVideoEvents()
    private var sink: OpaquePointer?
    private var handle: OpaquePointer?
    /// Told the decoded picture's size in pixels at the first decode of each attempt, and each
    /// time it changes. The session begins an attempt at the first video frame after a JPEG
    /// picture, so the video's size is told again whenever video follows JPEG.
    var onSize: ((Int, Int) -> Void)?

    /// A presenter drawing into `view`, a view in a window, or nil where none can be made.
    init?(view: NSView) {
        var display = rdx_presenter_display()
        guard rdx_presenter_appkit_display(Unmanaged.passUnretained(view).toOpaque(), &display) == 0 else {
            return nil
        }
        var reports = rdx_presenter_sink_events()
        reports.struct_size = UInt32(MemoryLayout<rdx_presenter_sink_events>.size)
        reports.context = Unmanaged.passUnretained(events).toOpaque()
        reports.picture_size = { context, width, height in
            guard let context else { return }
            Unmanaged<GuestVideoEvents>.fromOpaque(context).takeUnretainedValue().picture(width: width, height: height)
        }
        // The display is released by the presenter, also when it refuses to be made.
        guard rdx_presenter_sink_create(&display, { rdx_viewer_now_us() }, &reports, &sink) == 0 else { return nil }
        events.video = self
    }

    /// Attaches the presenter to `session`'s port. False when the session takes none, which
    /// then stays on JPEG; the port is given back in `close` either way.
    func attach(to session: GuestSession) -> Bool {
        handle = OpaquePointer(bitPattern: UInt(session.presenterPort()))
        guard let handle, sink != nil else { return false }
        var frameSink = rdx_frame_sink()
        rdx_presenter_sink_frame_sink(sink, &frameSink)
        return rdx_viewer_session_attach_frame_sink(handle, &frameSink) == 0
    }

    /// Draws the picture at `rect` of the view, in its points with y up as AppKit's are.
    func place(_ rect: CGRect, in view: NSView) {
        guard let presenter = rdx_presenter_sink_presenter(sink), rect.width > 0, rect.height > 0 else { return }
        var layout = rdx_presenter_layout()
        layout.struct_size = UInt32(MemoryLayout<rdx_presenter_layout>.size)
        layout.visible = 1
        layout.x = rect.minX
        // The presenter measures from the view's top.
        layout.y = view.isFlipped ? rect.minY : view.bounds.height - rect.maxY
        layout.width = rect.width
        layout.height = rect.height
        layout.zoom = 1
        _ = rdx_presenter_set_layout(presenter, &layout)
    }

    /// Ends the presenter in the order the frame interface gives: close, detach, destroy, and
    /// last the session's port. Idempotent.
    func close() {
        events.video = nil
        onSize = nil
        guard let sink else { return }
        self.sink = nil
        rdx_presenter_close(rdx_presenter_sink_presenter(sink))
        if let handle { rdx_viewer_session_detach_frame_sink(handle) }
        rdx_presenter_sink_destroy(sink)
        if let handle, rdx_viewer_session_release_presenter_port(handle) != 0 {
            AppOutput.error("RDX: presenter handle release was refused.")
        }
        handle = nil
    }

    fileprivate func sized(width: UInt32, height: UInt32) {
        guard sink != nil, width > 0, height > 0 else { return }
        onSize?(Int(width), Int(height))
    }
}
