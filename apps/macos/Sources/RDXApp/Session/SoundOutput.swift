import AVFoundation
import CoreAudio
import Foundation
import RDXAudio

/// One local macOS microphone capture device listed in the Microphone popover.
struct MicInputDevice: Identifiable, Equatable {
    /// Stable CoreAudio device UID (`kAudioDevicePropertyDeviceUID`).
    let id: String
    /// User-visible CoreAudio device name (`kAudioObjectPropertyName`).
    let name: String
    /// CoreAudio `AudioDeviceID` passed to `kAudioOutputUnitProperty_CurrentDevice`.
    let deviceID: UInt32
}

/// Hardware input change reported by an active duplex VoiceProcessingIO unit.
struct MicHardwareChange: Equatable {
    /// Whether the system currently has a usable default input device.
    let hasInput: Bool
    /// True when an explicitly chosen input device disappeared from the system.
    let selectedLost: Bool
    /// True when the system default input device changed.
    let defaultChanged: Bool
}

/// Microphone TCC permission check and explicit user-initiated request.
/// Never called on connect, never in doctor, and never on reconnect: only when the user
/// explicitly turns the microphone on.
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

/// Read-only CoreAudio input device catalog (never opens capture devices or prompts TCC).
enum AudioInputDevices {
    /// Prefix of RDX's own host HAL virtual microphones, excluded from the viewer capture list
    /// to prevent accidental local self-loopback when hosting and viewing on the same Mac.
    private static let rdxVirtualMicUIDPrefix = "dev.panicisreal.rdx.mic."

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

    /// Resolves `uid` to its current `AudioDeviceID` (`0` for system default when `uid == nil`),
    /// or `nil` when an explicitly chosen device is no longer present.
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

/// Observes macOS CoreAudio hardware device list and default input device changes so the
/// Microphone popover stays up to date even while the microphone is OFF.
final class AudioInputMonitor {
    private let queue = DispatchQueue(label: "dev.panicisreal.rdx.mic-devices")
    private var devicesListener: AudioObjectPropertyListenerBlock?
    private var defaultInputListener: AudioObjectPropertyListenerBlock?
    private var onChange: (@MainActor () -> Void)?

    init(onChange: @escaping @MainActor () -> Void) {
        self.onChange = onChange
        let notify: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            DispatchQueue.main.async { [weak self] in self?.onChange?() }
        }
        var devicesAddr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        if AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &devicesAddr, queue, notify) == noErr {
            devicesListener = notify
        }
        var defaultAddr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultInputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        if AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &defaultAddr, queue, notify) == noErr {
            defaultInputListener = notify
        }
    }

    func stop() {
        onChange = nil
        if let listener = devicesListener {
            devicesListener = nil
            var addr = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDevices,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain)
            AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, queue, listener)
        }
        if let listener = defaultInputListener {
            defaultInputListener = nil
            var addr = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDefaultInputDevice,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain)
            AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, queue, listener)
        }
        queue.sync {}
    }

    deinit { stop() }
}

/// Where one output's notices of device changes go. The C side holds it unretained,
/// and the output keeps it until its unit is stopped, after which none arrives.
private final class SoundOutputEvents {
    /// Read and cleared on the main queue only.
    var outputChanged: (@MainActor (Bool) -> Void)?
    var inputChanged: (@MainActor (MicHardwareChange) -> Void)?

    func deviceChanged(hasOutput: Bool) {
        DispatchQueue.main.async { [weak self] in self?.outputChanged?(hasOutput) }
    }

    func inputDeviceChanged(_ change: MicHardwareChange) {
        DispatchQueue.main.async { [weak self] in self?.inputChanged?(change) }
    }
}

/// A session's macOS audio unit:
/// - Mic OFF (default): output-only AUHAL (`kAudioUnitSubType_DefaultOutput`) preserving AirPods
///   stereo A2DP with no orange microphone indicator.
/// - Mic ON: single duplex `kAudioUnitSubType_VoiceProcessingIO` rendering host playback on Bus 0
///   and capturing 48 kHz mono float32 on Bus 1 into the viewer core's lock-free capture port.
///
/// Made, told and stopped on the main thread. The window stops it before letting go of its
/// session: the unit is stopped and disposed of first, then input and output ports are released.
final class SoundOutput {
    private var audioPort: UInt64
    private var micPort: UInt64 = 0
    private let events = SoundOutputEvents()
    private var unit: OpaquePointer?
    private(set) var isDuplexActive = false
    /// Fallback CoreAudio listeners installed only when restarting output-only AUHAL fails
    /// (e.g. output device temporarily gone), so playback recovers once an output device returns.
    private var recoveryQueue: DispatchQueue?
    private var recoveryDefaultOutputListener: AudioObjectPropertyListenerBlock?
    private var recoveryDevicesListener: AudioObjectPropertyListenerBlock?

    /// Whether this controller owns a playback audio port (`audio` settled).
    var hasPlaybackPort: Bool { audioPort != 0 }
    /// Whether an active CoreAudio unit is currently rendering playback for `audioPort`.
    var isPlaybackRunning: Bool { unit != nil && audioPort != 0 }
    /// Whether playback is either running now or observing CoreAudio for an output device to return.
    var canRecoverPlayback: Bool {
        isPlaybackRunning || recoveryDefaultOutputListener != nil || recoveryDevicesListener != nil
    }

    /// Starts the output-only unit over `port`, a port of `ViewerSession.audioPort()` or
    /// `GuestSession.audioPort()` that this output owns from here on. Nil when the unit could
    /// not start; the port has been given back.
    init?(port: UInt64, deviceChanged: @escaping @MainActor (Bool) -> Void) {
        self.audioPort = port
        guard port != 0 else { return nil }
        events.outputChanged = deviceChanged
        guard startOutputOnly() else {
            events.outputChanged = nil
            releaseAudioPort()
            return nil
        }
    }

    /// Starts duplex VoiceProcessingIO for a session without host sound (`audioPort == 0`).
    /// Takes ownership of `micPort`; releases it immediately if startup fails.
    init?(micPort: UInt64, inputDeviceID: UInt32, inputChanged: @escaping @MainActor (MicHardwareChange) -> Void) {
        self.audioPort = 0
        guard micPort != 0 else { return nil }
        guard enableMicrophone(micPort: micPort, inputDeviceID: inputDeviceID, inputChanged: inputChanged) else {
            return nil
        }
    }

    /// Switches cleanly to a single duplex VoiceProcessingIO unit capturing from `inputDeviceID`
    /// (`0` = system default input) into `micPort` while rendering `audioPort` (if present).
    /// Takes ownership of `micPort`. If duplex startup fails, releases `micPort`, restores
    /// output-only AUHAL (when `audioPort != 0`), and returns `false`.
    @discardableResult
    func enableMicrophone(
        micPort: UInt64,
        inputDeviceID: UInt32,
        inputChanged: @escaping @MainActor (MicHardwareChange) -> Void
    ) -> Bool {
        guard let inputSession = OpaquePointer(bitPattern: UInt(micPort)) else { return false }
        let outputSession = audioPort == 0 ? nil : OpaquePointer(bitPattern: UInt(audioPort))

        // Stop any running AUHAL, recovery listeners, or previous duplex VPIO unit first.
        stopOutputRecoveryMonitor()
        stopUnitOnly()
        releaseMicPort()

        events.inputChanged = inputChanged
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
            events.inputChanged = nil
            _ = rdx_viewer_session_release_audio_input_port(inputSession)
            isDuplexActive = false
            // Restore output-only playback when present; if AUHAL cannot restart, install recovery
            // listeners and leave `isPlaybackRunning == false` so the caller notifies the core.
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

    /// Stops duplex VoiceProcessingIO, releases the capture port, and restores output-only AUHAL
    /// (if this session has playback sound) so AirPods return to stereo A2DP with no orange dot.
    /// Returns `true` when playback is running (or absent), or `false` when output-only AUHAL
    /// failed to restart (caller must report `.stopped` / `.failed` to the core).
    func disableMicrophone() -> Bool {
        guard isDuplexActive else { return !hasPlaybackPort || isPlaybackRunning }
        events.inputChanged = nil
        stopUnitOnly()
        releaseMicPort()
        isDuplexActive = false
        return restoreOutputOnly()
    }

    /// Stops and disposes of the unit, then gives back both capture and playback ports.
    /// Once only; later calls do nothing.
    func stop() {
        events.outputChanged = nil
        events.inputChanged = nil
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
        guard audioPort != 0, recoveryQueue == nil else { return }
        let queue = DispatchQueue(label: "dev.panicisreal.rdx.sound-recovery")
        let retry: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            DispatchQueue.main.async { [weak self] in self?.retryOutputRecovery() }
        }
        recoveryDefaultOutputListener = addSystemListener(
            selector: kAudioHardwarePropertyDefaultOutputDevice, queue: queue, block: retry)
        recoveryDevicesListener = addSystemListener(
            selector: kAudioHardwarePropertyDevices, queue: queue, block: retry)
        if recoveryDefaultOutputListener != nil || recoveryDevicesListener != nil {
            recoveryQueue = queue
        }
    }

    private func stopOutputRecoveryMonitor() {
        guard let queue = recoveryQueue else { return }
        recoveryQueue = nil
        removeSystemListener(
            &recoveryDefaultOutputListener, selector: kAudioHardwarePropertyDefaultOutputDevice, queue: queue)
        removeSystemListener(
            &recoveryDevicesListener, selector: kAudioHardwarePropertyDevices, queue: queue)
        queue.sync {}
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

    @MainActor
    private func retryOutputRecovery() {
        guard unit == nil, audioPort != 0, !isDuplexActive else { return }
        guard startOutputOnly() else { return }
        stopOutputRecoveryMonitor()
        events.outputChanged?(true)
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

    /// A window that is gone without stopping its output leaves no unit running or port leaked.
    deinit { stop() }
}
