import AppKit
import XCTest
import RDXCore
@testable import RDXApp

/// The pill's Sound control and its popover (decision h of step 4; the Direct audio design,
/// §6.4 and §5.6): offered only while a session that settled `audio` runs, mute and volume
/// asked of the window, and one line from the session's sound state in the core's words. No
/// session starts and no output device opens.
@MainActor
final class SoundControlsTests: XCTestCase {
    private func model(features: [String] = ["input", "audio"], audio: AudioState = .playing)
        -> (SessionModel, ChromeActionsRecorder) {
        let model = SessionModel()
        let recorder = ChromeActionsRecorder()
        model.actions = recorder
        model.state = .presenting
        model.features = features
        model.audio = audio
        return (model, recorder)
    }

    private func rows(_ model: SessionModel) -> [String: MenuRow] {
        Dictionary(uniqueKeysWithValues: model.sections(for: .sound).flatMap(\.rows).map { ($0.id, $0) })
    }

    private func note(_ model: SessionModel) -> String? {
        model.sections(for: .sound).compactMap(\.note).first
    }

    func testTheSoundControlIsInThePillOnlyWhileASessionThatSettledAudioRuns() throws {
        let (silent, _) = model(features: ["input", "clipboard"])
        XCTAssertFalse(silent.pillItems.contains { $0.kind == .sound }, "the host did not answer audio")

        let (sounding, _) = model()
        let sound = try XCTUnwrap(sounding.pillItems.first { $0.kind == .sound })
        XCTAssertEqual(sound.spoken, pillLabel(control: .sound, isOn: false))
        XCTAssertEqual(sound.kind.popover, .sound)

        sounding.state = .ended(reason: .hostEnded)
        XCTAssertFalse(sounding.pillItems.contains { $0.kind == .sound }, "an ended session plays nothing")
    }

    func testMuteIsAskedOfTheWindowAndShowsWhatTheSessionHolds() throws {
        let (model, recorder) = model()
        let mute = try XCTUnwrap(rows(model)["mute"])
        guard case .toggle(let isOn) = mute.style else { return XCTFail("a toggle") }
        XCTAssertFalse(isOn, "a session starts unmuted")
        XCTAssertEqual(mute.title, soundWords().mute)
        mute.perform()
        XCTAssertEqual(recorder.muted, [true])

        model.isMuted = true
        let muted = try XCTUnwrap(rows(model)["mute"])
        guard case .toggle(true) = muted.style else { return XCTFail("shown muted") }
        XCTAssertEqual(muted.spoken, soundWords().mute + ", " + qualityWords().on)
        muted.perform()
        XCTAssertEqual(recorder.muted, [true, false])
    }

    func testTheVolumeSliderRunsFromNothingToFullAndAsksForAGain() throws {
        let (model, recorder) = model()
        let row = try XCTUnwrap(rows(model)["volume"])
        guard case .slider(let full) = row.style else { return XCTFail("a slider") }
        XCTAssertEqual(full.range, 0...100)
        XCTAssertEqual(full.value, 100, "a session starts at full volume")
        XCTAssertEqual(full.valueText, qualityPercent(percent: 100))
        XCTAssertEqual(row.title, soundWords().volume)

        full.set(40)
        full.set(150)
        XCTAssertEqual(recorder.volumes, [0.4, 1], "a linear gain from 0 to 1")

        model.volume = 0.4
        guard case .slider(let lower)? = rows(model)["volume"]?.style else { return XCTFail("a slider") }
        XCTAssertEqual(lower.value, 40)
        XCTAssertEqual(lower.valueText, qualityPercent(percent: 40))
    }

    /// The line is the core's (`soundNote`, whose every state its own test words): the host's
    /// two states read the spec's sentences, sound that plays or a silent host read nothing,
    /// and mute and volume stay usable whatever the state.
    func testThePopoverSaysWhyNothingPlays() {
        let said: [(AudioState, String?)] = [
            (.hostOff, "The host has turned sound sharing off."),
            (.hostPaused, "Sound is paused for a slow connection."),
            (.playing, nil),
            (.idle, nil),
        ]
        for (state, sentence) in said {
            let (model, _) = model(audio: state)
            XCTAssertEqual(note(model), sentence, "\(state)")
            XCTAssertTrue(rows(model).values.allSatisfy(\.isEnabled), "\(state)")
        }
    }

    // MARK: Microphone

    private func micRows(_ model: SessionModel) -> [String: MenuRow] {
        Dictionary(uniqueKeysWithValues: model.sections(for: .microphone).flatMap(\.rows).map { ($0.id, $0) })
    }

    private func micSectionNote(_ model: SessionModel) -> String? {
        model.sections(for: .microphone).compactMap(\.note).first
    }

    func testTheMicrophoneControlStandsBesideSoundRemainsVisibleOnDriverMissingAndHidesOnEnd() throws {
        let (withoutMic, _) = model(features: ["input", "audio"])
        XCTAssertFalse(withoutMic.pillItems.contains { $0.kind == .microphone })

        let (withMic, _) = model(features: ["input", "audio", "microphone"])
        withMic.mic = .off
        let kinds = withMic.pillItems.map(\.kind)
        let soundIndex = try XCTUnwrap(kinds.firstIndex(of: .sound))
        let micIndex = try XCTUnwrap(kinds.firstIndex(of: .microphone))
        XCTAssertEqual(micIndex, soundIndex + 1, "microphone stands immediately beside sound")

        let offItem = try XCTUnwrap(withMic.pillItems.first { $0.kind == .microphone })
        XCTAssertEqual(offItem.symbol, "mic.slash.fill")
        XCTAssertFalse(offItem.isLive)
        XCTAssertEqual(offItem.kind.popover, .microphone)

        // DriverMissing keeps the control visible with amber styling, disabled toggle, and GUI-safe note.
        withMic.mic = .driverMissing
        withMic.hostName = "Studio Mac"
        let missingItem = try XCTUnwrap(withMic.pillItems.first { $0.kind == .microphone })
        XCTAssertTrue(missingItem.isAmber)
        XCTAssertFalse(missingItem.isLive)
        let missingToggle = try XCTUnwrap(micRows(withMic)["mic-toggle"])
        XCTAssertFalse(missingToggle.isEnabled)
        let missingNote = try XCTUnwrap(micSectionNote(withMic))
        XCTAssertEqual(missingNote, micHostDriverMissingOn(host: "Studio Mac"))
        XCTAssertFalse(missingNote.contains("rdx "), "GUI wording must never contain CLI commands")
        XCTAssertFalse(missingNote.contains("--"), "GUI wording must never contain CLI flags")

        // Live active state shows red live mic styling.
        withMic.mic = .active
        let liveItem = try XCTUnwrap(withMic.pillItems.first { $0.kind == .microphone })
        XCTAssertEqual(liveItem.symbol, "mic.fill")
        XCTAssertTrue(liveItem.isLive)
        XCTAssertFalse(liveItem.isAmber)
        XCTAssertEqual(liveItem.spoken, pillLabel(control: .microphone, isOn: true))

        // Session end removes the microphone control.
        withMic.state = .ended(reason: .hostEnded)
        XCTAssertFalse(withMic.pillItems.contains { $0.kind == .microphone })
    }

    func testTheMicrophonePopoverControlsToggleHoldToTalkMeterDevicesAndSkydiveTalk() throws {
        let (model, recorder) = model(features: ["input", "audio", "microphone"])
        model.hostPlatform = .macos
        model.mic = .off
        model.micDevices = [
            MicInputDevice(id: "uid-usb", name: "USB Studio Mic", deviceID: 42),
            MicInputDevice(id: "uid-mac", name: "Built-in Microphone", deviceID: 7),
        ]

        // Toggle in Continuous mode.
        let toggle = try XCTUnwrap(micRows(model)["mic-toggle"])
        guard case .toggle(false) = toggle.style else { return XCTFail("expected off toggle") }
        XCTAssertTrue(toggle.isEnabled)
        toggle.perform()
        XCTAssertEqual(recorder.micEnabled, [true])

        // Mode switch to Hold-to-Talk updates the primary row to a hold-to-talk control.
        let pttMode = try XCTUnwrap(micRows(model)["mic-mode-ptt"])
        pttMode.perform()
        XCTAssertEqual(recorder.micModes, [.holdToTalk])
        model.micMode = .holdToTalk
        guard case .holdToTalk(false, let setHeld)? = micRows(model)["mic-toggle"]?.style else {
            return XCTFail("expected hold-to-talk row")
        }
        setHeld(true)
        setHeld(false)
        XCTAssertEqual(recorder.micEnabled, [true, true, false])

        // Live meter clamps level into 0...100 and reflects active status.
        model.mic = .active
        model.micLevel = 0.64
        let meter = try XCTUnwrap(micRows(model)["mic-level"])
        guard case .meter(64) = meter.style else { return XCTFail("expected 64% meter") }
        XCTAssertEqual(meter.title, microphoneWords().micLive)
        XCTAssertTrue(meter.isEnabled)

        // Device selection passes explicit UID or nil for System default.
        try XCTUnwrap(micRows(model)["mic-device-uid-usb"]).perform()
        try XCTUnwrap(micRows(model)["mic-device-default"]).perform()
        XCTAssertEqual(recorder.selectedMicDevices, ["uid-usb", nil])

        // Noise suppression toggle defaults off on macOS and flips live when chosen.
        let nsRow = try XCTUnwrap(micRows(model)["mic-noise-suppression"])
        guard case .toggle(false) = nsRow.style else { return XCTFail("expected off noise suppression toggle") }
        nsRow.perform()
        XCTAssertEqual(recorder.micNoiseSuppressions, [true])

        // 1-tap Skydive Talk button is offered on macOS hosts and hidden on non-macOS hosts.
        let talk = try XCTUnwrap(micRows(model)["mic-skydive-talk"])
        XCTAssertTrue(talk.closesPopover)
        talk.perform()
        XCTAssertEqual(recorder.skydiveTriggers, 1)

        model.hostPlatform = .linux
        XCTAssertNil(micRows(model)["mic-skydive-talk"])
    }

    func testTheAnchorAccessibilityLabelReflectsLiveMicState() {
        let anchor = PillAnchorView()
        XCTAssertFalse(anchor.isMicActive)
        XCTAssertEqual(anchor.accessibilityLabel(), pillAnchorLabel())

        anchor.setMicActive(true)
        XCTAssertTrue(anchor.isMicActive)
        XCTAssertEqual(anchor.accessibilityLabel(), pillAnchorLabel() + ", " + microphoneWords().micLive)

        anchor.setMicActive(false)
        XCTAssertFalse(anchor.isMicActive)
        XCTAssertEqual(anchor.accessibilityLabel(), pillAnchorLabel())
    }

    func testGuestMicVisibilityLiveIndicatorAndDriverMissingNote() throws {
        let sound = GuestSound()
        let guestMic = GuestMic(host: "Studio Mac", sound: sound)
        XCTAssertFalse(guestMic.isShown)
        XCTAssertFalse(guestMic.isLive)

        guestMic.changed(.driverMissing)
        XCTAssertTrue(guestMic.isShown)
        XCTAssertTrue(guestMic.isAmber)
        XCTAssertFalse(guestMic.isLive)
        let missingNote = try XCTUnwrap(guestMic.sections.compactMap(\.note).first)
        XCTAssertEqual(missingNote, micHostDriverMissingOn(host: "Studio Mac"))
        XCTAssertFalse(missingNote.contains("rdx "))

        guestMic.changed(.starting)
        XCTAssertFalse(guestMic.isLive, "Starting must not report live before host confirms Active")

        guestMic.changed(.active)
        XCTAssertTrue(guestMic.isLive)
        XCTAssertFalse(guestMic.isAmber)

        guestMic.stop()
        XCTAssertFalse(guestMic.isShown)
        XCTAssertFalse(guestMic.isLive)
    }

    func testExplicitMicDeviceResolutionNeverFallsBackToDefaultAndStartSettlementHandlesRetries() {
        let devices = [
            MicInputDevice(id: "uid-usb", name: "USB Mic", deviceID: 42),
            MicInputDevice(id: "uid-builtin", name: "Built-in Mic", deviceID: 7),
        ]
        XCTAssertEqual(AudioInputDevices.resolve(uid: nil, in: devices), 0)
        XCTAssertEqual(AudioInputDevices.resolve(uid: "uid-usb", in: devices), 42)
        XCTAssertNil(
            AudioInputDevices.resolve(uid: "uid-unplugged", in: devices),
            "missing explicit device must return nil rather than falling back to default deviceID 0"
        )

        // Pre-enable non-event read of .off or .paused must keep awaitingMicStart armed.
        XCTAssertFalse(MicPopover.settlesStart(current: .off, eventState: nil))
        XCTAssertFalse(MicPopover.settlesStart(current: .paused, eventState: nil))
        // Core .starting/.active (even if coalesced into .off by the time main queue runs) settles start.
        XCTAssertTrue(MicPopover.settlesStart(current: .starting, eventState: nil))
        XCTAssertTrue(MicPopover.settlesStart(current: .off, eventState: .starting))
        // Host re-refusal event settles start so VPIO disarms instead of wedging in .starting.
        XCTAssertTrue(MicPopover.settlesStart(current: .paused, eventState: .paused))
        XCTAssertTrue(MicPopover.settlesStart(current: .driverError, eventState: .driverError))
    }

    private func makeSessionWindow() throws -> SessionWindow {
        _ = NSApplication.shared
        guard case .run(let command) = try AppArguments.parse(["--lan", "192.0.2.1"]) else {
            throw XCTSkip("expected a session command")
        }
        return SessionWindow(command: command)
    }

    private func hostDisplay(_ id: UInt8) -> HostDisplay {
        HostDisplay(
            id: id, isMain: id == 1, isBuiltin: id == 1, isMirrored: false, isSelectable: true,
            pixelWidth: 2560, pixelHeight: 1440, scalePercent: 200, x: Int32(id) * 1280, y: 0,
            width: 1280, height: 720, refreshHz: 60, rotationQuarters: 0
        )
    }

    /// Selecting the already-current display is a core no-op (`DisplayCell::select` returns
    /// `Ok(false)` without calling `mic.force_off`), so `SessionWindow` must keep active mic
    /// state intact and only disarm local mic when a switch actually starts.
    func testSelectingAlreadyCurrentDisplayKeepsActiveMicIntactWhileRealSwitchDisarmsIt() throws {
        let window = try makeSessionWindow()
        defer { window.received(.ended(reason: .closed)) }

        window.received(.presenting)
        window.model.features = ["input", "audio", "microphone"]
        window.model.mic = .active
        window.model.micLevel = 0.5

        var list = DisplayList(
            availability: .available,
            current: 1,
            switching: false,
            displays: [hostDisplay(1), hostDisplay(2)]
        )
        let select: (UInt8) throws -> Void = { id in
            if list.current == id && !list.switching {
                return
            }
            list.switching = true
        }

        // Selecting the already-current display must NOT disarm local mic or flip UI to `.off`.
        window.performDisplaySelection(id: 1, displays: { list }, select: select)
        XCTAssertEqual(window.model.mic, .active)
        XCTAssertEqual(window.model.micLevel, 0.5, accuracy: 0.0001)
        XCTAssertFalse(list.switching)

        // HostUnsupported error must also leave active mic untouched and show the unsupported toast.
        window.performDisplaySelection(
            id: 2,
            displays: { list },
            select: { _ in throw DisplayError.HostUnsupported }
        )
        XCTAssertEqual(window.model.mic, .active)
        XCTAssertEqual(window.model.micLevel, 0.5, accuracy: 0.0001)
        XCTAssertEqual(window.model.toast?.message, Words.display.unsupported)

        // Switching to a different display starts a switch and immediately disarms local mic + UI.
        window.performDisplaySelection(id: 2, displays: { list }, select: select)
        XCTAssertTrue(list.switching)
        XCTAssertEqual(window.model.mic, .off)
        XCTAssertEqual(window.model.micLevel, 0, accuracy: 0.0001)
        XCTAssertFalse(window.model.isMicActiveIndicatorShown)
    }

    /// Entering `.recovering` must clear a stale `.starting` UI state (from a raced activation
    /// whose `setMicEnabled(true)` was silently dropped during recovery) while preserving an
    /// already-delivered `.turnedOffReconnect` notice.
    func testRecoveringClearsStaleStartingMicStateWhilePreservingReconnectNotice() throws {
        let window = try makeSessionWindow()
        defer { window.received(.ended(reason: .closed)) }

        window.received(.presenting)
        window.model.features = ["input", "audio", "microphone"]
        window.model.mic = .starting
        window.model.micLevel = 0.4

        window.received(.recovering(reason: .livenessTimeout))
        XCTAssertEqual(window.model.mic, .off)
        XCTAssertEqual(window.model.micLevel, 0, accuracy: 0.0001)
        XCTAssertFalse(window.model.isMicActiveIndicatorShown)

        // If core already surfaced `.turnedOffReconnect`, `.recovering` must preserve it.
        window.received(.presenting)
        window.model.mic = .turnedOffReconnect
        window.received(.recovering(reason: .livenessTimeout))
        XCTAssertEqual(window.model.mic, .turnedOffReconnect)
    }
}
