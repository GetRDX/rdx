#if RDX_APP_AGENT
import Foundation
import RDXCore
import RDXPresenter

/// Where a window the owner opened offers itself to the headed agent
/// (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`, "Headed mode"). The app's instance
/// is that place, in a build made with `RDX_APP_AGENT=1` from bindings with `agent-mcp`.
protocol AgentSessions: AnyObject {
    func agentWindow(window: UInt64, shell: AgentWindow)
    func agent(window: UInt64) -> AgentPill?
    func markLocalInput(window: UInt64)
    func resumeAgent(window: UInt64)
    func stopAgent(window: UInt64)
}

extension AppInstance: AgentSessions {}

/// What the agent asks of one window: its next picture, from the window's presenter, and
/// that the window look again at its agent.
///
/// The app calls `grab` on a thread of its own, which may wait; `agentChanged` on any thread,
/// which only hands off to the main queue. The window closes this before it closes and
/// destroys its presenter: no grab starts after, and the presenter's close ends one that waits.
final class AgentShell: AgentWindow, @unchecked Sendable {
    @MainActor weak var window: SessionWindow?
    private let condition = NSCondition()
    /// The window's presenter, until the window lets go of it.
    private var presenter: OpaquePointer?
    private var isGrabbing = false

    init(presenter: OpaquePointer) {
        self.presenter = presenter
    }

    func grab(timeoutMs: UInt32) -> AgentFrame? {
        condition.lock()
        guard let presenter, !isGrabbing else {
            condition.unlock()
            return nil
        }
        isGrabbing = true
        condition.unlock()
        var grabbed: UnsafeMutablePointer<rdx_presenter_grab>?
        let status = rdx_presenter_grab_next(presenter, timeoutMs, &grabbed)
        // The copy outlives the presenter: the window may destroy it from here on.
        condition.lock()
        isGrabbing = false
        condition.broadcast()
        condition.unlock()
        guard let grabbed else { return nil }
        defer { rdx_presenter_grab_free(grabbed) }
        guard status == 0 else { return nil }
        return Self.frame(of: grabbed.pointee)
    }

    func agentChanged() {
        DispatchQueue.main.async { [weak self] in self?.window?.agentChanged() }
    }

    /// No grab starts from now on.
    func close() {
        condition.lock()
        presenter = nil
        condition.unlock()
    }

    /// Returns once no grab waits on the presenter, which the window has closed meanwhile so
    /// that a waiting grab ends at once.
    func waitIdle() {
        condition.lock()
        while isGrabbing { condition.wait() }
        condition.unlock()
    }

    /// The picture packed row after row, without the presenter's padding; nil for one whose
    /// description does not hold together.
    private static func frame(of grab: rdx_presenter_grab) -> AgentFrame? {
        let width = Int(grab.width)
        let height = Int(grab.height)
        let chromaWidth = (width + 1) / 2 * 2
        let chromaHeight = (height + 1) / 2
        guard grab.struct_size >= UInt32(MemoryLayout<rdx_presenter_grab>.size),
              width > 0, height > 0, let luma = grab.y, let chroma = grab.uv,
              Int(grab.y_stride) >= width, Int(grab.uv_stride) >= chromaWidth else { return nil }
        var y = Data(capacity: width * height)
        for row in 0..<height { y.append(luma + row * Int(grab.y_stride), count: width) }
        var uv = Data(capacity: chromaWidth * chromaHeight)
        for row in 0..<chromaHeight { uv.append(chroma + row * Int(grab.uv_stride), count: chromaWidth) }
        return AgentFrame(frameId: UInt64(grab.frame_id), width: grab.width, height: grab.height,
                          matrix: grab.matrix, fullRange: grab.full_range != 0, y: y, uv: uv)
    }
}
#endif
