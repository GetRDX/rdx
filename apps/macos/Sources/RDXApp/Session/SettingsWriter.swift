import Foundation
import RDXCore

/// One change a session window makes, and nothing else of the record.
enum SettingsChange: Equatable {
    case cursorMode(CursorMode)
    case modifierSwap(Bool)
    case mediaInsideTailscale(Bool)
    case showStatistics(Bool)
    /// Whether the sessions keep both computers' clipboards in step.
    case clipboardSync(Bool)
    /// Whether viewer-to-host microphone audio runs through noise suppression.
    case micNoiseSuppression(Bool)

    func applied(to settings: ViewerSettings) -> ViewerSettings {
        var changed = settings
        switch self {
        case .cursorMode(let mode): changed.cursorMode = mode
        case .modifierSwap(let isOn): changed.modifierSwap = isOn
        case .mediaInsideTailscale(let isOn): changed.mediaInsideTailscale = isOn
        case .showStatistics(let isOn): changed.showStatistics = isOn
        case .clipboardSync(let isOn): changed.clipboardSync = isOn
        case .micNoiseSuppression(let isOn): changed.micNoiseSuppression = isOn
        }
        return changed
    }
}

/// Saves a session window's changes, off the thread that draws.
///
/// `Settings::set` replaces the whole record, and the interface, `rdx viewer`, `rdx tui` and the
/// sessions write the same file. So each change reads the file again on the writer's queue,
/// right before it saves, and changes the one field: a choice made elsewhere since the window
/// opened, or a session's window size, is not written back as it was.
final class SettingsWriter: @unchecked Sendable {
    private let root: String
    private let queue = DispatchQueue(label: Identity.bundleIdentifier + ".settings", qos: .utility)

    init(root: String) {
        self.root = root
    }

    /// Calls `completion` on the writer's queue with the record as saved, or nil when the
    /// change could not be saved and the file is what it was.
    func save(_ change: SettingsChange, completion: @escaping @Sendable (ViewerSettings?) -> Void) {
        queue.async { [root] in
            let latest = Settings.load(root: root)
            let changed = change.applied(to: latest.get())
            do {
                try latest.set(settings: changed)
                completion(changed)
            } catch {
                completion(nil)
            }
        }
    }
}
