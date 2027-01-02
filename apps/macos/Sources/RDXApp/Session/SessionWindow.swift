import AppKit
import RDXCore
import RDXFrameSink
import RDXPresenter

/// How a new session's window opens.
enum FullScreenAtOpen {
    /// Whether a window that has just begun to present enters full screen: only a new desktop
    /// session set to open that way, as an application's window always opens as a window.
    static func entersFullScreen(setting: SessionOpening, isAppStream: Bool, isFullScreen: Bool) -> Bool {
        setting == .fullscreen && !isAppStream && !isFullScreen
    }
}

/// Where the core reports one session. A new session gets a bridge of its own, and a window
/// that let go of the old one hears nothing more from it: an `Ended` from a session that was
/// replaced is not the new session's.
///
/// Callbacks arrive on the core's threads, and also on the shell's own thread inside `key()`
/// and `pointer()`: each only hands off to the main queue, and none waits for it.
final class SessionEventsBridge: SessionEvents {
    @MainActor weak var window: SessionWindow?

    func onState(state: SessionState) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(state) }
    }

    func onStats(stats: SessionStats) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(stats) }
    }

    func onCursor(event: CursorEvent) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(cursor: event) }
    }

    func onClipboard(event: ClipboardEvent) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(clipboard: event) }
    }

    func onInput(state: InputState) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(input: state) }
    }

    func onPath(path: PathInfo) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(path: path) }
    }

    func onQuality(status: QualityStatus) {
        DispatchQueue.main.async { [weak self] in self?.window?.qualityChanged() }
    }

    func onNotice(notice: QualityNotice?) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(notice: notice) }
    }

    /// The window reads the core's state when it gets there, not the event's: an event queued
    /// before a later change would put the older state back.
    func onAudio(state: AudioState) {
        DispatchQueue.main.async { [weak self] in self?.window?.audioChanged() }
    }
}

/// Where the session's microphone forwarding state reports. Hands off to the main queue.
final class SessionMicEventsBridge: MicEvents, @unchecked Sendable {
    @MainActor weak var window: SessionWindow?

    func onMicState(state: MicUiState) {
        DispatchQueue.main.async { [weak self] in self?.window?.micStateChanged(eventState: state) }
    }
}

/// What the presenter reports about the picture, for the life of the window.
final class PresenterEvents {
    @MainActor weak var window: SessionWindow?

    func picture(width: UInt32, height: UInt32) {
        DispatchQueue.main.async { [weak self] in self?.window?.pictureChanged(width: width, height: height) }
    }
}

/// Where the pill's machine reports.
final class ToolbarBridge: ToolbarEvents {
    @MainActor weak var window: SessionWindow?

    func onToolbar(isShown: Bool) {
        DispatchQueue.main.async { [weak self] in self?.window?.pillShownChanged(isShown) }
    }
}

private final class FlippedView: NSView {
    var onLayout: (() -> Void)?
    override var isFlipped: Bool { true }
    override func layout() {
        super.layout()
        onLayout?()
    }
}

extension ArgumentTarget {
    /// The name the person gave, shown in the window and nowhere else.
    var displayName: String {
        switch self {
        case .tailscale(let value), .lan(let value): return value
        }
    }
}

/// Where a window takes the session that the app's owner admitted for it, when a CLI
/// asked for the window. The app's instance is that place.
protocol AdmittedSessions: AnyObject {
    func attach(window: UInt64, options: StartOptions, events: SessionEvents) -> ViewerSession?
}

extension AppInstance: AdmittedSessions {}

@MainActor
final class SessionWindow: NSWindow, NSWindowDelegate, SessionActions {
    private let command: SessionCommand
    /// The window of a session the owner admitted for a CLI, and where to take it from.
    /// Nil for a window that starts its own session, for a target.
    private let admitted: (window: UInt64, sessions: AdmittedSessions)?
    /// The name in the title and in the card's sentences: the hand form's target, or the word
    /// for a host that no intent names.
    let shownName: String
    let model: SessionModel
    private let root = FlippedView()
    private let video = VideoView()
    private let pillHost: OverlayHost
    private let anchorView = PillAnchorView()
    private let cardHost: OverlayHost
    private let statsHost: OverlayHost
    private let toastHost: OverlayHost
    private let presenterEvents = PresenterEvents()
    private let pillMachine: Toolbar
    private let cursors = CursorShapes()
    private var bridge: SessionEventsBridge?
    private var micBridge: SessionMicEventsBridge?
    private var inputMonitor: AudioInputMonitor?
    private var micRequestGeneration: UInt64 = 0
    private var awaitingMicStart = false
    private var pendingVoiceCommand = false
    private var isHoldingMicChord = false
    private var services: PlatformServices?
    private var settings: Settings?
    /// Saves a choice made in the session, reading the file again right before it writes.
    private var writer: SettingsWriter?
    private var session: ViewerSession?
    private var sink: OpaquePointer?
    private var handle: OpaquePointer?
    /// The session's sound output, from the moment the host settled `audio` until the
    /// session ends or the window lets go of it.
    private var sound: SoundOutput?
    /// A session's output is started once: one that could not start is not tried again.
    private var hasStartedSound = false
    private var picture: NSSize?
    private var state: SessionState = .connecting
    private var stateSince = Monotonic.nowMs()
    private var cardRefreshAt: UInt64?
    private var wasInside = false
    private var latch = LatchedKeys()
    private var toastRules = ToastRules()
    private var toastContent: ToastContent?
    /// The notice the toast shows, so that its close button can silence it.
    private var shownNotice: QualityNotice?
    /// The display sentence the toast last showed: the core keeps a sentence until the next
    /// picture, and it is shown once.
    private var toldDisplaySentence: String?
    /// While a display switch is in flight, poll displays briefly until settled (nil when idle).
    private var displaySwitchUntil: UInt64?
    /// What the next session of this window starts with: the flags first, then, once a person
    /// changed a setting here, what they chose, so that Try Again keeps it.
    private var startQuality: QualityFlags
    private var hasChosenQuality = false
    private var announcedToast: Int?
    private var announcedCard: String?
    /// What clearing the host's saved key came to, until the state changes: its words are the
    /// card's sentence and its buttons follow it.
    private var keyForgetting: HostKeyForgetting?
    /// Clearing the host's saved key runs off the main thread and has not answered yet.
    private var isForgettingKey = false
    private var clock: DispatchSourceTimer?
    private var scheduledDeadlineMs: UInt64?
    private var isPinnedByChord = false
    /// The window is in full screen, from the transition's end to the start of the way out.
    private var isInFullScreen = false
    /// The video view, not the pill, has the keyboard.
    private var hasVideoKeyboard = false
    private var systemKeys = SystemKeyGate()
    /// Set when the release chord is typed, cleared when input is taken again. Only that
    /// blocks a retake by a menu shortcut or the window becoming key.
    private(set) var isReleasedByChord = false
    /// Whether this view currently holds remote input focus, tracked synchronously so
    /// latched-modifier sends do not revoke focus while `onInput(.controlling)` is in flight
    /// and keys typed while released do not consume latched modifiers or pause an agent.
    private var hasViewFocus = false
    private var sentCursorMode: CursorMode = .remote
    #if RDX_APP_AGENT
    /// What the headed agent grabs this window's pictures through, while the presenter lasts.
    private var agentShell: AgentShell?
    /// Where an admitted window's agent is kept: the app's instance.
    private var agentSessions: AgentSessions? { admitted?.sessions as? AgentSessions }
    #endif
    private var closing = false
    private(set) var finished = false
    private(set) var exitStatus: Int32 = 0
    var didFinish: (() -> Void)?
    /// Told once, when closing begins: the person closed the window, the session is over for
    /// good, or the app quits. The window stays until the core reports the session's end.
    var didRequestClose: (() -> Void)?
    /// Told when the session starts or stops being one that can still present.
    var isRunningChanged: ((Bool) -> Void)?
    private var hasPresentedDesktop = false
    /// The window is a hand form's, the process's only one: a session that fails before it
    /// presented ends it with one line and status 1 instead of a card.
    var isHandForm = false
    /// The title the window has while it is RDX's, and again when an application's window ended.
    private let standardTitle: String
    /// The session shows one application's window (`rdx stream`): the window is that window,
    /// with nothing of RDX's around it, and it is hidden until the host first shows the window.
    private var isAppStream = false
    /// The application's window was shown: the window is on screen in its look.
    private var hasShownAppWindow = false
    /// The host window's points and its title bar's, from its newest state.
    private var appHost: AppPoints?
    private var appTitleBarPt: UInt16 = 0
    private var appSizing = AppWindowSizing()
    /// The tab on the top edge that shows and hides the pill, while the application's window shows.
    private var appTab: AppStreamTabPanel?
    /// What the pill's machine last said, which the window follows while it is RDX's.
    private var isPillWanted = false
    /// A press that began in the remote title bar and goes to the video, also where the window's
    /// own hidden title bar would take it.
    private var isRoutingPress = false
    /// How long closing waits for the core to report the session's end.
    private static let closeBound: TimeInterval = 5
    /// How long a state stands before the card adds the reason's sentence to "Reconnecting…".
    private static let reasonDelayMs: UInt64 = 2000
    /// How often the window asks the core for the host's displays and an application's window.
    /// The core gives no event for them under the bindings, so they are read here; a quarter
    /// second shows a switch's end within a few frames and costs a lock and a short list.
    private static let displayPollMs: UInt64 = 250
    /// How often the window samples the lock-free `micLevel()` atomic while the Microphone
    /// popover is open and the mic is active/starting (0 Hz when closed or idle).
    private static let micMeterPollMs: UInt64 = 60

    init(command: SessionCommand, admitted: (window: UInt64, sessions: AdmittedSessions)? = nil) {
        self.command = command
        self.admitted = admitted
        startQuality = command.quality
        shownName = admitted == nil ? command.target.displayName : Words.all.admittedHost
        standardTitle = admitted != nil ? Words.all.admittedTitle : windowTitle(name: shownName)
        let model = SessionModel()
        model.hostName = admitted == nil ? command.target.displayName : nil
        self.model = model
        let toolbarEvents = ToolbarBridge()
        pillMachine = Toolbar(events: toolbarEvents)
        pillHost = Overlays.pill(model)
        cardHost = Overlays.card(model)
        statsHost = Overlays.stats(model)
        toastHost = Overlays.toast(model)
        let size = command.window ?? WindowSize(width: 1280, height: 800)
        super.init(contentRect: NSRect(x: 0, y: 0, width: Double(size.width), height: Double(size.height)),
                   styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        toolbarEvents.window = self
        if let saved = PillAnchorPlace.saved() { pillMachine.setAnchor(fraction: saved) }
        title = standardTitle
        contentMinSize = FitRule.minimum
        collectionBehavior = [.fullScreenPrimary]
        isReleasedWhenClosed = false
        acceptsMouseMovedEvents = false
        delegate = self
        buildViews()
        observeAppActivity()
        model.actions = self
        model.onToastHoverChanged = { [weak self] in self?.updateToastAndSchedule() }
        presenterEvents.window = self
        center()
    }

    required init?(coder: NSCoder) { return nil }

    /// The window gives the system's keys back at once when the app stops being the active one.
    private func observeAppActivity() {
        for name in [NSApplication.didResignActiveNotification, NSApplication.didBecomeActiveNotification] {
            NotificationCenter.default.addObserver(self, selector: #selector(appActivityChanged(_:)), name: name, object: nil)
        }
    }

    @objc private func appActivityChanged(_ notification: Notification) {
        updateSystemKeys()
    }

    /// The video fills the content view; the overlays stand above it, the pill on top of all
    /// so that nothing covers its buttons.
    private func buildViews() {
        root.frame = NSRect(origin: .zero, size: contentLayoutRect.size)
        root.wantsLayer = true
        root.layer?.backgroundColor = NSColor(red: 11 / 255, green: 12 / 255, blue: 14 / 255, alpha: 1).cgColor
        root.onLayout = { [weak self] in
            MainActor.assumeIsolated { self?.layoutOverlays() }
        }
        contentView = root
        video.frame = root.bounds
        video.autoresizingMask = [.width, .height]
        video.owner = self
        video.setAccessibilityLabel(remoteDesktopOf(name: shownName))
        root.addSubview(video)
        for host in [statsHost, cardHost, toastHost, pillHost] {
            host.onSizeChange = { [weak self] in self?.layoutOverlays() }
            root.addSubview(host)
        }
        for host in [cardHost, statsHost, toastHost] { host.hideAtOnce() }
        root.addSubview(anchorView, positioned: .below, relativeTo: pillHost)
        wireAnchor()
    }

    /// The anchor's press, drag and release go to the pill's machine and never to the remote
    /// computer; a drag that moved it is saved for the windows that open later.
    private func wireAnchor() {
        anchorView.onPress = { [weak self] x in
            guard let self else { return }
            self.pillMachine.anchorPress(x: Double(x), width: Double(self.root.bounds.width), nowMs: Monotonic.nowMs())
            self.layoutOverlays()
            self.scheduleClock()
        }
        anchorView.onDrag = { [weak self] x in
            guard let self else { return }
            self.pillMachine.anchorDrag(x: Double(x), width: Double(self.root.bounds.width), nowMs: Monotonic.nowMs())
            self.layoutOverlays()
        }
        anchorView.onRelease = { [weak self] in
            guard let self else { return }
            if let moved = self.pillMachine.anchorRelease(nowMs: Monotonic.nowMs()) { PillAnchorPlace.save(moved) }
            self.layoutOverlays()
            self.scheduleClock()
        }
        anchorView.onActivate = { [weak self] in self?.menuCommandRan() }
    }

    // MARK: Starting

    func show(services: PlatformServices) {
        self.services = services
        if let root = services.settingsRoot() {
            settings = Settings.load(root: root)
            writer = SettingsWriter(root: root)
        }
        model.adopt(settings: settings?.get())
        model.hasClipboardService = services.clipboard() != nil
        // A window the owner opened may show one application's window, which only its session
        // says: it is shown once the session is attached, and then only if it shows the desktop.
        let isShownFirst = admitted == nil
        if isShownFirst { makeKeyAndOrderFront(nil) }
        makeFirstResponder(video)
        layoutOverlays()
        if startPresenter() { startSession() }
        if !isShownFirst, !isAppStream, !closing, !finished { makeKeyAndOrderFront(nil) }
        refreshCard()
        scheduleClock()
    }

    private func startPresenter() -> Bool {
        var display = rdx_presenter_display()
        let view = Unmanaged.passUnretained(video).toOpaque()
        guard rdx_presenter_appkit_display(view, &display) == 0 else {
            failSetup("presenter_unavailable")
            return false
        }
        var reports = rdx_presenter_sink_events()
        reports.struct_size = UInt32(MemoryLayout<rdx_presenter_sink_events>.size)
        reports.context = Unmanaged.passUnretained(presenterEvents).toOpaque()
        reports.picture_size = { context, width, height in
            guard let context else { return }
            Unmanaged<PresenterEvents>.fromOpaque(context).takeUnretainedValue().picture(width: width, height: height)
        }
        guard rdx_presenter_sink_create(&display, { rdx_viewer_now_us() }, &reports, &sink) == 0,
              let presenter = rdx_presenter_sink_presenter(sink) else {
            failSetup("presenter_unavailable")
            return false
        }
        rdx_presenter_keep_last_frame(presenter)
        // A ProMotion display is asked for no more than the stream's saved cap.
        rdx_presenter_set_frame_rate_cap(presenter, UInt32(settings?.get().frameRateCap ?? 0))
        #if RDX_APP_DEVELOPMENT
        for case .decodeError(let delay) in command.faults {
            guard rdx_presenter_set_decode_error_fault(presenter, delay) == 0 else {
                failSetup("fault_unavailable")
                return false
            }
        }
        #endif
        return true
    }

    private func startSession() {
        guard let services else { return }
        let events = SessionEventsBridge()
        events.window = self
        bridge = events
        wasInside = command.insideTailscale || model.isMediaInsideTailscale
        do {
            // A saved codec this Mac no longer decodes asks for Automatic.
            let codec = decodableCodec(codec: settings?.get().codec, decodable: rdx_presenter_hardware_codecs())
            let options = StartOptions(mediaInsideTailscale: wasInside, quality: startQuality.quality,
                                       forgetQuality: startQuality.forgetQuality, audio: true,
                                       display: command.display, app: nil, codec: codec)
            let started: ViewerSession
            if let admitted {
                guard let attached = admitted.sessions.attach(window: admitted.window, options: options, events: events) else {
                    // No session waits for this window any more: its attempt ended meanwhile.
                    requestClose()
                    return
                }
                started = attached
            } else {
                started = try ViewerSession.start(target: command.target.core, options: options,
                                                  services: services, events: events)
            }
            session = started
            let micEvents = SessionMicEventsBridge()
            micEvents.window = self
            micBridge = micEvents
            started.watchMic(events: micEvents)
            let streamsApp = AppStream.isStreaming(started)
            if streamsApp {
                isAppStream = true
                enterAppStream()
            } else if isAppStream {
                leaveAppStream()
            }
            model.quality = started.quality()
            model.displayList = started.displays()
            model.shortcutKeys = started.shortcutKeys()
            micStateChanged()
            (NSApplication.shared.mainMenu as? AppMainMenu)?.displays?.refresh()
            if model.isSwapOn { started.setModifierSwap(isOn: true) }
            #if RDX_APP_DEVELOPMENT
            for case .core(let fault) in command.faults { try started.injectFault(fault: fault) }
            if command.window == nil, let probe = started.probeWindow() {
                setContentSize(NSSize(width: Double(probe.width), height: Double(probe.height)))
            }
            #endif
            resized()
            guard attachPresenter(to: started) else {
                failSetup("presenter_attach")
                return
            }
            layoutPresenter()
            // The window became key before there was a session to tell.
            if firstResponder === video { focus(true) }
            offerToAgent()
            if isAppStream {
                pollAppWindow()
                if isKeyWindow { started.appWindowFocusChanged(isFocused: true) }
            }
        } catch let error as StartError {
            failSetup(StartFailure.word(error))
        } catch {
            failSetup("session_setup")
        }
    }

    private func attachPresenter(to session: ViewerSession) -> Bool {
        handle = OpaquePointer(bitPattern: UInt(session.presenterPort()))
        var frameSink = rdx_frame_sink()
        rdx_presenter_sink_frame_sink(sink, &frameSink)
        guard let handle else { return false }
        return rdx_viewer_session_attach_frame_sink(handle, &frameSink) == 0
    }

    /// A session that could not be set up says one line, with a fixed word for the step
    /// and nothing of the target, and the app exits with a failure status.
    private func failSetup(_ reason: String) {
        exitStatus = 1
        AppOutput.error("RDX: session setup failed (" + reason + ").")
        requestClose()
    }

    /// Ends the session that ran and starts the target again, in this window and with its
    /// presenter.
    private func restart() {
        guard !closing, !finished else { return }
        bridge?.window = nil
        bridge = nil
        micBridge?.window = nil
        micBridge = nil
        micRequestGeneration &+= 1
        awaitingMicStart = false
        pendingVoiceCommand = false
        isHoldingMicChord = false
        stopInputMonitor()
        stopSound()
        session?.close()
        detachPresenter()
        session = nil
        model.setPopover(nil)
        hasStartedSound = false
        model.audio = .unavailable
        model.isMuted = false
        model.volume = 1
        model.mic = .unavailable
        model.micMode = .toggle
        model.micLevel = 0
        updateMicIndicator(isLive: false)
        cursors.reset()
        latch = LatchedKeys()
        model.latched = []
        model.clipboard = ClipboardProgress()
        model.features = []
        model.hostPlatform = nil
        model.input = nil
        hasViewFocus = false
        updateSystemKeys()
        model.path = nil
        model.stats = nil
        if hasChosenQuality, let chosen = model.quality?.requested {
            startQuality = QualityFlags(quality: chosen, forgetQuality: startQuality.forgetQuality)
        }
        model.quality = nil
        model.displayList = nil
        toldDisplaySentence = nil
        shownNotice = nil
        withdrawToast()
        model.isSwapOffered = false
        sentCursorMode = .remote
        picture = nil
        appHost = nil
        appSizing = AppWindowSizing()
        updateCursor()
        received(.connecting)
        startSession()
    }

    // MARK: What the core reports

    func received(_ state: SessionState) {
        self.state = state
        stateSince = Monotonic.nowMs()
        keyForgetting = nil
        cardRefreshAt = nil
        if case .recovering = state { cardRefreshAt = stateSince + Self.reasonDelayMs }
        switch state {
        case .failed, .ended:
            // Nothing is sent any more, and the cursor over a card is the arrow. An ended
            // session plays nothing, whatever its sound last said.
            model.clipboard.sessionEnded()
            model.input = nil
            micRequestGeneration &+= 1
            awaitingMicStart = false
            pendingVoiceCommand = false
            isHoldingMicChord = false
            stopInputMonitor()
            stopSound()
            model.audio = .unavailable
            model.mic = .unavailable
            model.micLevel = 0
            updateMicIndicator(isLive: false)
            shownNotice = nil
            withdrawToast()
            updateCursor()
        case .recovering:
            disarmLocalMic(updateUiToOff: false)
            if model.mic == .starting {
                let synced = session?.micState() ?? .off
                model.mic = synced == .starting ? .off : synced
            }
            updateMicIndicator(isLive: false)
        case .connecting, .presenting: break
        }
        // An application's window that ended, or never came, leaves an RDX window that says why.
        if isAppStream, !closing, !state.isRunning, !Self.isClosedByPerson(state) { leaveAppStream() }
        if case .presenting = state { pillMachine.presenting(isPresenting: true, nowMs: stateSince) }
        else { pillMachine.presenting(isPresenting: false, nowMs: stateSince) }
        anchorView.setShown(pillMachine.isAnchorShown() && !isAppStream)
        model.state = state
        updateSystemKeys()
        pollDisplays()
        pollAppWindow()
        refreshCard()
        scheduleClock()
        isRunningChanged?(state.isRunning)
        if case .presenting = state, !hasPresentedDesktop {
            hasPresentedDesktop = true
            // Only once the window is shown and the session presents, or the system refuses it.
            let opensAs = settings?.get().sessionWindow ?? .window
            if isVisible, FullScreenAtOpen.entersFullScreen(
                setting: opensAs, isAppStream: isAppStream, isFullScreen: styleMask.contains(.fullScreen)) {
                toggleFullScreen(nil)
            }
        }
        switch state {
        case .connecting, .presenting, .recovering: break
        case .failed:
            if closing { finish() }
            else if isHandForm, let word = StartFailure.setupWord(state, hasPresented: hasPresentedDesktop) {
                failSetup(word)
            }
        case .ended(let reason):
            if closing || reason == .closed { finish() }
        }
    }

    func received(_ stats: SessionStats) {
        model.stats = stats
        if command.printsStats { AppOutput.error(StatsLine.text(stats, displays: model.displayList)) }
        pollDisplays()
        pollAppWindow()
        if model.isShowingStatistics || statsHost.wantsShown {
            refreshChrome()
        }
    }

    func received(cursor event: CursorEvent) {
        cursors.apply(event)
        updateCursor()
    }

    func received(clipboard event: ClipboardEvent) {
        switch event {
        case .keysNotice(let notice):
            shownNotice = nil
            showToast(message: clipboardNotice(notice: notice), actions: [])
        default:
            model.clipboard.apply(event)
        }
    }

    func received(input state: InputState) {
        model.input = state
        updateSystemKeys()
        // The host has answered: what it offers is known.
        guard let session else { return }
        model.features = session.features()
        model.hostPlatform = session.hostPlatform()
        model.isThisDevice = session.isThisDevice()
        model.isSwapOffered = session.isModifierSwapOffered()
        // The host draws its cursor into the video until a shell that shows shapes says
        // otherwise. This one does, from here on: the cursor controller is already listening.
        if model.hasCursor { sendCursorMode(model.pointerMode) }
        startSoundIfSettled()
        micStateChanged()
        pollDisplays()
        pollAppWindow()
        updateCursor()
        refreshChrome()
    }

    /// The core said quality changed. It shows the core's status at this moment, not the event's: an event queued before a local
    /// change would put the older status back over the newer one.
    func qualityChanged() {
        guard let session else { return }
        model.quality = session.quality()
    }

    /// Reads the host's displays and what the core has to say of a switch. A sentence is told
    /// while the session presents (a state's own sentence is the card's) and shown as a toast
    /// once, whatever it is: the core's words, not the shell's.
    private func pollDisplays() {
        guard let session, state.isRunning else { return }
        let list = session.displays()
        if list != model.displayList {
            model.displayList = list
            refreshChrome()
            (NSApplication.shared.mainMenu as? AppMainMenu)?.displays?.refresh()
        }
        guard case .presenting = state else { return }
        guard let sentence = session.told() else {
            toldDisplaySentence = nil
            return
        }
        guard sentence != toldDisplaySentence else { return }
        toldDisplaySentence = sentence
        shownNotice = nil
        showToast(message: sentence, actions: [])
    }

    /// The core raised a notice, or took the one shown back.
    func received(notice: QualityNotice?) {
        guard let notice, let toast = model.noticeToast(for: notice) else {
            shownNotice = nil
            withdrawToast()
            return
        }
        shownNotice = notice
        showToast(message: toast.message, actions: toast.actions)
    }

    /// The core said the session's sound changed: it shows the core's state at this moment.
    func audioChanged() {
        guard let session, state.isRunning else { return }
        model.audio = session.audioState()
    }

    func received(path: PathInfo) {
        model.path = path
        refreshChrome()
    }

    func pictureChanged(width: UInt32, height: UInt32) {
        guard width > 0, height > 0 else { return }
        picture = NSSize(width: Double(width), height: Double(height))
        layoutPresenter()
        pollDisplays()
        // The first picture of an application's window may be what it waits for to show.
        if isAppStream { pollAppWindow() }
        scheduleClock()
    }

    private func sendCursorMode(_ mode: CursorMode) {
        // The core sends the host a MODE message only when the choice changes; this keeps even
        // the call to one per change, well below the 64 control signals a second a host takes.
        guard mode != sentCursorMode else { return }
        sentCursorMode = mode
        session?.cursorMode(mode: mode)
    }

    private func updateCursor() {
        let look = CursorLook.resolve(mode: model.pointerMode, hasCursorFeature: model.hasCursor,
                                      input: model.input, host: cursors.host)
        video.cursor = cursors.cursor(for: look)
    }

    // MARK: The card, the overlays and the clock

    private func refreshCard() {
        let name = shownName
        let elapsed = Monotonic.nowMs() - stateSince
        // A window the owner opened is shown the next attempt by the owner: it has no target
        // to start again, so it neither tries again nor clears a key to join again.
        let shown = keyForgetting.map { forgettingCardActions(forgetting: $0) } ?? cardActions(state: state)
        let actions = shown.filter { admitted == nil || ($0 != .tryAgain && $0 != .forgetHostKey) }
        let buttons = actions.enumerated().map { index, action in
            CardButton(id: index, title: cardButtonTitle(action: action)) { [weak self] in self?.perform(action) }
        }
        let title = cardTitle(state: state, deviceName: name)
        let sentence = cardSentence(state: state, elapsedMs: elapsed, mediaInsideTailscale: wasInside,
                                    reported: keyForgetting.map(Self.told) ?? session?.told(), displayTarget: name)
        model.card = (title == nil && sentence == nil && buttons.isEmpty)
            ? nil : CardContent(title: title, sentence: sentence, buttons: buttons)
        refreshChrome()
        // Cards are announced as they appear, and again when the sentence under one changes.
        let spoken = model.card == nil ? nil : [title, sentence].compactMap { $0 }.joined(separator: " ")
        if spoken != announcedCard {
            announcedCard = spoken
            if let spoken { announce(spoken, from: cardHost) }
        }
    }

    private func announce(_ text: String, from element: NSView) {
        guard !text.isEmpty else { return }
        NSAccessibility.post(element: element, notification: .announcementRequested, userInfo: [
            .announcement: text, .priority: NSAccessibilityPriorityLevel.high.rawValue,
        ])
    }

    /// Shows or hides what the model says is to be shown, and lays it out.
    private func refreshChrome() {
        let hasInteractiveCard = model.card.map { !$0.buttons.isEmpty } ?? false
        cardHost.takesKeyboard = hasInteractiveCard
        setHost(cardHost, shown: model.card != nil)
        if hasInteractiveCard && !state.isRunning {
            makeFirstResponder(cardHost)
        } else if !hasInteractiveCard, (firstResponder as? NSView)?.isDescendant(of: cardHost) == true {
            makeFirstResponder(video)
        }
        setHost(statsHost, shown: model.isShowingStatistics && model.stats != nil)
        setHost(toastHost, shown: model.toast != nil)
        layoutOverlays()
    }

    private func setHost(_ host: OverlayHost, shown: Bool) {
        host.setShown(shown)
    }

    func layoutOverlays() {
        let bounds = root.bounds
        guard bounds.width > 0, bounds.height > 0 else { return }
        let safeTop = root.safeAreaInsets.top
        // One application's window hangs its pill in the middle, under the tab.
        let fraction = isAppStream ? 0.5 : pillMachine.anchor()
        let anchor = ChromeLayout.anchorFrame(bounds: bounds, safeTop: safeTop, fraction: fraction)
        anchorView.frame = anchor
        pillMachine.anchorTop(top: Double(anchor.minY))
        let pill = ChromeLayout.pillFrame(bounds: bounds, anchor: anchor, fraction: fraction, size: pillHost.fittingSize)
        pillHost.frame = pill
        // The machine needs the rectangle valid before it can show the pill, and while hidden.
        pillMachine.pillBounds(left: pill.minX, top: pill.minY, width: pill.width, height: ChromeLayout.pillHeight)
        if !toastHost.isHidden {
            toastHost.frame = ChromeLayout.toastFrame(bounds: bounds, pill: pill, size: toastHost.fittingSize)
        }
        if !statsHost.isHidden {
            statsHost.frame = ChromeLayout.statsFrame(bounds: bounds, pill: pill, size: statsHost.fittingSize)
        }
        if !cardHost.isHidden {
            let card = cardHost.fittingSize
            cardHost.frame = NSRect(x: bounds.midX - card.width / 2, y: bounds.midY - card.height / 2,
                                    width: card.width, height: card.height)
        }
    }

    func pillShownChanged(_ isShown: Bool) {
        isPillWanted = isShown
        layoutOverlays()
        showPill()
        scheduleClock()
    }

    /// Shows the pill where its machine wants it. An application's window shows it only where
    /// the chord pinned it, so that its controls (the clipboard, quality, Disconnect) stay a
    /// chord away.
    private func showPill() {
        let isShown = isPillWanted && (!isAppStream || isPinnedByChord)
        pillHost.setShown(isShown)
        appTab?.tabView.label = pillTabLabel(isOpen: isPinnedByChord)
        // No notice shows while the pill does: the core holds it back from here.
        session?.toolbarShown(shown: isShown)
    }

    /// Schedules a single one-shot timer for the earliest pending UI deadline (pill show/hide,
    /// toast expiry, card reason delay, active display switch, or initial app-window wait).
    /// Cancels the timer when idle so the window wakes at 0 Hz with no background polling.
    private func scheduleClock() {
        guard !finished else {
            clock?.cancel()
            clock = nil
            scheduledDeadlineMs = nil
            return
        }
        let now = Monotonic.nowMs()
        let buttonHeld = NSEvent.pressedMouseButtons != 0
        var earliest: UInt64?
        func consider(_ deadline: UInt64) {
            earliest = earliest.map { min($0, deadline) } ?? deadline
        }
        if let pillAt = pillMachine.nextTickMs() { consider(pillAt) }
        if let toastAt = toastRules.nextDeadlineMs(
            now: now, pointerOver: model.isPointerOverToast, buttonHeld: buttonHeld
        ) {
            consider(toastAt)
        }
        if let cardAt = cardRefreshAt { consider(cardAt) }
        if let switchUntil = displaySwitchUntil {
            if now < switchUntil {
                consider(now + Self.displayPollMs)
            } else {
                displaySwitchUntil = nil
            }
        }
        if isAppStream, !hasShownAppWindow, state.isRunning {
            consider(now + Self.displayPollMs)
        }
        if model.openPopover == .microphone,
           (model.mic == .active || model.mic == .starting),
           state.isRunning {
            consider(now + Self.micMeterPollMs)
        }
        if earliest == scheduledDeadlineMs { return }
        scheduledDeadlineMs = earliest
        guard let earliest else {
            clock?.schedule(deadline: .distantFuture)
            return
        }
        let delayMs = earliest > now ? Int(min(earliest - now, UInt64(Int.max))) : 0
        if let timer = clock {
            timer.schedule(deadline: .now() + .milliseconds(delayMs), leeway: .milliseconds(5))
        } else {
            let timer = DispatchSource.makeTimerSource(queue: .main)
            timer.schedule(deadline: .now() + .milliseconds(delayMs), leeway: .milliseconds(5))
            timer.setEventHandler { [weak self] in
                MainActor.assumeIsolated { self?.tick() }
            }
            clock = timer
            timer.resume()
        }
    }

    /// Fires due one-shot UI deadlines (pill, toast, card, in-flight display switch, or initial
    /// app-window appearance) and schedules the next deadline, or goes idle at 0 Hz.
    private func tick() {
        scheduledDeadlineMs = nil
        let now = Monotonic.nowMs()
        pillMachine.tick(nowMs: now)
        updateSystemKeys()
        toastRules.update(now: now, pointerOver: model.isPointerOverToast, buttonHeld: NSEvent.pressedMouseButtons != 0)
        applyToast()
        if let switchUntil = displaySwitchUntil {
            pollDisplays()
            if now >= switchUntil { displaySwitchUntil = nil }
        }
        if isAppStream, !hasShownAppWindow {
            pollAppWindow()
        }
        if let due = cardRefreshAt, now >= due {
            cardRefreshAt = nil
            refreshCard()
        }
        if model.openPopover == .microphone,
           (model.mic == .active || model.mic == .starting),
           state.isRunning {
            model.micLevel = session?.micLevel() ?? 0
        }
        scheduleClock()
    }

    private func updateToastAndSchedule() {
        let now = Monotonic.nowMs()
        toastRules.update(now: now, pointerOver: model.isPointerOverToast, buttonHeld: NSEvent.pressedMouseButtons != 0)
        applyToast()
        scheduleClock()
    }

    // MARK: Pointer and keys, from the video view

    func point(_ point: NSPoint, clamp: Bool) -> (UInt16, UInt16)? {
        let rect = pictureRect
        guard rect.width > 0, rect.height > 0, point.x.isFinite, point.y.isFinite else { return nil }
        let x = point.x - rect.minX
        let y = point.y - rect.minY
        if !clamp && (x < 0 || y < 0 || x > rect.width || y > rect.height) { return nil }
        return (UInt16((min(1, max(0, x / rect.width)) * 65535).rounded()),
                UInt16((min(1, max(0, y / rect.height)) * 65535).rounded()))
    }

    func pointerMoved(to point: NSPoint?, buttonHeld: Bool) {
        let now = Monotonic.nowMs()
        PillPointer.report(to: pillMachine, at: point, width: video.bounds.width, buttonHeld: buttonHeld, now: now)
        if !buttonHeld {
            toastRules.update(now: now, pointerOver: model.isPointerOverToast, buttonHeld: false)
            applyToast()
        }
        scheduleClock()
    }

    /// Whether the pointer is over the pill, its anchor, the toast, the card or the statistics
    /// panel, which have it and not the remote computer.
    func isOverChrome(_ point: NSPoint) -> Bool {
        [pillHost, anchorView, toastHost, cardHost, statsHost].contains { !$0.isHidden && $0.frame.contains(point) }
    }

    func desktopClicked() {
        pillMachine.desktopClick(nowMs: Monotonic.nowMs())
        // One application's window takes down a pill that a click into it left behind.
        unpinAppPill()
        scheduleClock()
    }

    func menuCommandRan() {
        pillMachine.menuCommand(nowMs: Monotonic.nowMs())
        scheduleClock()
    }

    // MARK: The system's keys

    private var systemKeyInputs: SystemKeyInputs {
        SystemKeyInputs(isEnabled: model.isSystemShortcutsOn, isFullscreen: isInFullScreen, isKeyWindow: isKeyWindow,
                        isAppActive: NSApplication.shared.isActive, hasKeyboard: hasVideoKeyboard && !closing,
                        input: model.input, isSessionLive: state.isRunning && !finished)
    }

    /// Whether this window takes the system's keys for the remote computer right now. The main
    /// menu asks, to keep only the way out of full screen.
    var wantsSystemKeys: Bool { systemKeyInputs.wantsCapture }

    /// Takes the window server's hotkeys when every condition holds and gives them back the
    /// moment one stops. Called at each change, and by the clock as a backstop, so that they are
    /// never left off.
    func updateSystemKeys() {
        switch systemKeys.settle(systemKeyInputs) {
        case .capture: GlobalHotKeys.disable(for: self)
        case .release, nil: break
        }
        if !systemKeys.isCapturing { GlobalHotKeys.restore(for: self) }
    }

    func videoKeyboardChanged(_ isHeld: Bool) {
        hasVideoKeyboard = isHeld
        updateSystemKeys()
    }

    /// A typed key. Modifiers latched in the Send Keys menu go down with the first key after
    /// they were latched and up with that key.
    func key(code: UInt16, transition: KeyTransition) {
        guard let session else { return }
        if hasViewFocus, transition != .up {
            markLocalInput()
            let downs = latch.begin(code: code, isRepeat: transition == .repeat)
            if !downs.isEmpty {
                send(downs, borrowLease: false)
                model.latched = latch.modifiers
            }
        }
        session.platformKey(code: UInt32(code), transition: transition, altGraph: false)
        if transition == .up { send(latch.end(code: code), borrowLease: false) }
    }

    /// A modifier or Caps Lock, which never consumes a latch.
    func modifierKey(code: UInt16, transition: KeyTransition) {
        if hasViewFocus, transition == .down { markLocalInput() }
        session?.platformKey(code: UInt32(code), transition: transition, altGraph: false)
    }

    /// A pointer that only moves never pauses the agent: the owner reaches the pill's Resume
    /// and Stop by moving to it.
    func pointer(x: UInt16, y: UInt16) { session?.pointer(x: x, y: y) }
    func button(_ button: Button, down: Bool, x: UInt16, y: UInt16) {
        if down { markLocalInput() }
        session?.button(button: button, down: down, x: x, y: y)
        if !down { updateToastAndSchedule() }
    }
    func wheel(x: UInt16, y: UInt16, dx: Int16, dy: Int16) {
        markLocalInput()
        session?.wheel(x: x, y: y, dx: dx, dy: dy)
    }

    /// Whether the view holds the keyboard. Taking it needs the window to be key; the caller
    /// knows that the view has it, which AppKit has not yet recorded while the view is still
    /// becoming the first responder. While an agent acts the session keeps its input whatever
    /// the view holds (`agentChanged`).
    func focus(_ held: Bool) {
        if held && !isKeyWindow { return }
        if held { isReleasedByChord = false }
        hasViewFocus = held
        if !held { latch.cancelServing() }
        session?.focus(held: held || model.agent == .controlling)
    }

    // MARK: The headed agent

    /// The owner typed, clicked or scrolled in the window themselves: the agent that drives it
    /// is paused until they press Resume. A window no agent drives is not marked.
    private func markLocalInput() {
        #if RDX_APP_AGENT
        guard let admitted, let agents = agentSessions else { return }
        agents.markLocalInput(window: admitted.window)
        #endif
    }

    /// Offers the window's presenter to the agent once the window took its session, and shows
    /// the agent that drove the window's earlier attempt, which goes on with this one.
    private func offerToAgent() {
        #if RDX_APP_AGENT
        guard let admitted, let agents = agentSessions,
              let presenter = rdx_presenter_sink_presenter(sink) else { return }
        let shell = agentShell ?? AgentShell(presenter: presenter)
        shell.window = self
        agentShell = shell
        agents.agentWindow(window: admitted.window, shell: shell)
        agentChanged()
        #endif
    }

    /// The window's agent attached, was paused or resumed, or let go: the pill shows it, and the
    /// session's input follows it.
    ///
    /// An agent that acts drives a window that need not be in front: the session holds its
    /// input for the agent, as a window the owner typed in would, and nothing raises, activates
    /// or makes the window key. The owner's own keys and the system's shortcuts stay with
    /// whatever they are using. Once the agent stops acting, the session holds input only where
    /// the view itself does.
    func agentChanged() {
        #if RDX_APP_AGENT
        guard let admitted, let agents = agentSessions, !finished else { return }
        model.agent = agents.agent(window: admitted.window)
        let isViewHeld = isKeyWindow && firstResponder === video && !isReleasedByChord && !closing
        hasViewFocus = isViewHeld
        session?.focus(held: isViewHeld || model.agent == .controlling)
        refreshChrome()
        #endif
    }

    /// A click, or Tab, takes input back after the release chord, which leaves it released
    /// until the shell says the view holds it again.
    func takeInput() {
        if model.input == .released || isReleasedByChord { focus(true) }
    }

    func releaseChordTyped() {
        isReleasedByChord = true
        hasViewFocus = false
        latch.cancelServing()
    }

    /// Control+Option+Command+T: pins the pill and moves the keyboard into it, or unpins it
    /// and moves the keyboard back.
    func togglePillChord() {
        // Control, Option and Command went down on the remote computer with the chord: put
        // them up before the keyboard leaves.
        video.releaseHeldKeys()
        // A pill that Escape left pinned is entered again; the chord unpins it from inside.
        if isPinnedByChord && !isKeyboardInPill {
            enterPill()
            return
        }
        isPinnedByChord.toggle()
        pillMachine.toggle(nowMs: Monotonic.nowMs())
        // An application's window hides the pill as it is unpinned, whatever its machine says.
        if isAppStream { showPill() }
        if isPinnedByChord { enterPill() } else { leavePill() }
        scheduleClock()
    }

    /// The pill takes the keyboard only here, by the chord: a click on it, or a popover's
    /// window becoming key, must not make it first responder and drop the video's lease.
    private func enterPill() {
        pillHost.takesKeyboard = true
        model.focusRequest += 1
        makeFirstResponder(pillHost)
    }

    private func leavePill() {
        makeFirstResponder(video)
        pillHost.takesKeyboard = false
    }

    private var isKeyboardInPill: Bool {
        (firstResponder as? NSView)?.isDescendant(of: pillHost) ?? false
    }

    /// The pill chord (`ShortcutKeys + T`) and microphone chord (`ShortcutKeys + M`) are the
    /// window's, whichever view has the keyboard. Neither repeats and neither leaks a key-up to
    /// the remote computer, as its key-down never reached it.
    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard event.type == .keyDown else { return super.performKeyEquivalent(with: event) }
        if KeyRules.isPillChord(keyCode: event.keyCode, flags: event.modifierFlags, keys: model.shortcutKeys) {
            if !event.isARepeat { togglePillChord() }
            return true
        }
        if KeyRules.isMicChord(keyCode: event.keyCode, flags: event.modifierFlags, keys: model.shortcutKeys) {
            if !event.isARepeat { micChordPressed() }
            return true
        }
        return super.performKeyEquivalent(with: event)
    }

    /// `ShortcutKeys + M` pressed: toggles microphone in Continuous mode, or holds it live in
    /// Hold-to-Talk mode. Releases locally held modifiers first so nothing sticks on the host.
    func micChordPressed() {
        video.releaseHeldKeys()
        guard state.isPresenting, model.hasMicrophone, MicPopover.canToggle(state: model.mic) else { return }
        if model.micMode == .holdToTalk {
            isHoldingMicChord = true
            setMicEnabled(true)
        } else {
            let isOn = model.mic == .starting || model.mic == .active
            setMicEnabled(!isOn)
        }
    }

    /// Key-up or modifier release for Hold-to-Talk microphone chord.
    func micChordReleased() {
        guard isHoldingMicChord else { return }
        isHoldingMicChord = false
        setMicEnabled(false)
    }

    /// Escape in the pill. One application's window takes the pill down with the keyboard.
    func returnToDesktop() {
        leavePill()
        unpinAppPill()
    }

    /// One application's window keeps no pill pinned behind the person: Escape, a click into
    /// the application and the tab take it down.
    private func unpinAppPill() {
        guard isAppStream, isPinnedByChord else { return }
        isPinnedByChord = false
        pillMachine.toggle(nowMs: Monotonic.nowMs())
        showPill()
        leavePill()
        scheduleClock()
    }

    /// The tab was pressed: the pill shows, pinned and with the keyboard in it, as the chord
    /// does, or goes again. The window becomes key first if another one was.
    private func appTabPressed() {
        guard isAppStream, !closing, !finished else { return }
        if isPinnedByChord {
            unpinAppPill()
            return
        }
        if !isKeyWindow {
            NSApplication.shared.activate(ignoringOtherApps: true)
            makeKeyAndOrderFront(nil)
        }
        togglePillChord()
    }

    // MARK: Actions of the chrome

    private func perform(_ action: CardAction) {
        switch action {
        case .cancel, .close: requestClose()
        case .tryAgain: restart()
        case .forgetHostKey: forgetHostKey()
        }
    }

    /// Clears the saved key that refused the session's host, off the main thread: the call may
    /// wait while another change of the file ends. The card then says what came of it and
    /// offers Try Again, or the button again. A press while one runs starts no second.
    private func forgetHostKey() {
        guard let session, !isForgettingKey else { return }
        isForgettingKey = true
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let forgetting = session.forgetHostKey()
            DispatchQueue.main.async {
                guard let self else { return }
                self.isForgettingKey = false
                // A session started since has a card of its own.
                guard self.session === session else { return }
                self.keyForgetting = forgetting
                self.refreshCard()
            }
        }
    }

    private static func told(_ forgetting: HostKeyForgetting) -> String {
        switch forgetting {
        case .cleared(let told), .notCleared(let told): return told
        }
    }

    func setSwap(_ isOn: Bool) {
        model.isSwapOn = isOn
        session?.setModifierSwap(isOn: isOn)
        persist(.modifierSwap(isOn))
    }

    func setPointerMode(_ mode: CursorMode) {
        model.pointerMode = mode
        sendCursorMode(mode)
        updateCursor()
        persist(.cursorMode(mode))
    }

    func setMediaInsideTailscale(_ isOn: Bool) {
        // For the next connection: the session in hand keeps the route it was started with.
        model.isMediaInsideTailscale = isOn
        persist(.mediaInsideTailscale(isOn))
    }

    func setStatistics(_ isOn: Bool) {
        model.isShowingStatistics = isOn
        refreshChrome()
        persist(.showStatistics(isOn))
    }

    func sendKeys(_ item: SendKeysItem) {
        markLocalInput()
        send(SendKeys.events(for: item.chord), borrowLease: true)
    }

    /// Keys named by what the host sees: the modifier swap does not apply to them.
    ///
    /// A popover's window may be key while `sendKeys` runs, and then the view has given its lease
    /// up. Explicit Send Keys chords borrow the lease for the chord alone and give it back at
    /// once; latched modifiers during typed keys never toggle focus so focus stays active across
    /// the modifier-down and subsequent key press.
    private func send(_ events: [KeyEvent], borrowLease: Bool) {
        guard let session, !events.isEmpty else { return }
        let borrowsLease = borrowLease && !hasViewFocus && model.agent != .controlling
        if borrowsLease { session.focus(held: true) }
        let bypassesSwap = model.isSwapOffered && model.isSwapOn
        if bypassesSwap { session.setModifierSwap(isOn: false) }
        for event in events { session.key(usage: event.usage, transition: event.transition) }
        if bypassesSwap { session.setModifierSwap(isOn: true) }
        if borrowsLease { session.focus(held: false) }
    }

    func setLatched(_ modifier: LatchedModifier, _ isOn: Bool) {
        if isOn { latch.modifiers.insert(modifier) } else { latch.modifiers.remove(modifier) }
        model.latched = latch.modifiers
    }

    /// The session follows the switch at once, and the choice holds for the next sessions.
    func setClipboardSync(_ isOn: Bool) {
        model.isClipboardSyncOn = isOn
        session?.setClipboardSync(sync: isOn)
        refreshChrome()
        persist(.clipboardSync(isOn))
    }

    func clipboardCancel() { session?.clipboardCancel() }
    func clipboardAllowAccess() { session?.clipboardRequestAccess() }

    func copyDiagnostics() {
        guard let text = session?.diagnostics(), !text.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        model.didCopyDiagnostics = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in
            self?.model.didCopyDiagnostics = false
        }
    }

    func toggleFullscreen() {
        if !isAppStream { toggleFullScreen(nil) }
    }

    func disconnect() { requestClose() }

    func popoverChanged(_ popover: PillPopover?) {
        pillMachine.interactionOpen(isOpen: popover != nil, nowMs: Monotonic.nowMs())
        // The core shows no notice while the quality panel is open, and withdraws one shown.
        session?.qualityPanel(open: popover == .quality)
        if popover == .microphone {
            refreshMicDevices()
            model.micLevel = session?.micLevel() ?? 0
        }
        scheduleClock()
    }

    /// Asks the core for `settings` and shows the status it holds right after, so that a
    /// slider under the pointer follows the pointer. A refusal (the session is over) leaves
    /// the controls showing what the core has.
    func setQuality(_ settings: QualitySettings) {
        guard let session else { return }
        do {
            try session.setQuality(settings: settings)
            hasChosenQuality = true
        } catch {
            // The ranges are the controls' own, so a refusal is a session that ended meanwhile.
        }
        model.quality = session.quality()
    }

    /// The agent's control in the pill: Resume once the owner's own input paused the agent,
    /// Stop while it acts, which lets the agent go of the window.
    func agentControl() {
        #if RDX_APP_AGENT
        guard let admitted, let agents = agentSessions else { return }
        switch model.agent {
        case .paused: agents.resumeAgent(window: admitted.window)
        case .controlling: agents.stopAgent(window: admitted.window)
        case nil: break
        }
        #endif
    }

    /// Asks the core to show display `id`. A refusal means the list changed under the choice
    /// or the session is over; it is shown as the core's sentence, and the poll right after
    /// shows the list the core holds.
    func selectDisplay(id: UInt8) {
        guard let session else { return }
        performDisplaySelection(
            id: id,
            displays: { session.displays() },
            select: { try session.selectDisplay(id: $0) }
        )
        pollDisplays()
        refreshChrome()
        scheduleClock()
    }

    func performDisplaySelection(
        id: UInt8,
        displays: () -> DisplayList,
        select: (UInt8) throws -> Void
    ) {
        let beforeCurrent = displays().current
        var didSwitch = false
        do {
            try select(id)
            let after = displays()
            didSwitch = after.switching || after.current != beforeCurrent
        } catch DisplayError.HostUnsupported {
            shownNotice = nil
            showToast(message: Words.display.unsupported, actions: [])
        } catch {
            // Not presenting: the card says so. A display the host lists no more or will not
            // show leaves the core's sentence, which the next lines read.
            toldDisplaySentence = nil
        }
        if didSwitch {
            // Core synchronously clears `mic.wanted = false` when a switch starts (`Ok(true)`);
            // disarm local VPIO and cancel any in-flight start/TCC request so UI never wedges.
            // Targeting the already-current display returns `Ok(false)` without changing core
            // mic state, so local VPIO and UI must stay intact.
            disarmLocalMic(updateUiToOff: true)
            displaySwitchUntil = Monotonic.nowMs() + 2500
        }
    }

    func setMuted(_ isMuted: Bool) {
        model.isMuted = isMuted
        session?.setMuted(muted: isMuted)
    }

    func setVolume(_ volume: Double) {
        let gain = min(1, max(0, volume))
        model.volume = gain
        session?.setVolume(volume: Float(gain))
    }

    func setMicEnabled(_ isEnabled: Bool) {
        guard isEnabled else {
            session?.setMicEnabled(enabled: false)
            disarmLocalMic(updateUiToOff: true)
            refreshChrome()
            scheduleClock()
            return
        }
        micRequestGeneration &+= 1
        guard let session, model.hasMicrophone, state.isPresenting, !closing, !finished else { return }
        let generation = micRequestGeneration
        // Request microphone TCC permission ONLY when the user explicitly activates the mic.
        MicPermission.requestIfNeeded { [weak self] granted in
            guard let self,
                  self.micRequestGeneration == generation,
                  self.session === session,
                  self.state.isPresenting, !self.closing, !self.finished else { return }
            guard granted else {
                self.failLocalMic(session, error: .permissionDenied)
                return
            }
            let requestedUID = self.model.selectedMicDeviceID
            self.refreshMicDevices()
            guard let deviceID = AudioInputDevices.resolve(uid: requestedUID, in: self.model.micDevices) else {
                self.model.selectedMicDeviceID = nil
                self.failLocalMic(session, error: .noInputDevice)
                return
            }
            guard self.startMicCapture(for: session, deviceID: deviceID) else {
                self.failLocalMic(session, error: .noInputDevice)
                return
            }
            self.awaitingMicStart = true
            session.setMicSoftwareAec(enabled: false)
            session.setMicAecActive(active: true)
            session.setMicEnabled(enabled: true)
            if self.model.mic != .active {
                self.model.mic = .starting
            }
            self.refreshChrome()
            self.scheduleClock()
        }
    }

    func setMicMode(_ mode: MicMode) {
        model.micMode = mode
        session?.setMicMode(mode: mode)
        if mode != .holdToTalk { isHoldingMicChord = false }
    }

    func selectMicDevice(_ uid: String?) {
        guard model.selectedMicDeviceID != uid else { return }
        model.selectedMicDeviceID = uid
        guard let session, sound?.isDuplexActive == true else { return }
        guard let deviceID = AudioInputDevices.resolve(uid: uid),
              startMicCapture(for: session, deviceID: deviceID) else {
            stopMicCapture()
            failLocalMic(session, error: .noInputDevice)
            return
        }
    }

    func setMicNoiseSuppression(_ isEnabled: Bool) {
        model.isMicNoiseSuppressionOn = isEnabled
        session?.setMicNoiseSuppression(enabled: isEnabled)
        persist(.micNoiseSuppression(isEnabled))
    }

    func triggerSkydiveVoiceCommand() {
        guard state.isPresenting, model.hostPlatform == .macos, model.hasMicrophone,
              MicPopover.canToggle(state: model.mic) else { return }
        if let chord = SendKeys.voiceCommandChord(for: model.mic) {
            pendingVoiceCommand = false
            sendKeys(chord)
        } else {
            pendingVoiceCommand = true
            setMicEnabled(true)
        }
    }

    func dismissNotice(_ scope: NoticeScope) {
        shownNotice = nil
        session?.dismissNotice(scope: scope)
        withdrawToast()
    }

    /// Settings are saved off the thread that draws, one change after another, each read
    /// fresh from the file by the writer: a choice saved since the window opened, such as the
    /// clipboard keys' prompt, is never written back as the window loaded it.
    private func persist(_ change: SettingsChange) {
        writer?.save(change) { [weak self] saved in
            DispatchQueue.main.async { self?.model.isSettingsUnsaved = saved == nil }
        }
    }

    // MARK: Sound

    /// Opens the session's output once the host settled `audio`, and tells the core where it
    /// stands: started, or failed when there is no port or the unit could not start.
    private func startSoundIfSettled() {
        guard let session, model.hasSound, !hasStartedSound, !closing, !finished else { return }
        hasStartedSound = true
        let wasMicOnly = sound != nil && !(sound?.hasPlaybackPort ?? false)
        if wasMicOnly {
            sound?.stop()
            sound = nil
        }
        let port = session.audioPort()
        let output = port == 0 ? nil : SoundOutput(port: port) { [weak self] hasOutput in
            self?.soundDeviceChanged(hasOutput: hasOutput)
        }
        sound = output
        session.audioOutput(state: output == nil ? .failed : .started)
        audioChanged()
        if wasMicOnly, model.mic == .active || model.mic == .starting || awaitingMicStart {
            reattachMicCapture(for: session)
        }
    }

    /// The default output device changed. The unit follows it by itself; the core is told
    /// that its output stopped and, where there is a new device, started again, so that it
    /// starts its buffer over for the new device.
    private func soundDeviceChanged(hasOutput: Bool) {
        guard let session, sound != nil else { return }
        session.audioOutput(state: .stopped)
        if hasOutput {
            // Re-bind Bus 0 to the new system default output when duplex VPIO holds an explicit
            // input device (e.g. user switched headphones while capturing from a USB mic).
            if sound?.isDuplexActive == true, model.selectedMicDeviceID != nil {
                reattachMicCapture(for: session)
            }
            if sound?.isPlaybackRunning == true {
                session.audioOutput(state: .started)
            } else if sound?.hasPlaybackPort == true {
                handlePlaybackRestartFailure(for: session)
            }
        }
        audioChanged()
    }

    private func handlePlaybackRestartFailure(for session: ViewerSession) {
        guard let output = sound, output.hasPlaybackPort, !output.isPlaybackRunning else { return }
        if output.canRecoverPlayback {
            session.audioOutput(state: .stopped)
        } else {
            sound = nil
            output.stop()
            session.audioOutput(state: .failed)
        }
        audioChanged()
    }

    /// Stops and disposes of the output unit, then gives its port back, while the window still
    /// holds the session (`SoundOutput`), and tells the core.
    private func stopSound() {
        guard let output = sound else { return }
        sound = nil
        output.stop()
        session?.audioOutput(state: .stopped)
    }

    // MARK: Microphone

    func micStateChanged(eventState: MicUiState? = nil) {
        guard let session, state.isRunning else { return }
        let next = session.micState()
        model.micMode = session.micMode()
        model.isMicNoiseSuppressionOn = session.isMicNoiseSuppressionEnabled()
        if awaitingMicStart {
            if MicPopover.settlesStart(current: next, eventState: eventState) {
                awaitingMicStart = false
            } else {
                // The Rust session thread has not yet published `.starting` after `setMicEnabled(true)`.
                // Keep duplex capture running instead of reacting to the pre-enable idle state.
                refreshChrome()
                scheduleClock()
                return
            }
        }
        model.mic = next
        let isLive = isMicReadyForVoiceCommand(state: next)
        updateMicIndicator(isLive: isLive)
        if model.hasMicrophone {
            ensureInputMonitor()
        }
        if !isLive && next != .starting {
            model.micLevel = 0
            pendingVoiceCommand = false
            if sound?.isDuplexActive == true {
                stopMicCapture()
            }
        } else if isLive, pendingVoiceCommand {
            pendingVoiceCommand = false
            if let chord = SendKeys.voiceCommandChord(for: next) {
                sendKeys(chord)
            }
        }
        refreshChrome()
        scheduleClock()
    }

    private func disarmLocalMic(updateUiToOff: Bool) {
        micRequestGeneration &+= 1
        awaitingMicStart = false
        pendingVoiceCommand = false
        isHoldingMicChord = false
        stopMicCapture()
        model.micLevel = 0
        if updateUiToOff, model.mic == .starting || model.mic == .active {
            model.mic = .off
            updateMicIndicator(isLive: false)
        }
    }

    private func failLocalMic(_ session: ViewerSession, error: MicInputError) {
        awaitingMicStart = false
        pendingVoiceCommand = false
        session.setMicInputError(error: error)
        model.mic = error == .permissionDenied ? .permissionDenied : .noInputDevice
        model.micLevel = 0
        updateMicIndicator(isLive: false)
        refreshChrome()
        scheduleClock()
    }

    private func interruptSelectedMicLost(_ session: ViewerSession) {
        model.selectedMicDeviceID = nil
        disarmLocalMic(updateUiToOff: false)
        session.micInterrupted()
        model.mic = .turnedOffInterrupted
        updateMicIndicator(isLive: false)
        refreshChrome()
        scheduleClock()
    }

    private func reattachMicCapture(for session: ViewerSession) {
        guard let deviceID = AudioInputDevices.resolve(uid: model.selectedMicDeviceID) else {
            // Never fall back to built-in Mac mic (deviceID 0) when an explicit mic disappeared.
            interruptSelectedMicLost(session)
            return
        }
        if !startMicCapture(for: session, deviceID: deviceID) {
            stopMicCapture()
            failLocalMic(session, error: .noInputDevice)
        }
    }

    private func updateMicIndicator(isLive: Bool) {
        pillMachine.setMicActive(active: isLive)
        let indicator = pillMachine.micActiveIndicator()
        model.isMicActiveIndicatorShown = indicator
        anchorView.setMicActive(indicator)
        appTab?.tabView.isMicActive = indicator
    }

    private func startMicCapture(for session: ViewerSession, deviceID: UInt32) -> Bool {
        let micPort = session.micPortHandle()
        guard micPort != 0 else { return false }
        let onInputChange: @MainActor (MicHardwareChange) -> Void = { [weak self] change in
            self?.handleMicHardwareChange(change)
        }
        if let sound {
            let started = sound.enableMicrophone(micPort: micPort, inputDeviceID: deviceID, inputChanged: onInputChange)
            if !started {
                handlePlaybackRestartFailure(for: session)
            }
            return started
        }
        guard let created = SoundOutput(micPort: micPort, inputDeviceID: deviceID, inputChanged: onInputChange) else {
            return false
        }
        sound = created
        return true
    }

    private func stopMicCapture() {
        guard let output = sound else { return }
        if output.hasPlaybackPort {
            if !output.disableMicrophone(), let session {
                handlePlaybackRestartFailure(for: session)
            }
        } else {
            sound = nil
            output.stop()
        }
    }

    private func handleMicHardwareChange(_ change: MicHardwareChange) {
        refreshMicDevices()
        guard let session, sound?.isDuplexActive == true else { return }
        if change.selectedLost {
            interruptSelectedMicLost(session)
            return
        }
        if !change.hasInput {
            stopMicCapture()
            failLocalMic(session, error: .noInputDevice)
            return
        }
        if change.defaultChanged, model.selectedMicDeviceID == nil {
            if !startMicCapture(for: session, deviceID: 0) {
                stopMicCapture()
                failLocalMic(session, error: .noInputDevice)
            }
        }
    }

    private func ensureInputMonitor() {
        guard inputMonitor == nil else { return }
        refreshMicDevices()
        inputMonitor = AudioInputMonitor { [weak self] in
            self?.refreshMicDevices()
        }
    }

    private func stopInputMonitor() {
        inputMonitor?.stop()
        inputMonitor = nil
    }

    private func refreshMicDevices() {
        let available = AudioInputDevices.available()
        model.micDevices = available
        if let selected = model.selectedMicDeviceID, !available.contains(where: { $0.id == selected }) {
            if let session, sound?.isDuplexActive == true || awaitingMicStart {
                interruptSelectedMicLost(session)
            } else {
                model.selectedMicDeviceID = nil
            }
        }
    }

    // MARK: The toast

    /// The poor-connection toast for a notice the core raised. A newer one replaces the shown
    /// one.
    func showToast(message: String, actions: [ToastAction]) {
        let id = (toastContent?.id ?? 0) + 1
        toastContent = ToastContent(id: id, message: message, actions: actions)
        toastRules.show(id)
        updateToastAndSchedule()
    }

    func withdrawToast() {
        toastRules.withdraw()
        applyToast()
        scheduleClock()
    }

    /// The toast's close button: the notice's reason is silenced for the session.
    func dismissToast() {
        if shownNotice != nil {
            dismissNotice(.session)
        } else {
            withdrawToast()
        }
    }

    private func applyToast() {
        let visibleID = toastRules.visible
        let content = visibleID == toastContent?.id ? toastContent : nil
        guard model.toast?.id != content?.id else { return }
        model.toast = content
        // A toast that goes under the pointer sends no "left" with it.
        if content == nil { model.isPointerOverToast = false }
        if let content, announcedToast != content.id {
            announcedToast = content.id
            announce(content.message, from: toastHost)
        }
        refreshChrome()
    }

    // MARK: The picture

    private var pictureRect: NSRect {
        let bounds = video.bounds
        // An application's window fills its window, which has its shape but for a resize the
        // host has not made yet: the picture is stretched for that moment, never letterboxed.
        // A picture only a pixel or two off the view is drawn unscaled instead.
        if isAppStream {
            return AppStreamFit.pictureRect(bounds: bounds.size, picture: picture, scale: backingScaleFactor)
        }
        guard let picture, picture.width > 0, picture.height > 0 else { return bounds }
        let scale = min(bounds.width / picture.width, bounds.height / picture.height)
        let size = NSSize(width: picture.width * scale, height: picture.height * scale)
        return NSRect(x: (bounds.width - size.width) / 2, y: (bounds.height - size.height) / 2,
                      width: size.width, height: size.height)
    }

    private func layoutPresenter() {
        guard let presenter = rdx_presenter_sink_presenter(sink) else { return }
        let rect = pictureRect
        guard rect.width > 0, rect.height > 0 else { return }
        var layout = rdx_presenter_layout()
        layout.struct_size = UInt32(MemoryLayout<rdx_presenter_layout>.size)
        layout.visible = 1
        layout.x = rect.minX
        layout.y = rect.minY
        layout.width = rect.width
        layout.height = rect.height
        layout.zoom = 1
        _ = rdx_presenter_set_layout(presenter, &layout)
    }

    func resized() {
        layoutPresenter()
        let scale = backingScaleFactor
        let width = (video.bounds.width * scale).rounded()
        let height = (video.bounds.height * scale).rounded()
        guard (1...16384).contains(width), (1...16384).contains(height) else { return }
        session?.viewport(width: UInt16(width), height: UInt16(height))
    }

    /// Window > Fit to Remote Screen: the content shows the picture pixel for pixel, as far as
    /// the screen allows.
    @objc func fitToRemoteScreen(_ sender: Any?) {
        guard let picture, let screen, !styleMask.contains(.fullScreen), !isAppStream else { return }
        let chrome = NSSize(width: frame.width - contentLayoutRect.width, height: frame.height - contentLayoutRect.height)
        let available = NSSize(width: screen.visibleFrame.width - chrome.width,
                               height: screen.visibleFrame.height - chrome.height)
        setContentSize(FitRule.contentSize(picture: picture, scale: backingScaleFactor, available: available))
        menuCommandRan()
    }

    /// The keys Window > Send Keys offers: those of the host's platform, once the host has said
    /// which it is.
    var sendKeysItems: [SendKeysItem] { SendKeys.items(for: model.hostPlatform) }

    /// The Send Keys menu item itself, which has a submenu and no work of its own; it is here
    /// so that the window decides whether the menu is available.
    @objc func sendKeysMenu(_ sender: Any?) {}

    @objc func sendKeysFromMenu(_ sender: NSMenuItem) {
        guard let item = sender.representedObject as? SendKeysItem else { return }
        sendKeys(item)
        menuCommandRan()
    }

    /// The Display menu's items. A choice carries its place in the host's list; the list is read
    /// when it runs, not when the item was made.
    @objc func selectDisplayFromMenu(_ sender: NSMenuItem) {
        model.run(.choose(position: sender.tag))
        menuCommandRan()
    }

    @objc func nextDisplayFromMenu(_ sender: NSMenuItem) {
        model.run(.next)
        menuCommandRan()
    }

    @objc func previousDisplayFromMenu(_ sender: NSMenuItem) {
        model.run(.previous)
        menuCommandRan()
    }

    /// The window hands the next attempt of the same request to its core, where the owner
    /// admitted a new session after the one this window showed was lost.
    func showNextAttempt() {
        restart()
    }

    override func validateMenuItem(_ item: NSMenuItem) -> Bool {
        if item.action == #selector(fitToRemoteScreen(_:)) {
            return picture != nil && !styleMask.contains(.fullScreen) && !isAppStream
        }
        if item.action == #selector(NSWindow.toggleFullScreen(_:)) {
            // An application's window does not go full screen in this version.
            if isAppStream { return false }
            // The one menu item serves every window: the key window words it.
            item.title = styleMask.contains(.fullScreen) ? Words.all.menuExitFullScreen : Words.all.menuEnterFullScreen
        }
        if item.action == #selector(sendKeysMenu(_:)) || item.action == #selector(sendKeysFromMenu(_:)) {
            return session != nil && !closing && !sendKeysItems.isEmpty
        }
        if let command = displayCommand(of: item) {
            if case .choose(let position) = command {
                item.state = DisplayChoices.isCurrent(position: position, in: model.displayList) ? .on : .off
            }
            return session != nil && !closing && DisplayChoices.target(of: command, in: model.shownDisplays) != nil
        }
        return super.validateMenuItem(item)
    }

    private func displayCommand(of item: NSMenuItem) -> DisplayCommand? {
        if item.action == #selector(selectDisplayFromMenu(_:)) { return .choose(position: item.tag) }
        if item.action == #selector(nextDisplayFromMenu(_:)) { return .next }
        if item.action == #selector(previousDisplayFromMenu(_:)) { return .previous }
        return nil
    }

    // MARK: One application's window

    /// The window shows an application's window: none of RDX's chrome, and no full screen.
    private func enterAppStream() {
        model.isAppStream = true
        collectionBehavior = [.fullScreenNone]
        contentMinSize = AppStreamFit.minimumContent
        anchorView.setShown(false)
        showPill()
        layoutOverlays()
        scheduleClock()
    }

    /// The application's window ended, or never came: the window is RDX's again, where the card
    /// says why, and it shows if it was still hidden.
    private func leaveAppStream() {
        isAppStream = false
        model.isAppStream = false
        removeAppTab()
        isRoutingPress = false
        if hasShownAppWindow {
            AppStreamLook.remove(from: self)
            hasShownAppWindow = false
        }
        title = standardTitle
        contentMinSize = FitRule.minimum
        collectionBehavior = [.fullScreenPrimary]
        anchorView.setShown(pillMachine.isAnchorShown())
        showPill()
        layoutPresenter()
        layoutOverlays()
        if !isVisible { makeKeyAndOrderFront(nil) }
    }

    private static func isClosedByPerson(_ state: SessionState) -> Bool {
        guard case .ended(let reason) = state else { return false }
        return reason == .closed
    }

    /// Reads the application's window and follows it: its title, its size, and its first
    /// showing once the host shows it and a picture of it is here.
    private func pollAppWindow() {
        guard isAppStream, let session, state.isRunning, let window = session.appWindow(),
              case .shown = window.phase else { return }
        let host = AppPoints(width: window.widthPt, height: window.heightPt)
        appHost = host
        appTitleBarPt = window.titleBarPt
        let shownTitle = window.title.isEmpty ? standardTitle : window.title
        if title != shownTitle { title = shownTitle }
        guard hasShownAppWindow else {
            if picture != nil { showAppWindow(host: host) }
            return
        }
        if let size = appSizing.target(host: host, current: contentRect(forFrameRect: frame).size,
                                       available: appAvailableContent, isLiveResizing: inLiveResize,
                                       now: Monotonic.nowMs()) {
            applyAppSize(size)
        }
    }

    /// The first showing: the window takes its look and the host window's size, centred. It is
    /// marked shown only after both, so that neither resize is asked of the host.
    private func showAppWindow(host: AppPoints) {
        AppStreamLook.apply(to: self)
        if let size = appSizing.target(host: host, current: contentRect(forFrameRect: frame).size,
                                       available: appAvailableContent, isLiveResizing: false,
                                       now: Monotonic.nowMs()) {
            applyAppSize(size)
        }
        center()
        hasShownAppWindow = true
        layoutOverlays()
        makeKeyAndOrderFront(nil)
        followAppTab()
        if isKeyWindow { session?.appWindowFocusChanged(isFocused: true) }
    }

    /// The tab stands on the window's top edge while it shows the application's window, as a
    /// child window that moves with it and is hidden with it.
    private func followAppTab() {
        guard isAppStream, hasShownAppWindow, isVisible, let visible = (screen ?? NSScreen.main)?.visibleFrame else {
            return
        }
        let tab = appTab ?? makeAppTab()
        tab.stand(at: AppStreamTabPlace.place(window: frame, visible: visible))
        tab.tabView.label = pillTabLabel(isOpen: isPinnedByChord)
        if tab.parent == nil { addChildWindow(tab, ordered: .above) }
    }

    private func makeAppTab() -> AppStreamTabPanel {
        let tab = AppStreamTabPanel()
        tab.tabView.isMicActive = pillMachine.micActiveIndicator()
        tab.tabView.onPress = { [weak self] in self?.appTabPressed() }
        appTab = tab
        return tab
    }

    private func removeAppTab() {
        guard let tab = appTab else { return }
        appTab = nil
        removeChildWindow(tab)
        tab.orderOut(nil)
    }

    /// Takes `size` for the content, the window's top left staying where it is, as a window
    /// that resizes itself does.
    private func applyAppSize(_ size: NSSize) {
        var target = frameRect(forContentRect: NSRect(origin: .zero, size: size))
        target.origin = NSPoint(x: frame.minX, y: frame.maxY - target.height)
        if let screen = screen ?? NSScreen.main { target = constrainFrameRect(target, to: screen) }
        setFrame(target, display: true)
    }

    /// The most content the window's screen holds.
    private var appAvailableContent: NSSize {
        guard let visible = (screen ?? NSScreen.main)?.visibleFrame.size else { return .zero }
        let content = contentRect(forFrameRect: frame).size
        return NSSize(width: visible.width - (frame.width - content.width),
                      height: visible.height - (frame.height - content.height))
    }

    /// The window was resized by anything but the host's size: the host is asked for it.
    private func askForAppSize() {
        guard isAppStream, hasShownAppWindow, let session,
              let size = appSizing.resized(content: contentRect(forFrameRect: frame).size, now: Monotonic.nowMs())
        else { return }
        do {
            try session.requestAppWindowSize(widthPt: size.width, heightPt: size.height)
        } catch {
            // The size is whole points within the host's range, so a refusal is a session that
            // ended meanwhile, whose end the window hears of.
        }
    }

    /// Whether `point` of the video falls in the remote window's title bar, where a press that
    /// travels moves this window.
    func isInAppTitleBar(_ point: NSPoint) -> Bool {
        guard isAppStream, hasShownAppWindow, let appHost else { return false }
        return AppStreamFit.titleBarContains(y: point.y, reported: appTitleBarPt, host: appHost,
                                             content: video.bounds.size)
    }

    override func sendEvent(_ event: NSEvent) {
        if isHoldingMicChord {
            if event.type == .keyUp, event.keyCode == MacKey.m {
                micChordReleased()
            } else if event.type == .flagsChanged,
                      !KeyRules.isMicChord(keyCode: MacKey.m, flags: event.modifierFlags, keys: model.shortcutKeys) {
                micChordReleased()
            }
        }
        if routesPressToVideo(event) { return }
        super.sendEvent(event)
    }

    /// The window's own title bar is hidden but still there, above the content: a press in the
    /// remote title bar that it would take goes to the video, and the rest of that press with it.
    private func routesPressToVideo(_ event: NSEvent) -> Bool {
        switch event.type {
        case .leftMouseDown:
            isRoutingPress = false
            guard isAppStream, let frameView = contentView?.superview,
                  let hit = frameView.hitTest(event.locationInWindow), hit !== frameView, !hit.isDescendant(of: root),
                  isInAppTitleBar(video.convert(event.locationInWindow, from: nil)) else { return false }
            if !isKeyWindow {
                NSApplication.shared.activate(ignoringOtherApps: true)
                makeKeyAndOrderFront(nil)
            }
            isRoutingPress = true
            video.mouseDown(with: event)
            return true
        case .leftMouseDragged where isRoutingPress:
            video.mouseDragged(with: event)
            return true
        case .leftMouseUp where isRoutingPress:
            isRoutingPress = false
            video.mouseUp(with: event)
            return true
        default:
            return false
        }
    }

    // MARK: Ending

    func requestClose() {
        guard !finished, !closing else { return }
        closing = true
        updateSystemKeys()
        didRequestClose?()
        video.releaseInput()
        session?.close()
        if session == nil {
            DispatchQueue.main.async { [weak self] in self?.finish() }
            return
        }
        switch state {
        case .connecting, .presenting, .recovering: break
        case .failed, .ended:
            DispatchQueue.main.async { [weak self] in self?.finish() }
        }
        // A core that never reports the end must not keep the app: quit anyway and say so.
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.closeBound) { [weak self] in
            guard let self, !self.finished else { return }
            self.exitStatus = 1
            AppOutput.error("RDX: the session did not report its end within \(Int(Self.closeBound)) seconds; quitting anyway.")
            self.finish()
        }
    }

    private func detachPresenter() {
        if let handle { rdx_viewer_session_detach_frame_sink(handle) }
        if let handle {
            let status = rdx_viewer_session_release_presenter_port(handle)
            if status != 0 { AppOutput.error("RDX: presenter handle release was refused.") }
        }
        handle = nil
    }

    /// The agent's grab ends before the presenter it waits on can be destroyed.
    private func releasePresenter() {
        #if RDX_APP_AGENT
        agentShell?.close()
        #endif
        rdx_presenter_close(rdx_presenter_sink_presenter(sink))
        #if RDX_APP_AGENT
        agentShell?.waitIdle()
        agentShell = nil
        #endif
        detachPresenter()
        rdx_presenter_sink_destroy(sink)
        sink = nil
    }

    private func finish() {
        guard !finished else { return }
        finished = true
        updateSystemKeys()
        clock?.cancel()
        clock = nil
        scheduledDeadlineMs = nil
        removeAppTab()
        bridge?.window = nil
        micBridge?.window = nil
        micBridge = nil
        micRequestGeneration &+= 1
        awaitingMicStart = false
        pendingVoiceCommand = false
        isHoldingMicChord = false
        stopInputMonitor()
        stopSound()
        releasePresenter()
        session = nil
        close()
        didFinish?()
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if finished { return true }
        requestClose()
        return false
    }
    func windowDidResize(_ notification: Notification) {
        resized()
        askForAppSize()
        followAppTab()
    }
    func windowDidEndLiveResize(_ notification: Notification) {
        if isAppStream { pollAppWindow() }
    }
    func windowDidMove(_ notification: Notification) { followAppTab() }
    func windowDidChangeBackingProperties(_ notification: Notification) { resized() }
    private func fullscreenChanged() {
        let fullScreen = styleMask.contains(.fullScreen)
        model.isFullscreen = fullScreen
        isInFullScreen = fullScreen
        // Entering takes input for the video, from the pill too and after the release chord.
        var isPresenting = false
        if case .presenting = state { isPresenting = true }
        let takesInput = KeyRules.fullScreenTakesInput(
            isEntering: fullScreen, isPresenting: isPresenting, isKeyWindow: isKeyWindow)
        // The transition may have moved the keyboard: the video takes it back unless the pill has it.
        if takesInput || !isKeyboardInPill { leavePill() }
        if takesInput { focus(true) }
        updateSystemKeys()
        resized()
        layoutOverlays()
        menuCommandRan()
    }
    /// The keys are given back as the way out begins, not when it ends.
    func windowWillExitFullScreen(_ notification: Notification) {
        isInFullScreen = false
        updateSystemKeys()
    }
    func windowDidEnterFullScreen(_ notification: Notification) { fullscreenChanged() }
    func windowDidExitFullScreen(_ notification: Notification) { fullscreenChanged() }
    func windowDidBecomeKey(_ notification: Notification) {
        updateSystemKeys()
        if firstResponder === video, KeyRules.retakesInput(isReleasedByChord: isReleasedByChord) { focus(true) }
        (NSApplication.shared.mainMenu as? AppMainMenu)?.displays?.refresh()
        // An application's window carries the clipboard text with its focus (the core decides
        // what moves).
        if isAppStream { session?.appWindowFocusChanged(isFocused: true) }
    }
    func windowDidResignKey(_ notification: Notification) {
        updateSystemKeys()
        video.releaseInput()
        if isAppStream { session?.appWindowFocusChanged(isFocused: false) }
        (NSApplication.shared.mainMenu as? AppMainMenu)?.displays?.refresh()
    }
}
