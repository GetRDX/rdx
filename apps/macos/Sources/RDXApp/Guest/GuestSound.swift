import AppKit
import Observation
import RDXCore
import SwiftUI

/// Where a guest session's sound reports. The core calls on threads of its own, one call at a
/// time, and each call only hands off to the main queue and returns.
final class GuestSoundEventsBridge: GuestSoundEvents, @unchecked Sendable {
    @MainActor weak var sound: GuestSound?

    func onGuestSound(state: AudioState) {
        DispatchQueue.main.async { [weak self] in self?.sound?.changed(state) }
    }
}

/// Where a guest session's microphone state reports. Hands off to the main queue.
final class GuestMicEventsBridge: MicEvents, @unchecked Sendable {
    @MainActor weak var mic: GuestMic?

    func onMicState(state: MicUiState) {
        DispatchQueue.main.async { [weak self] in self?.mic?.changed(state, fromEvent: true) }
    }
}

/// A guest window's sound: the session listens as soon as the window opens it (a native app
/// needs no gesture to play), the session's output opens on its audio port once the session
/// says it listens, and a Mute button in the title bar shows from then until the sound is
/// unavailable again. It plays through the same `SoundOutput` an owner's session does —
/// upgrading seamlessly to a single duplex VoiceProcessingIO unit while the guest's
/// microphone is live so hardware AEC receives the exact decoded host playback reference.
@MainActor
final class GuestSound {
    private let control = GuestMuteControl()
    private weak var session: GuestSession?
    private var output: SoundOutput?
    private var hasStarted = false
    private var generation: UInt64 = 0
    /// Notified if host sound starts after a mic-only duplex unit was opened, or if default
    /// output changes while duplex capture is active, so `GuestMic` can re-bind Bus 0 cleanly.
    var onOutputRouteChanged: (() -> Void)?

    var isDuplexActive: Bool { output?.isDuplexActive ?? false }

    init() {
        control.onMute = { [weak self] muted in self?.session?.setMuted(muted: muted) }
    }

    /// Puts the Mute button in `window`'s title bar, hidden until there is sound. Once.
    func place(in window: NSWindow) {
        window.addTitlebarAccessoryViewController(control.accessory)
    }

    /// Plays `session`'s sound from now on.
    func listen(to session: GuestSession) {
        self.session = session
        let bridge = GuestSoundEventsBridge()
        bridge.sound = self
        session.listen(events: bridge)
    }

    /// The session's sound changed: its output opens once it listens, and closes once its
    /// sound is unavailable, which the session says before its end.
    func changed(_ state: AudioState) {
        if case .unavailable = state {
            stopPlayback()
            return
        }
        control.show()
        guard let session, !hasStarted else { return }
        hasStarted = true
        let wasMicOnly = output != nil && !(output?.hasPlaybackPort ?? false)
        if wasMicOnly {
            output?.stop()
            output = nil
        }
        let port = session.audioPort()
        let generation = generation
        output = port == 0 ? nil : SoundOutput(port: port) { [weak self] hasOutput in
            guard let self, self.generation == generation else { return }
            self.deviceChanged(hasOutput: hasOutput)
        }
        session.audioOutput(state: output == nil ? .failed : .started)
        if wasMicOnly && output != nil {
            onOutputRouteChanged?()
        }
    }

    /// Switches cleanly to single duplex VoiceProcessingIO for guest microphone capture.
    @discardableResult
    func enableMicrophone(
        micPort: UInt64,
        inputDeviceID: UInt32,
        inputChanged: @escaping @MainActor (MicHardwareChange) -> Void
    ) -> Bool {
        if let output {
            let started = output.enableMicrophone(
                micPort: micPort, inputDeviceID: inputDeviceID, inputChanged: inputChanged)
            if !started {
                handlePlaybackRestartFailure()
            }
            return started
        }
        guard let created = SoundOutput(micPort: micPort, inputDeviceID: inputDeviceID, inputChanged: inputChanged)
        else { return false }
        output = created
        return true
    }

    /// Stops duplex VoiceProcessingIO and restores output-only AUHAL (if host sound is running).
    func disableMicrophone() {
        guard let output else { return }
        if output.hasPlaybackPort {
            if !output.disableMicrophone() {
                handlePlaybackRestartFailure()
            }
        } else {
            self.output = nil
            output.stop()
        }
    }

    /// The default output device changed. The unit follows it by itself; the core is told that
    /// its output stopped and, where there is a new device, started again, as an owner's
    /// session window tells it.
    private func deviceChanged(hasOutput: Bool) {
        guard let session, output != nil else { return }
        session.audioOutput(state: .stopped)
        if hasOutput {
            if output?.isDuplexActive == true {
                onOutputRouteChanged?()
            }
            if output?.isPlaybackRunning == true {
                session.audioOutput(state: .started)
            } else if output?.hasPlaybackPort == true {
                handlePlaybackRestartFailure()
            }
        }
    }

    private func handlePlaybackRestartFailure() {
        guard let output, output.hasPlaybackPort, !output.isPlaybackRunning else { return }
        if output.canRecoverPlayback {
            session?.audioOutput(state: .stopped)
        } else {
            self.output = nil
            output.stop()
            session?.audioOutput(state: .failed)
        }
    }

    func prepare() {
        hasStarted = false
    }

    private func stopPlayback() {
        generation &+= 1
        hasStarted = false
        control.hide()
        guard let output, output.hasPlaybackPort else { return }
        let wasDuplex = output.isDuplexActive
        self.output = nil
        output.stop()
        session?.audioOutput(state: .stopped)
        if wasDuplex {
            onOutputRouteChanged?()
        }
    }

    func stop() {
        generation &+= 1
        hasStarted = false
        control.hide()
        guard let output else { return }
        self.output = nil
        output.stop()
        session?.audioOutput(state: .stopped)
    }
}

/// A guest window's microphone control: hidden unless the host offered `OFFERS_EXT_MICROPHONE`,
/// shows a live red indicator when `isMicReadyForVoiceCommand(state:)` is true, and opens the
/// shared `MicPopover` (toggle / Hold-to-Talk, live meter, mode, input device picker, and
/// GUI-safe status/setup note). Always defaults OFF and never auto-re-enables on reconnect.
@MainActor
@Observable
final class GuestMic {
    private(set) var state: MicUiState = .unavailable
    private(set) var mode: MicMode = .toggle
    private(set) var level: Float = 0
    private(set) var devices: [MicInputDevice] = []
    private(set) var selectedDeviceID: String?
    private(set) var noiseSuppression = false
    var isPopoverOpen = false {
        didSet {
            guard isPopoverOpen != oldValue else { return }
            if isPopoverOpen {
                refreshDevices()
                level = session?.micLevel() ?? 0
            }
            updateMeterTimer()
        }
    }

    @ObservationIgnored private let host: String
    @ObservationIgnored private let sound: GuestSound
    @ObservationIgnored private let accessory = NSTitlebarAccessoryViewController()
    @ObservationIgnored private weak var session: GuestSession?
    @ObservationIgnored private weak var window: NSWindow?
    @ObservationIgnored private var bridge: GuestMicEventsBridge?
    @ObservationIgnored private var inputMonitor: AudioInputMonitor?
    @ObservationIgnored private var meterTimer: DispatchSourceTimer?
    @ObservationIgnored private var requestGeneration: UInt64 = 0
    @ObservationIgnored private var awaitingMicStart = false

    var isShown: Bool { state != .unavailable }
    var isLive: Bool { isMicReadyForVoiceCommand(state: state) }
    var isAmber: Bool { state == .driverMissing || state == .driverError || state == .paused }
    var maxHeight: CGFloat {
        ChromeLayout.popoverMaxHeight(visibleHeight: window?.screen?.visibleFrame.height ?? 800)
    }

    init(host: String, sound: GuestSound) {
        self.host = host
        self.sound = sound
        sound.onOutputRouteChanged = { [weak self] in self?.reattachAfterOutputRouteChange() }
    }

    func place(in window: NSWindow) {
        self.window = window
        accessory.view = NSHostingView(rootView: GuestMicButton(model: self))
        accessory.view.frame = NSRect(x: 0, y: 0, width: 40, height: 22)
        accessory.layoutAttribute = .trailing
        accessory.isHidden = true
        window.addTitlebarAccessoryViewController(accessory)
    }

    func connect(to session: GuestSession) {
        self.session = session
        let bridge = GuestMicEventsBridge()
        bridge.mic = self
        self.bridge = bridge
        session.watchMic(events: bridge)
        noiseSuppression = session.isMicNoiseSuppressionEnabled()
        changed(session.micState())
    }

    func changed(_ next: MicUiState, fromEvent: Bool = false) {
        let current = session?.micState() ?? next
        if let session { mode = session.micMode() }
        if awaitingMicStart {
            if MicPopover.settlesStart(current: current, eventState: fromEvent ? next : nil) {
                awaitingMicStart = false
            } else {
                // Keep duplex capture alive until the core publishes `.starting` after `setMicEnabled(true)`.
                updateMeterTimer()
                return
            }
        }
        state = current
        accessory.isHidden = !isShown
        if isShown {
            ensureInputMonitor()
        }
        if !isLive && current != .starting {
            level = 0
            if sound.isDuplexActive { sound.disableMicrophone() }
        }
        updateMeterTimer()
    }

    private func failLocalMic(_ session: GuestSession, error: MicInputError) {
        awaitingMicStart = false
        session.setMicInputError(error: error)
        state = error == .permissionDenied ? .permissionDenied : .noInputDevice
        level = 0
        updateMeterTimer()
    }

    var sections: [MenuSection] {
        MicPopover.sections(
            state: state,
            mode: mode,
            level: level,
            devices: devices,
            selectedDeviceID: selectedDeviceID,
            noiseSuppression: noiseSuppression,
            hostName: host,
            showSkydiveTalk: false,
            setEnabled: { [weak self] enabled in self?.setEnabled(enabled) },
            setMode: { [weak self] mode in self?.setMode(mode) },
            selectDevice: { [weak self] uid in self?.selectDevice(uid) },
            setNoiseSuppression: { [weak self] enabled in self?.setNoiseSuppression(enabled) })
    }

    func setEnabled(_ enabled: Bool) {
        requestGeneration &+= 1
        guard enabled else {
            awaitingMicStart = false
            session?.setMicEnabled(enabled: false)
            sound.disableMicrophone()
            level = 0
            if state == .starting || state == .active {
                state = .off
            }
            updateMeterTimer()
            return
        }
        guard let session, isShown else { return }
        let generation = requestGeneration
        MicPermission.requestIfNeeded { [weak self] granted in
            guard let self,
                  self.requestGeneration == generation,
                  self.session === session,
                  self.isShown else { return }
            guard granted else {
                self.failLocalMic(session, error: .permissionDenied)
                return
            }
            let requestedUID = self.selectedDeviceID
            self.refreshDevices()
            guard let deviceID = AudioInputDevices.resolve(uid: requestedUID, in: self.devices) else {
                self.selectedDeviceID = nil
                self.failLocalMic(session, error: .noInputDevice)
                return
            }
            guard self.startCapture(for: session, deviceID: deviceID) else {
                self.failLocalMic(session, error: .noInputDevice)
                return
            }
            self.awaitingMicStart = true
            session.setMicSoftwareAec(enabled: false)
            session.setMicAecActive(active: true)
            session.setMicEnabled(enabled: true)
            if self.state != .active {
                self.state = .starting
            }
            self.updateMeterTimer()
        }
    }

    func setMode(_ newMode: MicMode) {
        mode = newMode
        session?.setMicMode(mode: newMode)
    }

    func setNoiseSuppression(_ enabled: Bool) {
        noiseSuppression = enabled
        session?.setMicNoiseSuppression(enabled: enabled)
    }

    func selectDevice(_ uid: String?) {
        guard selectedDeviceID != uid else { return }
        selectedDeviceID = uid
        guard let session, sound.isDuplexActive else { return }
        guard let deviceID = AudioInputDevices.resolve(uid: uid),
              startCapture(for: session, deviceID: deviceID) else {
            sound.disableMicrophone()
            failLocalMic(session, error: .noInputDevice)
            return
        }
    }

    func stop() {
        requestGeneration &+= 1
        awaitingMicStart = false
        stopMeterTimer()
        stopInputMonitor()
        sound.disableMicrophone()
        isPopoverOpen = false
        level = 0
        state = .unavailable
        accessory.isHidden = true
    }

    func end() {
        bridge?.mic = nil
        bridge = nil
        session = nil
        stop()
    }

    private func startCapture(for session: GuestSession, deviceID: UInt32) -> Bool {
        let micPort = session.micPortHandle()
        guard micPort != 0 else { return false }
        return sound.enableMicrophone(micPort: micPort, inputDeviceID: deviceID) { [weak self] change in
            self?.handleHardwareChange(change)
        }
    }

    private func interruptSelectedMicLost(_ session: GuestSession) {
        selectedDeviceID = nil
        requestGeneration &+= 1
        awaitingMicStart = false
        sound.disableMicrophone()
        session.micInterrupted()
        state = .turnedOffInterrupted
        level = 0
        updateMeterTimer()
    }

    private func reattachAfterOutputRouteChange() {
        guard let session, state == .active || state == .starting || awaitingMicStart else { return }
        guard let deviceID = AudioInputDevices.resolve(uid: selectedDeviceID) else {
            // Never fall back to built-in Mac mic (deviceID 0) when an explicit mic disappeared.
            interruptSelectedMicLost(session)
            return
        }
        if !startCapture(for: session, deviceID: deviceID) {
            sound.disableMicrophone()
            failLocalMic(session, error: .noInputDevice)
        }
    }

    private func handleHardwareChange(_ change: MicHardwareChange) {
        refreshDevices()
        guard let session, sound.isDuplexActive else { return }
        if change.selectedLost {
            interruptSelectedMicLost(session)
            return
        }
        if !change.hasInput {
            sound.disableMicrophone()
            failLocalMic(session, error: .noInputDevice)
            return
        }
        if change.defaultChanged, selectedDeviceID == nil {
            if !startCapture(for: session, deviceID: 0) {
                sound.disableMicrophone()
                failLocalMic(session, error: .noInputDevice)
            }
        }
    }

    private func ensureInputMonitor() {
        guard inputMonitor == nil else { return }
        refreshDevices()
        inputMonitor = AudioInputMonitor { [weak self] in self?.refreshDevices() }
    }

    private func stopInputMonitor() {
        inputMonitor?.stop()
        inputMonitor = nil
    }

    private func refreshDevices() {
        let available = AudioInputDevices.available()
        devices = available
        if let selected = selectedDeviceID, !available.contains(where: { $0.id == selected }) {
            if let session, sound.isDuplexActive || awaitingMicStart {
                interruptSelectedMicLost(session)
            } else {
                selectedDeviceID = nil
            }
        }
    }

    private func updateMeterTimer() {
        let shouldPoll = isPopoverOpen && (state == .active || state == .starting)
        guard shouldPoll else {
            stopMeterTimer()
            return
        }
        guard meterTimer == nil else { return }
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + .milliseconds(60), repeating: .milliseconds(60), leeway: .milliseconds(10))
        timer.setEventHandler { [weak self] in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.level = self.session?.micLevel() ?? 0
            }
        }
        meterTimer = timer
        timer.resume()
    }

    private func stopMeterTimer() {
        meterTimer?.cancel()
        meterTimer = nil
    }
}

private struct GuestMicButton: View {
    let model: GuestMic
    @State private var pulse = false

    private var label: String {
        pillLabel(control: .microphone, isOn: model.isLive) ?? Words.microphone.microphone
    }

    var body: some View {
        SwiftUI.Button { model.isPopoverOpen.toggle() } label: {
            ZStack(alignment: .topTrailing) {
                Image(systemName: model.isLive ? "mic.fill" : "mic.slash.fill")
                    .foregroundStyle(model.isLive ? Color.red : (model.isAmber ? Color.orange : Color.primary))
                if model.isLive {
                    Circle()
                        .fill(Color.red)
                        .frame(width: 6, height: 6)
                        .opacity(pulse ? 0.3 : 1.0)
                        .offset(x: 4, y: -2)
                }
            }
            .frame(width: 32, height: 22)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(label)
        .accessibilityLabel(label)
        .popover(
            isPresented: Binding(get: { model.isPopoverOpen }, set: { model.isPopoverOpen = $0 }),
            arrowEdge: .bottom
        ) {
            MenuPopoverList(sections: model.sections, maxHeight: model.maxHeight) {
                model.isPopoverOpen = false
            }
        }
        .onAppear { updatePulse(model.isLive) }
        .onChange(of: model.isLive) { _, live in updatePulse(live) }
    }

    private func updatePulse(_ live: Bool) {
        if live && !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion {
            withAnimation(.easeInOut(duration: 0.85).repeatForever(autoreverses: true)) {
                pulse = true
            }
        } else {
            var transaction = Transaction()
            transaction.disablesAnimations = true
            withTransaction(transaction) { pulse = false }
        }
    }
}

/// The guest window's Mute button: a toggle in the title bar, speaker or speaker crossed out,
/// named with the Sound control's own word.
@MainActor
private final class GuestMuteControl {
    let accessory = NSTitlebarAccessoryViewController()
    var onMute: ((Bool) -> Void)?
    private let button: NSButton

    init() {
        let speaker = NSImage(systemSymbolName: "speaker.wave.2.fill", accessibilityDescription: nil)
        let muted = NSImage(systemSymbolName: "speaker.slash.fill", accessibilityDescription: nil)
        button = NSButton(frame: NSRect(x: 0, y: 0, width: 32, height: 22))
        button.setButtonType(.toggle)
        button.isBordered = false
        button.image = speaker
        button.alternateImage = muted
        button.imagePosition = .imageOnly
        button.toolTip = Words.sound.mute
        button.setAccessibilityLabel(Words.sound.mute)
        let holder = NSView(frame: NSRect(x: 0, y: 0, width: 40, height: 22))
        holder.addSubview(button)
        button.frame.origin = NSPoint(x: 4, y: 0)
        accessory.view = holder
        accessory.layoutAttribute = .trailing
        accessory.isHidden = true
        button.target = self
        button.action = #selector(toggled(_:))
    }

    func show() {
        accessory.isHidden = false
    }

    func hide() {
        accessory.isHidden = true
    }

    @objc private func toggled(_ sender: NSButton) {
        onMute?(sender.state == .on)
    }
}
