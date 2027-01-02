import RDXCore
@testable import RDXApp

/// Stands where the window stands for the model: it records what the chrome asked of it.
@MainActor
final class ChromeActionsRecorder: SessionActions {
    var asked: [QualitySettings] = []
    var dismissed: [NoticeScope] = []
    var popovers: [PillPopover?] = []
    var muted: [Bool] = []
    var volumes: [Double] = []
    var micEnabled: [Bool] = []
    var micModes: [MicMode] = []
    var selectedMicDevices: [String?] = []
    var micNoiseSuppressions: [Bool] = []
    var skydiveTriggers = 0
    var selectedDisplays: [UInt8] = []
    var clipboardSyncs: [Bool] = []
    var scaleModes: [ScaleMode] = []

    func setQuality(_ settings: QualitySettings) { asked.append(settings) }
    func dismissNotice(_ scope: NoticeScope) { dismissed.append(scope) }
    func popoverChanged(_ popover: PillPopover?) { popovers.append(popover) }
    func setMuted(_ isMuted: Bool) { muted.append(isMuted) }
    func setVolume(_ volume: Double) { volumes.append(volume) }
    func setMicEnabled(_ isEnabled: Bool) { micEnabled.append(isEnabled) }
    func setMicMode(_ mode: MicMode) { micModes.append(mode) }
    func selectMicDevice(_ uid: String?) { selectedMicDevices.append(uid) }
    func setMicNoiseSuppression(_ isEnabled: Bool) { micNoiseSuppressions.append(isEnabled) }
    func triggerSkydiveVoiceCommand() { skydiveTriggers += 1 }
    func selectDisplay(id: UInt8) { selectedDisplays.append(id) }

    func setSwap(_ isOn: Bool) {}
    func setPointerMode(_ mode: CursorMode) {}
    func sendKeys(_ item: SendKeysItem) {}
    func setLatched(_ modifier: LatchedModifier, _ isOn: Bool) {}
    func setClipboardSync(_ isOn: Bool) { clipboardSyncs.append(isOn) }
    func clipboardCancel() {}
    func clipboardAllowAccess() {}
    func setMediaInsideTailscale(_ isOn: Bool) {}
    func setStatistics(_ isOn: Bool) {}
    func copyDiagnostics() {}
    func toggleFullscreen() {}
    func disconnect() {}
    func returnToDesktop() {}
    func dismissToast() {}
    func agentControl() {}
    func setScaleMode(_ mode: ScaleMode) { scaleModes.append(mode) }
}
