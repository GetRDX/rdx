import Foundation
import Observation
import RDXCore

// The SwiftUI views of the session window name nothing of RDXCore (its `Button` and
// `Settings` clash with SwiftUI's own): they read the plain values below, which the model
// makes from the core's state and its words.

enum PillKind: Hashable {
    case agent, path, quality, keyboard, clipboard, sound, microphone, display, fullscreen, disconnect

    var popover: PillPopover? {
        switch self {
        case .path: return .path
        case .quality: return .quality
        case .keyboard: return .keyboard
        case .clipboard: return .clipboard
        case .sound: return .sound
        case .microphone: return .microphone
        case .display: return .display
        case .agent, .fullscreen, .disconnect: return nil
        }
    }
}

enum PillPopover: Hashable {
    case path, quality, keyboard, clipboard, sound, microphone, display
}

struct PillItem: Identifiable, Equatable {
    let kind: PillKind
    let symbol: String
    /// Only the path control, the agent's and the way out of one application's window have text.
    let text: String?
    let spoken: String
    let isAmber: Bool
    /// True when the control represents a live active microphone (renders red live accent).
    var isLive: Bool = false
    /// What a press of the agent's control does, shown after its text.
    var action: String? = nil

    var id: PillKind { kind }
}

/// A slider row: `value` and the bounds are in the unit `valueText` says.
struct SliderRow {
    let value: Double
    let range: ClosedRange<Double>
    let step: Double
    let valueText: String
    /// The words under the two ends, where the ends are named.
    let ends: (low: String, high: String)?
    let set: (Double) -> Void
}

struct ChoiceOption: Equatable {
    let tag: Int
    let title: String
}

/// A choice among a few values, as a menu.
struct ChoiceRow {
    let options: [ChoiceOption]
    let selected: Int
    let set: (Int) -> Void
}

struct MenuRow: Identifiable {
    enum Style {
        case toggle(Bool)
        case radio(Bool)
        case button
        case value(String)
        case slider(SliderRow)
        case choice(ChoiceRow)
        /// Read-only live microphone level meter in percent (`0...100`).
        case meter(Int)
        /// Press-and-hold control for Hold-to-Talk microphone mode.
        case holdToTalk(Bool, (Bool) -> Void)
    }

    let id: String
    let title: String
    let spoken: String
    let style: Style
    var isEnabled = true
    var closesPopover = false
    let perform: () -> Void
}

struct MenuSection: Identifiable {
    let id: String
    var heading: String?
    var note: String?
    var rows: [MenuRow]
}

struct CardButton: Identifiable {
    let id: Int
    let title: String
    let perform: () -> Void
}

struct CardContent {
    let title: String?
    let sentence: String?
    let buttons: [CardButton]
}

struct ToastAction {
    let title: String
    let perform: () -> Void
}

struct ToastContent {
    let id: Int
    let message: String
    let actions: [ToastAction]
}

/// What the chrome asks of the session window. The model builds closures over it, so no
/// view holds the session.
@MainActor
protocol SessionActions: AnyObject {
    func setSwap(_ isOn: Bool)
    func setPointerMode(_ mode: CursorMode)
    func sendKeys(_ item: SendKeysItem)
    func setLatched(_ modifier: LatchedModifier, _ isOn: Bool)
    /// Sync clipboard: on, both computers' clipboards follow each other; saved for the next
    /// sessions too.
    func setClipboardSync(_ isOn: Bool)
    func clipboardCancel()
    func clipboardAllowAccess()
    func setMediaInsideTailscale(_ isOn: Bool)
    func setStatistics(_ isOn: Bool)
    func copyDiagnostics()
    func toggleFullscreen()
    func disconnect()
    func popoverChanged(_ popover: PillPopover?)
    func returnToDesktop()
    /// The toast's close button: the notice it shows is silenced for the session.
    func dismissToast()
    /// Asks the core for `settings`; the model shows the status the core answers with.
    func setQuality(_ settings: QualitySettings)
    func dismissNotice(_ scope: NoticeScope)
    /// Mute and volume, the session's own: never saved, and the host keeps sending.
    func setMuted(_ isMuted: Bool)
    /// A linear gain from 0 to 1.
    func setVolume(_ volume: Double)
    /// Viewer-to-host microphone controls (session-local, never saved).
    func setMicEnabled(_ isEnabled: Bool)
    func setMicMode(_ mode: MicMode)
    func selectMicDevice(_ uid: String?)
    /// Client-side microphone noise suppression (applied live and persisted).
    func setMicNoiseSuppression(_ isEnabled: Bool)
    /// 1-tap mic + Skydive `⌃Space` helper (strictly gated on `isMicReadyForVoiceCommand`).
    func triggerSkydiveVoiceCommand()
    /// Asks the host to show display `id` of its list.
    func selectDisplay(id: UInt8)
    /// The agent's control: Stop while the agent acts, Resume once the owner paused it.
    func agentControl()
    func setScaleMode(_ mode: ScaleMode)
}

@MainActor
@Observable
final class SessionModel {
    var state: SessionState = .connecting
    var card: CardContent?
    var path: PathInfo?
    var input: InputState?
    var features: [String] = []
    var hostPlatform: HostPlatform?
    var isThisDevice = false
    var isSwapOffered = false
    var isSwapOn = false
    var pointerMode: CursorMode = .local
    var scaleMode: ScaleMode = .fit
    var isMediaInsideTailscale = false
    var isShowingStatistics = false
    var didCopyDiagnostics = false
    /// Where the session's sound stands, as the core last said it (`audio_state`).
    var audio: AudioState = .unavailable
    /// Mute and volume as this window asked the session for them: a session starts unmuted
    /// at full volume, and nothing of them is saved.
    var isMuted = false
    var volume: Double = 1
    /// The host's display name when known, for host-named driver remediation wording.
    var hostName: String?
    /// Where the session's microphone forwarding stands, as the core last said it (`micState`).
    var mic: MicUiState = .unavailable
    /// Activation mode for this session (Continuous toggle vs Hold to talk). Never saved.
    var micMode: MicMode = .toggle
    /// Live smoothed microphone input level in `[0.0, 1.0]`.
    var micLevel: Float = 0
    /// Available local macOS microphone capture devices.
    var micDevices: [MicInputDevice] = []
    /// Explicitly chosen CoreAudio input device UID, or nil for System default.
    var selectedMicDeviceID: String?
    /// Whether client-side microphone noise suppression is enabled for this session.
    var isMicNoiseSuppressionOn = false
    /// Synchronized with `Toolbar.micActiveIndicator()` (persists while the pill auto-hides).
    var isMicActiveIndicatorShown = false
    /// Where quality stands: what was asked for and what the host has in force. None before
    /// the session has one.
    var quality: QualityStatus?
    /// The host's displays as the core last said them. None before the session has started.
    var displayList: DisplayList?
    /// The last change to the viewer's settings could not be saved. Said in the popovers that
    /// hold a setting, until a later change is saved.
    var isSettingsUnsaved = false
    var stats: SessionStats?
    var clipboard = ClipboardProgress()
    /// The saved choice to keep both clipboards in step. Off for a computer whose settings
    /// are not kept, as the core starts such a session.
    var isClipboardSyncOn = false
    var hasClipboardService = false
    /// Where the headed agent that drives the window stands; nil while none does, and always
    /// in a build without the agent.
    var agent: AgentPill?
    var isFullscreen = false
    /// The session shows one application's window, whose way out ends the stream.
    var isAppStream = false
    /// The saved choice to send the system's own keys to the remote computer in full screen.
    var isSystemShortcutsOn = true
    var openPopover: PillPopover?
    var screenVisibleHeight: Double?
    var latched: Set<LatchedModifier> = []
    /// Raised by the chord: the pill takes the keyboard.
    var focusRequest = 0
    var toast: ToastContent?
    @ObservationIgnored var onToastHoverChanged: (() -> Void)?
    @ObservationIgnored var isPointerOverToast = false {
        didSet {
            if isPointerOverToast != oldValue { onToastHoverChanged?() }
        }
    }
    @ObservationIgnored weak var actions: SessionActions?

    var hasClipboard: Bool { hasClipboardService && features.contains("clipboard") }
    /// The displays while the session presents; only then can one be chosen.
    var shownDisplays: DisplayList? {
        if case .presenting = state { return displayList }
        return nil
    }
    var hasCursor: Bool { features.contains("cursor") }
    /// The modifiers of the session's own chords: the saved choice until the session is
    /// started, then the one it goes by.
    var shortcutKeys: ShortcutKeys = .standard
    var hint: String? {
        input.flatMap { pillHintFor(input: $0, isThisDevice: isThisDevice, shortcutKeys: shortcutKeys, keyboard: .apple) }
    }
    /// The rows with a number: the panel is taller with every row, and a window can be 320 pt
    /// high. A row without one (a host with no quality controls reports none of the host's
    /// rows) is left out until it has one.
    var statRows: [StatRow] {
        stats.map { RDXCore.statRows(stats: $0).filter { $0.value != Words.all.statUnknown } } ?? []
    }

    func setPopover(_ popover: PillPopover?) {
        guard openPopover != popover else { return }
        openPopover = popover
        actions?.popoverChanged(popover)
    }

    // MARK: The pill

    var pillItems: [PillItem] {
        pillControls(hasClipboard: hasClipboard, hasSound: hasSound, displays: shownDisplays,
                     agent: agent, hasMicrophone: hasMicrophone)
            .compactMap(item)
    }

    private func item(_ control: PillControl) -> PillItem? {
        let spoken = pillLabel(control: control, isOn: control == .fullscreen && isFullscreen) ?? ""
        switch control {
        case .agent:
            guard let agent else { return nil }
            let words = agentPillWords(state: agent)
            let isControlling = agent == .controlling
            return PillItem(kind: .agent, symbol: isControlling ? "cursorarrow.motionlines" : "pause.circle", text: words.text,
                            spoken: pillLabel(control: control, isOn: isControlling) ?? words.text,
                            isAmber: isControlling, action: words.action)
        case .path:
            let word = path.map { pathWord(word: $0.word) }
            return PillItem(kind: .path, symbol: "circle.fill", text: word,
                            spoken: word.map { PillAccessibility.pathLabel(base: spoken, word: $0) } ?? spoken,
                            isAmber: path?.word == .relayed)
        case .quality:
            return PillItem(kind: .quality, symbol: "speedometer", text: nil, spoken: spoken, isAmber: false)
        case .keyboard:
            return PillItem(kind: .keyboard, symbol: "keyboard", text: nil, spoken: spoken, isAmber: false)
        case .clipboard:
            return PillItem(kind: .clipboard, symbol: "doc.on.clipboard", text: nil, spoken: spoken, isAmber: false)
        case .fullscreen where isAppStream:
            return nil
        case .fullscreen:
            return PillItem(kind: .fullscreen,
                            symbol: isFullscreen ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right",
                            text: nil, spoken: spoken, isAmber: false)
        case .disconnect where isAppStream:
            // One application's window says in words that its way out ends the stream.
            let word = pillEndStreamLabel()
            return PillItem(kind: .disconnect, symbol: "xmark", text: word, spoken: word, isAmber: false)
        case .disconnect:
            return PillItem(kind: .disconnect, symbol: "xmark", text: nil, spoken: spoken, isAmber: false)
        case .sound:
            return PillItem(kind: .sound, symbol: isMuted ? "speaker.slash.fill" : "speaker.wave.2.fill", text: nil,
                            spoken: spoken, isAmber: false)
        case .microphone:
            let isLive = isMicReadyForVoiceCommand(state: mic)
            let isAmber = mic == .driverMissing || mic == .driverError || mic == .paused
            return PillItem(kind: .microphone, symbol: isLive ? "mic.fill" : "mic.slash.fill", text: nil,
                            spoken: pillLabel(control: .microphone, isOn: isLive) ?? Words.microphone.microphone,
                            isAmber: isAmber, isLive: isLive)
        case .display:
            return PillItem(kind: .display, symbol: "display.2", text: nil, spoken: spoken, isAmber: false)
        }
    }

    // MARK: The popovers

    func sections(for popover: PillPopover) -> [MenuSection] {
        let sections: [MenuSection]
        switch popover {
        case .path: sections = pathSections
        case .quality: sections = qualitySections
        case .keyboard: sections = keyboardSections
        case .microphone: sections = microphoneSections
        // None holds a saved setting: mute and volume are the session's alone, and so is the
        // display shown.
        case .clipboard: return clipboardSections
        case .sound: return soundSections
        case .display: return displaySections
        }
        guard isSettingsUnsaved else { return sections }
        return sections + [MenuSection(id: "unsaved", heading: nil, note: Words.all.settingsNotSaved, rows: [])]
    }

    func toggle(_ id: String, _ command: PillCommand, isOn: Bool, perform: @escaping (Bool) -> Void) -> MenuRow {
        let spoken = pillCommandLabel(command: command, isOn: isOn)
        return MenuRow(id: id, title: PillAccessibility.visibleText(spoken), spoken: spoken,
                       style: .toggle(isOn), perform: { perform(!isOn) })
    }

    func button(_ id: String, _ command: PillCommand, isEnabled: Bool = true,
                        perform: @escaping () -> Void) -> MenuRow {
        let spoken = pillCommandLabel(command: command, isOn: false)
        return MenuRow(id: id, title: spoken, spoken: spoken, style: .button, isEnabled: isEnabled, perform: perform)
    }

    private var pathSections: [MenuSection] {
        [MenuSection(id: "path", heading: nil, note: path?.sentence, rows: [
            toggle("inside", .keepMediaInsideTailscale, isOn: isMediaInsideTailscale) { [weak actions] on in
                actions?.setMediaInsideTailscale(on)
            },
        ])]
    }

    private var keyboardSections: [MenuSection] {
        var sections = [basicsSection, latchSection]
        let keys = SendKeys.items(for: hostPlatform).map { item in
            MenuRow(id: "keys-\(item.title)", title: item.title, spoken: item.title, style: .button,
                    closesPopover: true, perform: { [weak actions] in actions?.sendKeys(item) })
        }
        if !keys.isEmpty { sections.append(MenuSection(id: "keys", heading: nil, note: nil, rows: keys)) }
        return sections
    }

    /// The swap where the session offers it, and who draws the cursor.
    private var basicsSection: MenuSection {
        var rows: [MenuRow] = []
        if isSwapOffered {
            rows.append(toggle("swap", .modifierSwap, isOn: isSwapOn) { [weak actions] on in actions?.setSwap(on) })
        }
        guard hasCursor else {
            return MenuSection(id: "basics", heading: nil, note: Words.all.hostDrawsItsOwnCursor, rows: rows)
        }
        rows.append(pointerRow("local", .localPointer, .local))
        rows.append(pointerRow("remote", .remotePointer, .remote))
        return MenuSection(id: "basics", heading: nil, note: nil, rows: rows)
    }

    /// Modifiers held for the next key typed, under the Send Keys heading.
    private var latchSection: MenuSection {
        let rows = LatchedModifier.allCases.map { modifier -> MenuRow in
            let isOn = latched.contains(modifier)
            let title = modifierName(keyboard: .apple, key: modifier.key)
            return MenuRow(id: "latch-\(title)", title: title, spoken: title + ", " + (isOn ? "on" : "off"),
                           style: .toggle(isOn), perform: { [weak actions] in actions?.setLatched(modifier, !isOn) })
        }
        return MenuSection(id: "latch", heading: pillCommandLabel(command: .sendKeys, isOn: false),
                           note: Words.all.latchedModifiersHeading, rows: rows)
    }

    private func pointerRow(_ id: String, _ command: PillCommand, _ mode: CursorMode) -> MenuRow {
        let spoken = pillCommandLabel(command: command, isOn: mode == pointerMode)
        return MenuRow(id: id, title: PillAccessibility.visibleText(spoken), spoken: spoken,
                       style: .radio(mode == pointerMode), perform: { [weak actions] in actions?.setPointerMode(mode) })
    }

    private var clipboardSections: [MenuSection] {
        let isRunning = clipboard.isRunning
        var rows = [
            toggle("sync", .syncClipboard, isOn: isClipboardSyncOn) { [weak actions] on in actions?.setClipboardSync(on) },
        ]
        if isRunning {
            rows.append(button("cancel", .cancelClipboard) { [weak actions] in actions?.clipboardCancel() })
        }
        if clipboard.needsAccess && !isRunning {
            rows.append(button("access", .allowClipboardAccess) { [weak actions] in actions?.clipboardAllowAccess() })
        }
        return [MenuSection(id: "clipboard", heading: nil, note: clipboard.outcome.map { clipboardOutcome(status: $0.status, direction: $0.direction) }, rows: rows)]
    }
}
