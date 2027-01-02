import AVFoundation
import CoreAudio
import Foundation
import RDXAudio

struct MicInputDevice: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let deviceID: UInt32
}

struct MicHardwareChange: Equatable, Sendable {
    let hasInput: Bool
    let selectedLost: Bool
    let defaultChanged: Bool
}

struct SoundOutputSnapshot: Equatable, Sendable {
    let hasPlaybackPort: Bool
    let isPlaybackRunning: Bool
    let isDuplexActive: Bool
    let canRecoverPlayback: Bool
}

enum MicPermission {
    static func requestIfNeeded(_ completion: @escaping @MainActor (Bool) -> Void) {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            DispatchQueue.main.async { completion(true) }
        case .denied, .restricted:
            DispatchQueue.main.async { completion(false) }
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .audio) { granted in
                DispatchQueue.main.async { completion(granted) }
            }
        @unknown default:
            DispatchQueue.main.async { completion(false) }
        }
    }
}

enum AudioInputDevices {
    private static let rdxVirtualMicUIDPrefix = "dev.panicisreal.rdx.mic."
    private static let queryQueue = DispatchQueue(
        label: "dev.panicisreal.rdx.audio-devices",
        qos: .userInitiated)

    static func availableAsync(_ completion: @escaping @MainActor ([MicInputDevice]) -> Void) {
        queryQueue.async {
            let devices = available()
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(devices)
                }
            }
        }
    }

    static func available() -> [MicInputDevice] {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size) == noErr,
              size >= UInt32(MemoryLayout<AudioDeviceID>.size) else { return [] }
        let count = Int(size) / MemoryLayout<AudioDeviceID>.size
        var ids = [AudioDeviceID](repeating: kAudioObjectUnknown, count: count)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &ids) == noErr
        else { return [] }

        var result: [MicInputDevice] = []
        result.reserveCapacity(ids.count)
        for id in ids {
            guard boolProperty(of: id, selector: kAudioDevicePropertyDeviceIsAlive),
                  !boolProperty(of: id, selector: kAudioDevicePropertyIsHidden),
                  hasInputChannels(id),
                  let uid = stringProperty(of: id, selector: kAudioDevicePropertyDeviceUID),
                  !uid.isEmpty,
                  !uid.hasPrefix(rdxVirtualMicUIDPrefix),
                  let name = stringProperty(of: id, selector: kAudioObjectPropertyName),
                  !name.isEmpty else { continue }
            result.append(MicInputDevice(id: uid, name: name, deviceID: id))
        }
        return result
    }

    static func resolve(uid: String?, in devices: [MicInputDevice]) -> UInt32? {
        guard let uid else { return 0 }
        return devices.first { $0.id == uid }?.deviceID
    }

    static func resolve(uid: String?) -> UInt32? {
        resolve(uid: uid, in: available())
    }

    private static func boolProperty(of device: AudioObjectID, selector: AudioObjectPropertySelector) -> Bool {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        var value: UInt32 = 0
        var size = UInt32(MemoryLayout<UInt32>.size)
        return AudioObjectGetPropertyData(device, &address, 0, nil, &size, &value) == noErr && value != 0
    }

    private static func hasInputChannels(_ device: AudioObjectID) -> Bool {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyStreamConfiguration,
            mScope: kAudioObjectPropertyScopeInput,
            mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(device, &address, 0, nil, &size) == noErr,
              size >= UInt32(MemoryLayout<AudioBufferList>.size) else { return false }
        let raw = UnsafeMutableRawPointer.allocate(
            byteCount: Int(size),
            alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { raw.deallocate() }
        guard AudioObjectGetPropertyData(device, &address, 0, nil, &size, raw) == noErr else { return false }
        let list = raw.assumingMemoryBound(to: AudioBufferList.self)
        return UnsafeMutableAudioBufferListPointer(list).contains { $0.mNumberChannels > 0 }
    }

    private static func stringProperty(of object: AudioObjectID, selector: AudioObjectPropertySelector) -> String? {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        var value: Unmanaged<CFString>?
        var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard AudioObjectGetPropertyData(object, &address, 0, nil, &size, &value) == noErr,
              let cf = value?.takeRetainedValue() else { return nil }
        return cf as String
    }
}

final class AudioInputMonitor: @unchecked Sendable {
    private let queue = DispatchQueue(label: "dev.panicisreal.rdx.mic-devices", qos: .utility)
    private let lock = NSLock()
    private var devicesListener: AudioObjectPropertyListenerBlock?
    private var defaultInputListener: AudioObjectPropertyListenerBlock?
    private var isStopped = false
    private var onChange: (@MainActor ([MicInputDevice]) -> Void)?

    init(onChange: @escaping @MainActor ([MicInputDevice]) -> Void) {
        self.onChange = onChange
        queue.async { [weak self] in
            self?.installListeners()
        }
    }

    private func installListeners() {
        let alreadyStopped = lock.withLock { isStopped }
        guard !alreadyStopped else { return }
        let notify: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            guard let self else { return }
            guard !self.lock.withLock({ self.isStopped }) else { return }
            let devices = AudioInputDevices.available()
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let handler = self?.currentHandler() else { return }
                    handler(devices)
                }
            }
        }
        var devicesAddr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        let installedDevices = AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &devicesAddr, queue, notify) == noErr
        var defaultAddr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultInputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        let installedDefault = AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &defaultAddr, queue, notify) == noErr

        let stoppedDuringInstall = lock.withLock { () -> Bool in
            if isStopped {
                return true
            }
            if installedDevices { devicesListener = notify }
            if installedDefault { defaultInputListener = notify }
            return false
        }
        if stoppedDuringInstall {
            if installedDevices {
                AudioObjectRemovePropertyListenerBlock(
                    AudioObjectID(kAudioObjectSystemObject), &devicesAddr, queue, notify)
            }
            if installedDefault {
                AudioObjectRemovePropertyListenerBlock(
                    AudioObjectID(kAudioObjectSystemObject), &defaultAddr, queue, notify)
            }
        }
    }

    private func currentHandler() -> (@MainActor ([MicInputDevice]) -> Void)? {
        lock.withLock { isStopped ? nil : onChange }
    }

    func stop() {
        let (dListener, defListener) = lock.withLock {
            () -> (AudioObjectPropertyListenerBlock?, AudioObjectPropertyListenerBlock?) in
            isStopped = true
            onChange = nil
            let d = devicesListener
            let def = defaultInputListener
            devicesListener = nil
            defaultInputListener = nil
            return (d, def)
        }
        guard dListener != nil || defListener != nil else { return }
        let removeQueue = queue
        removeQueue.async {
            if let listener = dListener {
                var addr = AudioObjectPropertyAddress(
                    mSelector: kAudioHardwarePropertyDevices,
                    mScope: kAudioObjectPropertyScopeGlobal,
                    mElement: kAudioObjectPropertyElementMain)
                AudioObjectRemovePropertyListenerBlock(
                    AudioObjectID(kAudioObjectSystemObject), &addr, removeQueue, listener)
            }
            if let listener = defListener {
                var addr = AudioObjectPropertyAddress(
                    mSelector: kAudioHardwarePropertyDefaultInputDevice,
                    mScope: kAudioObjectPropertyScopeGlobal,
                    mElement: kAudioObjectPropertyElementMain)
                AudioObjectRemovePropertyListenerBlock(
                    AudioObjectID(kAudioObjectSystemObject), &addr, removeQueue, listener)
            }
        }
    }

    deinit { stop() }
}

private final class SoundOutputEvents: @unchecked Sendable {
    private let lock = NSLock()
    private var outputChanged: (@MainActor (Bool) -> Void)?
    private var inputChanged: (@MainActor (MicHardwareChange) -> Void)?

    func setOutputChanged(_ handler: (@MainActor (Bool) -> Void)?) {
        lock.withLock { outputChanged = handler }
    }

    func setInputChanged(_ handler: (@MainActor (MicHardwareChange) -> Void)?) {
        lock.withLock { inputChanged = handler }
    }

    func clearAll() {
        lock.withLock {
            outputChanged = nil
            inputChanged = nil
        }
    }

    private func currentOutputChanged() -> (@MainActor (Bool) -> Void)? {
        lock.withLock { outputChanged }
    }

    private func currentInputChanged() -> (@MainActor (MicHardwareChange) -> Void)? {
        lock.withLock { inputChanged }
    }

    @MainActor
    func invokeOutputChangedOnMain(hasOutput: Bool) {
        currentOutputChanged()?(hasOutput)
    }

    func deviceChanged(hasOutput: Bool) {
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                self?.invokeOutputChangedOnMain(hasOutput: hasOutput)
            }
        }
    }

    func inputDeviceChanged(_ change: MicHardwareChange) {
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                guard let handler = self?.currentInputChanged() else { return }
                handler(change)
            }
        }
    }
}

private final class SoundOutputEngine: @unchecked Sendable {
    private let queue: DispatchQueue
    private var audioPort: UInt64 = 0
    private var micPort: UInt64 = 0
    private let events = SoundOutputEvents()
    private var unit: OpaquePointer?
    private var isDuplexActive = false
    private var recoveryDefaultOutputListener: AudioObjectPropertyListenerBlock?
    private var recoveryDevicesListener: AudioObjectPropertyListenerBlock?
    private var recoveryToken: UInt64 = 0
    var onRecovered: (@MainActor (SoundOutputSnapshot) -> Void)?

    init(queue: DispatchQueue) {
        self.queue = queue
    }

    func snapshot() -> SoundOutputSnapshot {
        let hasPlayback = audioPort != 0
        let playbackRunning = unit != nil && hasPlayback
        let canRecover = playbackRunning
            || recoveryDefaultOutputListener != nil
            || recoveryDevicesListener != nil
        return SoundOutputSnapshot(
            hasPlaybackPort: hasPlayback,
            isPlaybackRunning: playbackRunning,
            isDuplexActive: isDuplexActive,
            canRecoverPlayback: canRecover)
    }

    func startPlayback(port: UInt64, deviceChanged: @escaping @MainActor (Bool) -> Void) -> Bool {
        stop()
        guard port != 0 else { return false }
        audioPort = port
        events.setOutputChanged(deviceChanged)
        guard startOutputOnly() else {
            events.setOutputChanged(nil)
            releaseAudioPort()
            return false
        }
        return true
    }

    func enableMicrophone(
        micPort: UInt64,
        inputDeviceID: UInt32,
        inputChanged: @escaping @MainActor (MicHardwareChange) -> Void
    ) -> Bool {
        guard let inputSession = OpaquePointer(bitPattern: UInt(micPort)) else { return false }
        let outputSession = audioPort == 0 ? nil : OpaquePointer(bitPattern: UInt(audioPort))

        stopOutputRecoveryMonitor()
        stopUnitOnly()
        releaseMicPort()

        events.setInputChanged(inputChanged)
        let context = Unmanaged.passUnretained(events).toOpaque()
        var started: OpaquePointer?
        let status = rdx_app_audio_duplex_start(
            outputSession,
            inputSession,
            inputDeviceID,
            context,
            { context, hasOutput in
                guard let context else { return }
                Unmanaged<SoundOutputEvents>.fromOpaque(context).takeUnretainedValue()
                    .deviceChanged(hasOutput: hasOutput != 0)
            },
            { context, hasInput, selectedLost, defaultChanged in
                guard let context else { return }
                Unmanaged<SoundOutputEvents>.fromOpaque(context).takeUnretainedValue()
                    .inputDeviceChanged(MicHardwareChange(
                        hasInput: hasInput != 0,
                        selectedLost: selectedLost != 0,
                        defaultChanged: defaultChanged != 0))
            },
            &started)

        guard status == RDX_APP_AUDIO_OK, let started else {
            events.setInputChanged(nil)
            _ = rdx_viewer_session_release_audio_input_port(inputSession)
            isDuplexActive = false
            if audioPort != 0 {
                _ = restoreOutputOnly()
            }
            return false
        }

        self.micPort = micPort
        self.unit = started
        self.isDuplexActive = true
        return true
    }

    func disableMicrophone() -> Bool {
        guard isDuplexActive else { return audioPort == 0 || unit != nil }
        events.setInputChanged(nil)
        stopUnitOnly()
        releaseMicPort()
        isDuplexActive = false
        return restoreOutputOnly()
    }

    func stop() {
        events.clearAll()
        stopOutputRecoveryMonitor()
        stopUnitOnly()
        isDuplexActive = false
        releaseMicPort()
        releaseAudioPort()
    }

    private func restoreOutputOnly() -> Bool {
        guard audioPort != 0 else { return true }
        if startOutputOnly() {
            stopOutputRecoveryMonitor()
            return true
        }
        startOutputRecoveryMonitor()
        return false
    }

    private func startOutputRecoveryMonitor() {
        guard audioPort != 0, recoveryDefaultOutputListener == nil, recoveryDevicesListener == nil else { return }
        recoveryToken &+= 1
        let token = recoveryToken
        let retry: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            guard let self, self.recoveryToken == token else { return }
            self.retryOutputRecovery()
        }
        recoveryDefaultOutputListener = addSystemListener(
            selector: kAudioHardwarePropertyDefaultOutputDevice, queue: queue, block: retry)
        recoveryDevicesListener = addSystemListener(
            selector: kAudioHardwarePropertyDevices, queue: queue, block: retry)
    }

    private func stopOutputRecoveryMonitor() {
        recoveryToken &+= 1
        removeSystemListener(
            &recoveryDefaultOutputListener, selector: kAudioHardwarePropertyDefaultOutputDevice, queue: queue)
        removeSystemListener(
            &recoveryDevicesListener, selector: kAudioHardwarePropertyDevices, queue: queue)
    }

    private func addSystemListener(
        selector: AudioObjectPropertySelector,
        queue: DispatchQueue,
        block: @escaping AudioObjectPropertyListenerBlock
    ) -> AudioObjectPropertyListenerBlock? {
        var addr = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        guard AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &addr, queue, block) == noErr else { return nil }
        return block
    }

    private func removeSystemListener(
        _ slot: inout AudioObjectPropertyListenerBlock?,
        selector: AudioObjectPropertySelector,
        queue: DispatchQueue
    ) {
        guard let listener = slot else { return }
        slot = nil
        var addr = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, queue, listener)
    }

    private func retryOutputRecovery() {
        guard unit == nil, audioPort != 0, !isDuplexActive else { return }
        guard startOutputOnly() else { return }
        stopOutputRecoveryMonitor()
        let snap = snapshot()
        let notify = onRecovered
        let events = self.events
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                notify?(snap)
                events.invokeOutputChangedOnMain(hasOutput: true)
            }
        }
    }

    private func startOutputOnly() -> Bool {
        guard let session = OpaquePointer(bitPattern: UInt(audioPort)) else { return false }
        let context = Unmanaged.passUnretained(events).toOpaque()
        var started: OpaquePointer?
        let status = rdx_app_audio_output_start(session, context, { context, hasOutput in
            guard let context else { return }
            Unmanaged<SoundOutputEvents>.fromOpaque(context).takeUnretainedValue()
                .deviceChanged(hasOutput: hasOutput != 0)
        }, &started)
        guard status == RDX_APP_AUDIO_OK, let started else { return false }
        unit = started
        return true
    }

    private func stopUnitOnly() {
        guard let unit else { return }
        self.unit = nil
        rdx_app_audio_output_stop(unit)
    }

    private func releaseMicPort() {
        guard micPort != 0 else { return }
        let port = micPort
        micPort = 0
        _ = rdx_viewer_session_release_audio_input_port(OpaquePointer(bitPattern: UInt(port)))
    }

    private func releaseAudioPort() {
        guard audioPort != 0 else { return }
        let port = audioPort
        audioPort = 0
        _ = rdx_viewer_session_release_audio_port(OpaquePointer(bitPattern: UInt(port)))
    }
}

@MainActor
final class SoundOutput {
    private let queue: DispatchQueue
    private let engine: SoundOutputEngine
    private var opGeneration: UInt64 = 0
    private var stopGeneration: UInt64 = 0
    private(set) var snapshot = SoundOutputSnapshot(
        hasPlaybackPort: false,
        isPlaybackRunning: false,
        isDuplexActive: false,
        canRecoverPlayback: false)

    var hasPlaybackPort: Bool { snapshot.hasPlaybackPort }
    var isPlaybackRunning: Bool { snapshot.isPlaybackRunning }
    var isDuplexActive: Bool { snapshot.isDuplexActive }
    var canRecoverPlayback: Bool { snapshot.canRecoverPlayback }

    init() {
        let queue = DispatchQueue(label: "dev.panicisreal.rdx.sound-unit", qos: .userInitiated)
        self.queue = queue
        self.engine = SoundOutputEngine(queue: queue)
        let onRecovered: @MainActor (SoundOutputSnapshot) -> Void = { [weak self] snap in
            self?.snapshot = snap
        }
        let engine = self.engine
        queue.async {
            engine.onRecovered = onRecovered
        }
    }

    func startPlayback(
        port: UInt64,
        deviceChanged: @escaping @MainActor (Bool) -> Void,
        completion: @escaping @MainActor (Bool, SoundOutputSnapshot) -> Void
    ) {
        opGeneration &+= 1
        let opGen = opGeneration
        let stopGen = stopGeneration
        let engine = self.engine
        queue.async {
            let started = engine.startPlayback(port: port, deviceChanged: deviceChanged)
            let snap = engine.snapshot()
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.stopGeneration == stopGen else { return }
                    if self.opGeneration == opGen {
                        self.snapshot = snap
                    }
                    completion(started, snap)
                }
            }
        }
    }

    func enableMicrophone(
        micPort: UInt64,
        inputDeviceID: UInt32,
        inputChanged: @escaping @MainActor (MicHardwareChange) -> Void,
        completion: @escaping @MainActor (Bool, SoundOutputSnapshot) -> Void
    ) {
        opGeneration &+= 1
        let opGen = opGeneration
        let engine = self.engine
        queue.async {
            let started = engine.enableMicrophone(
                micPort: micPort,
                inputDeviceID: inputDeviceID,
                inputChanged: inputChanged)
            let snap = engine.snapshot()
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.opGeneration == opGen else { return }
                    self.snapshot = snap
                    completion(started, snap)
                }
            }
        }
    }

    func disableMicrophone(completion: (@MainActor (Bool, SoundOutputSnapshot) -> Void)? = nil) {
        opGeneration &+= 1
        let opGen = opGeneration
        snapshot = SoundOutputSnapshot(
            hasPlaybackPort: snapshot.hasPlaybackPort,
            isPlaybackRunning: snapshot.isPlaybackRunning,
            isDuplexActive: false,
            canRecoverPlayback: snapshot.canRecoverPlayback)
        let engine = self.engine
        queue.async {
            let restored = engine.disableMicrophone()
            let snap = engine.snapshot()
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.opGeneration == opGen else { return }
                    self.snapshot = snap
                    completion?(restored, snap)
                }
            }
        }
    }

    func stop() {
        opGeneration &+= 1
        stopGeneration &+= 1
        snapshot = SoundOutputSnapshot(
            hasPlaybackPort: false,
            isPlaybackRunning: false,
            isDuplexActive: false,
            canRecoverPlayback: false)
        let engine = self.engine
        queue.async {
            engine.stop()
        }
    }

    deinit {
        let engine = self.engine
        queue.async {
            engine.stop()
        }
    }
}
