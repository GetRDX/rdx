import RDXCore

// The pill's Sound and Microphone controls and their popovers (the Direct audio design,
// §6.4 and §5.6; the Microphone forwarding design, §7.3 and §7.6): mute, volume, microphone
// toggle/Hold-to-Talk, live input level meter, input device picker, and status/setup notes,
// all in `rdx-words`' GUI-safe words through the core. None of these settings are persisted
// across sessions.

/// Shared Microphone popover section builder used by both owner (`SessionModel`) and guest
/// (`GuestMic`) windows so every label, mode, meter, device row, and remediation note matches.
enum MicPopover {
    static func canToggle(state: MicUiState) -> Bool {
        switch state {
        case .unavailable, .hostOff, .driverMissing, .disallowed:
            return false
        case .off, .starting, .active, .driverError, .paused,
             .permissionDenied, .noInputDevice, .turnedOffReconnect, .turnedOffInterrupted:
            return true
        }
    }

    /// Host or session states that stop an in-flight enable attempt when reported by `onMicState`.
    static func isHostOrSessionStop(_ state: MicUiState) -> Bool {
        switch state {
        case .unavailable, .hostOff, .driverMissing, .driverError, .paused, .disallowed,
             .turnedOffReconnect, .turnedOffInterrupted:
            return true
        case .off, .starting, .active, .permissionDenied, .noInputDevice:
            return false
        }
    }

    /// Whether a state read or `onMicState` event settles an in-flight `awaitingMicStart` attempt.
    static func settlesStart(current: MicUiState, eventState: MicUiState?) -> Bool {
        if current == .starting || current == .active
            || eventState == .starting || eventState == .active {
            return true
        }
        guard let eventState else { return false }
        return isHostOrSessionStop(current) || isHostOrSessionStop(eventState)
    }

    static func note(for state: MicUiState, hostName: String?) -> String? {
        if state == .driverMissing, let hostName, !hostName.isEmpty {
            return micHostDriverMissingOn(host: hostName)
        }
        return micNote(state: state)
    }

    static func levelPercent(_ level: Float) -> Int {
        guard level.isFinite else { return 0 }
        return Int((min(1, max(0, level)) * 100).rounded())
    }

    static func sections(
        state: MicUiState,
        mode: MicMode,
        level: Float,
        devices: [MicInputDevice],
        selectedDeviceID: String?,
        noiseSuppression: Bool,
        hostName: String?,
        showSkydiveTalk: Bool,
        setEnabled: @escaping (Bool) -> Void,
        setMode: @escaping (MicMode) -> Void,
        selectDevice: @escaping (String?) -> Void,
        setNoiseSuppression: @escaping (Bool) -> Void,
        triggerSkydiveTalk: (() -> Void)? = nil
    ) -> [MenuSection] {
        let words = Words.microphone
        let isOn = state == .starting || state == .active
        let isLive = isMicReadyForVoiceCommand(state: state)
        let toggleEnabled = canToggle(state: state)
        let onOff = isOn ? Words.quality.on : Words.quality.off

        let toggleRow: MenuRow
        if mode == .holdToTalk {
            toggleRow = MenuRow(
                id: "mic-toggle",
                title: words.holdToTalk,
                spoken: words.holdToTalk + ", " + onOff,
                style: .holdToTalk(isOn, setEnabled),
                isEnabled: toggleEnabled,
                perform: { setEnabled(!isOn) })
        } else {
            toggleRow = MenuRow(
                id: "mic-toggle",
                title: words.microphone,
                spoken: words.microphone + ", " + onOff,
                style: .toggle(isOn),
                isEnabled: toggleEnabled,
                perform: { setEnabled(!isOn) })
        }

        let percent = levelPercent(level)
        let meterRow = MenuRow(
            id: "mic-level",
            title: isLive ? words.micLive : words.micOff,
            spoken: words.microphone + ", " + qualityPercent(percent: UInt32(percent)),
            style: .meter(percent),
            isEnabled: isOn,
            perform: {})

        var mainRows = [toggleRow, meterRow]
        if showSkydiveTalk, toggleEnabled, let triggerSkydiveTalk {
            mainRows.append(MenuRow(
                id: "mic-skydive-talk",
                title: words.skydiveTalk,
                spoken: words.skydiveTalk,
                style: .button,
                isEnabled: true,
                closesPopover: true,
                perform: triggerSkydiveTalk))
        }

        var sections = [
            MenuSection(
                id: "microphone",
                heading: nil,
                note: note(for: state, hostName: hostName),
                rows: mainRows),
        ]

        let continuousRow = MenuRow(
            id: "mic-mode-continuous",
            title: words.continuous,
            spoken: words.continuous,
            style: .radio(mode == .toggle),
            perform: { setMode(.toggle) })
        let holdToTalkRow = MenuRow(
            id: "mic-mode-ptt",
            title: words.holdToTalk,
            spoken: words.holdToTalk,
            style: .radio(mode == .holdToTalk),
            perform: { setMode(.holdToTalk) })
        sections.append(MenuSection(
            id: "mic-mode",
            heading: words.micMode,
            note: nil,
            rows: [continuousRow, holdToTalkRow]))

        var deviceRows = [
            MenuRow(
                id: "mic-device-default",
                title: words.defaultInput,
                spoken: words.defaultInput,
                style: .radio(selectedDeviceID == nil),
                perform: { selectDevice(nil) }),
        ]
        for device in devices {
            let isSelected = selectedDeviceID == device.id
            deviceRows.append(MenuRow(
                id: "mic-device-\(device.id)",
                title: device.name,
                spoken: device.name,
                style: .radio(isSelected),
                perform: { selectDevice(device.id) }))
        }
        sections.append(MenuSection(
            id: "mic-device",
            heading: words.inputDevice,
            note: nil,
            rows: deviceRows))

        let nsOnOff = noiseSuppression ? Words.quality.on : Words.quality.off
        sections.append(MenuSection(
            id: "mic-filter",
            heading: nil,
            note: words.noiseSuppressionNote,
            rows: [
                MenuRow(
                    id: "mic-noise-suppression",
                    title: words.noiseSuppression,
                    spoken: words.noiseSuppression + ", " + nsOnOff,
                    style: .toggle(noiseSuppression),
                    perform: { setNoiseSuppression(!noiseSuppression) }),
            ]))

        return sections
    }
}

extension SessionModel {
    /// The host settled `audio` at admission.
    var isSoundSettled: Bool { features.contains("audio") }

    /// The Sound control is offered while a session that settled `audio` can still play: an
    /// ended or failed session has no sound to control.
    var hasSound: Bool { state.isRunning && isSoundSettled }

    /// The host settled `microphone` at admission.
    var isMicrophoneSettled: Bool { features.contains("microphone") }

    /// The Microphone control is offered while a running session settled `microphone` or holds
    /// any non-`Unavailable` state — keeping it visible with `DriverMissing` setup wording.
    var hasMicrophone: Bool { state.isRunning && (isMicrophoneSettled || mic != .unavailable) }

    var soundSections: [MenuSection] {
        let words = Words.sound
        let isMuted = self.isMuted
        let onOff = isMuted ? Words.quality.on : Words.quality.off
        let mute = MenuRow(id: "mute", title: words.mute, spoken: words.mute + ", " + onOff, style: .toggle(isMuted),
                           perform: { [weak actions] in actions?.setMuted(!isMuted) })
        let percent = Int((min(1, max(0, volume)) * 100).rounded())
        let text = qualityPercent(percent: UInt32(percent))
        let slider = SliderRow(
            value: Double(percent), range: 0...100, step: 5, valueText: text, ends: nil,
            set: { [weak actions] value in actions?.setVolume(min(1, max(0, value / 100))) })
        let volume = MenuRow(id: "volume", title: words.volume, spoken: words.volume + ", " + text,
                             style: .slider(slider), perform: {})
        return [MenuSection(id: "sound", heading: nil, note: soundNote(state: audio), rows: [mute, volume])]
    }

    var microphoneSections: [MenuSection] {
        MicPopover.sections(
            state: mic,
            mode: micMode,
            level: micLevel,
            devices: micDevices,
            selectedDeviceID: selectedMicDeviceID,
            noiseSuppression: isMicNoiseSuppressionOn,
            hostName: hostName,
            showSkydiveTalk: hostPlatform == .macos,
            setEnabled: { [weak actions] enabled in actions?.setMicEnabled(enabled) },
            setMode: { [weak actions] mode in actions?.setMicMode(mode) },
            selectDevice: { [weak actions] uid in actions?.selectMicDevice(uid) },
            setNoiseSuppression: { [weak actions] enabled in actions?.setMicNoiseSuppression(enabled) },
            triggerSkydiveTalk: { [weak actions] in actions?.triggerSkydiveVoiceCommand() })
    }
}
