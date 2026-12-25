import Foundation
import os
import RDXCore

enum StatsLine {
    /// `displays` is the session's list at the moment, none before it has started.
    static func text(_ stats: SessionStats, displays: DisplayList? = nil) -> String {
        func fixed(_ value: Double, digits: Int) -> String {
            String(format: "%.*f", locale: Locale(identifier: "en_US_POSIX"), digits, value)
        }
        func milliseconds(_ value: UInt32?) -> String? { value.map { fixed(Double($0) / 1000, digits: 2) } }
        func rate(_ value: Double?) -> String? { value.map { fixed($0, digits: 1) } }
        let size: String?
        if let width = stats.encodedWidth, let height = stats.encodedHeight { size = "\(width)x\(height)" }
        else { size = nil }
        let fields: [(String, String?)] = [
            ("rtt_ms", milliseconds(stats.rttUs)),
            ("rtt_min_ms", milliseconds(stats.rttMinUs)),
            ("mbps", stats.bitrateReceivedBps.map { fixed(Double($0) / 1_000_000, digits: 2) }),
            ("fps_received", rate(stats.framesReceivedPerSecond)),
            ("fps_presented", rate(stats.framesPresentedPerSecond)),
            ("decode_ms", milliseconds(stats.receiveToDecodeUs)),
            ("present_ms", milliseconds(stats.receiveToPresentUs)),
            ("loss_events", String(stats.lossEvents)),
            ("recovered", String(stats.framesRecovered)),
            ("dropped", String(stats.framesDropped)),
            ("size", size),
            ("datagram", stats.datagramSize.map { String($0) }),
            ("path", stats.selectedPath.map(path)),
            ("tailscale", stats.tailscalePath.map(tailscale)),
            // The bench reads `path` and `codec` by name, so a field appended is safe.
            ("display", displays.map { displayStat(list: $0) }),
            ("codec", stats.codec.map(codecStatsWord)),
        ]
        return "rdx-viewer: stats" + fields.map { " \($0.0)=\($0.1 ?? "-")" }.joined()
    }

    private static func path(_ path: PathClass) -> String {
        switch path {
        case .wired: return "wired"
        case .wifi: return "wifi"
        case .tailscale: return "tailscale"
        case .other: return "other"
        }
    }
    private static func tailscale(_ path: TailscalePath) -> String {
        switch path {
        case .direct: return "direct"
        case .relayed: return "relayed"
        case .peerRelay: return "peer_relay"
        }
    }
}

public enum AppOutput {
    public static func error(_ line: String) {
        FileHandle.standardError.write(Data((line + "\n").utf8))
    }

    /// Says why the app did not start: `line` with the error on standard error, which a
    /// terminal shows, and in the unified log (the app's subsystem, category `startup`), which
    /// is all that a launch by LaunchServices keeps. The error's type is public there; its
    /// text can hold a path of this account's, so it is private, as the core's lines are.
    public static func failed(_ line: String, error: Error) {
        self.error("\(line) (\(error))")
        let kind = String(reflecting: type(of: error))
        let text = String(describing: error)
        Logger(subsystem: Identity.bundleIdentifier, category: "startup")
            .error("\(line, privacy: .public) \(kind, privacy: .public): \(text, privacy: .private)")
    }
}
