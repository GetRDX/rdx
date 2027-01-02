import XCTest
import RDXCore
@testable import RDXApp

@MainActor
final class SessionModelTests: XCTestCase {
    private func rows(_ model: SessionModel, _ popover: PillPopover) -> [String: MenuRow] {
        Dictionary(uniqueKeysWithValues: model.sections(for: popover).flatMap(\.rows).map { ($0.id, $0) })
    }

    func testThePathControlShowsOnlyItsWordAndSpeaksItWithTheLabel() throws {
        let model = SessionModel()
        let unknown = try XCTUnwrap(model.pillItems.first { $0.kind == .path })
        XCTAssertNil(unknown.text, "no attempt has a path yet")
        XCTAssertFalse(unknown.isAmber)

        model.path = PathInfo(word: .relayed, sentence: "A sentence.")
        let relayed = try XCTUnwrap(model.pillItems.first { $0.kind == .path })
        XCTAssertEqual(relayed.text, "Relayed")
        XCTAssertTrue(relayed.isAmber)
        XCTAssertEqual(relayed.spoken, pillLabel(control: .path, isOn: false)! + ", Relayed")
        XCTAssertEqual(model.sections(for: .path).first?.note, "A sentence.")
    }

    /// One application's window says in words that its way out ends the stream; a desktop's
    /// stays the icon it was.
    func testTheWayOutOfOneApplicationsWindowSaysEndStream() throws {
        let model = SessionModel()
        let desktop = try XCTUnwrap(model.pillItems.first { $0.kind == .disconnect })
        XCTAssertNil(desktop.text)
        XCTAssertEqual(desktop.spoken, "Disconnect")
        model.isAppStream = true
        let stream = try XCTUnwrap(model.pillItems.first { $0.kind == .disconnect })
        XCTAssertEqual(stream.text, "End stream")
        XCTAssertEqual(stream.spoken, "End stream")
    }

    /// The headed agent's control leads the pill while an agent drives the window, and says
    /// what the agent does and the one press that undoes it, in the core's words.
    func testTheAgentControlLeadsThePillOnlyWhileAnAgentDrivesTheWindow() throws {
        let model = SessionModel()
        XCTAssertFalse(model.pillItems.contains { $0.kind == .agent })
        model.agent = .controlling
        let controlling = try XCTUnwrap(model.pillItems.first)
        XCTAssertEqual(controlling.kind, .agent)
        XCTAssertEqual(controlling.text, "Agent controlling")
        XCTAssertEqual(controlling.action, "Stop")
        XCTAssertEqual(controlling.spoken, "Agent controlling, Stop")
        model.agent = .paused
        let paused = try XCTUnwrap(model.pillItems.first)
        XCTAssertEqual(paused.kind, .agent)
        XCTAssertEqual(paused.text, "Paused")
        XCTAssertEqual(paused.action, "Resume")
        XCTAssertEqual(paused.spoken, "Paused, Resume")
        XCTAssertNil(PillKind.agent.popover, "a press acts at once")
    }

    func testTheClipboardControlNeedsTheHostsFeatureAndAClipboardOfThisComputer() {
        let model = SessionModel()
        func hasClipboardControl() -> Bool { model.pillItems.contains { $0.kind == .clipboard } }
        model.features = ["input", "clipboard"]
        XCTAssertFalse(hasClipboardControl(), "this computer offered none")
        model.hasClipboardService = true
        XCTAssertTrue(hasClipboardControl())
        model.features = ["input"]
        XCTAssertFalse(hasClipboardControl(), "the host did not answer clipboard")
    }

    func testASettingThatWasNotSavedIsSaidInThePopoversThatHoldASetting() {
        let model = SessionModel()
        func unsaved(_ popover: PillPopover) -> String? {
            model.sections(for: popover).first { $0.id == "unsaved" }?.note
        }
        let holding: [PillPopover] = [.path, .quality, .keyboard, .microphone]
        for popover in holding { XCTAssertNil(unsaved(popover)) }
        model.isSettingsUnsaved = true
        for popover in holding { XCTAssertEqual(unsaved(popover), "The viewer settings could not be saved.") }
        XCTAssertNil(unsaved(.clipboard), "the clipboard menu holds no setting")
        XCTAssertNil(unsaved(.sound), "mute and volume are the session's and never saved")
    }

    func testTheSwapRowIsOfferedOnlyWhereTheSessionOffersIt() {
        let model = SessionModel()
        XCTAssertNil(rows(model, .keyboard)["swap"])
        model.isSwapOffered = true
        XCTAssertNotNil(rows(model, .keyboard)["swap"])
    }

    func testPointerChoicesNeedTheHostsCursorFeatureAndOtherwiseSayWhoDrawsIt() {
        let model = SessionModel()
        XCTAssertNil(rows(model, .keyboard)["local"])
        XCTAssertNotNil(model.sections(for: .keyboard).first?.note, "this host draws its own cursor")
        model.features = ["cursor"]
        model.pointerMode = .remote
        let pointer = rows(model, .keyboard)
        guard case .radio(let local)? = pointer["local"]?.style, case .radio(let remote)? = pointer["remote"]?.style else {
            return XCTFail("two pointer choices")
        }
        XCTAssertFalse(local)
        XCTAssertTrue(remote)
    }

    func testSendKeysListTheHostsKeysOnceTheHostIsKnown() {
        let model = SessionModel()
        XCTAssertTrue(rows(model, .keyboard).keys.allSatisfy { !$0.hasPrefix("keys-") })
        model.hostPlatform = .windows
        XCTAssertFalse(rows(model, .keyboard).keys.filter { $0.hasPrefix("keys-") }.isEmpty)
        let windows = rows(model, .keyboard).keys.filter { $0.hasPrefix("keys-") }
        model.hostPlatform = .macos
        XCTAssertNotEqual(Set(rows(model, .keyboard).keys.filter { $0.hasPrefix("keys-") }), Set(windows))
    }

    func testAClipboardActionUnderWayOffersCancelAndAMissingAccessOffersToAllowIt() {
        let model = SessionModel()
        var clipboard = rows(model, .clipboard)
        XCTAssertNotNil(clipboard["sync"])
        XCTAssertNil(clipboard["cancel"])
        XCTAssertNil(clipboard["access"])

        model.clipboard.apply(.started(direction: .send))
        clipboard = rows(model, .clipboard)
        XCTAssertNotNil(clipboard["cancel"])

        model.clipboard.apply(.ended(direction: .send, status: .setupRequired, bytes: 0))
        clipboard = rows(model, .clipboard)
        XCTAssertNil(clipboard["cancel"])
        XCTAssertNotNil(clipboard["access"])
    }

    /// The clipboard menu holds one switch in place of Send and Copy: it shows the saved
    /// choice, and pressing it asks for the other.
    func testTheClipboardMenuIsOneSyncSwitchThatAsksForTheOtherState() {
        let recorder = ChromeActionsRecorder()
        let model = SessionModel()
        model.actions = recorder
        var clipboard = rows(model, .clipboard)
        XCTAssertNil(clipboard["send"])
        XCTAssertNil(clipboard["receive"])
        XCTAssertEqual(clipboard["sync"]?.spoken, pillCommandLabel(command: .syncClipboard, isOn: false))
        clipboard["sync"]?.perform()

        model.isClipboardSyncOn = true
        clipboard = rows(model, .clipboard)
        XCTAssertEqual(clipboard["sync"]?.spoken, pillCommandLabel(command: .syncClipboard, isOn: true))
        clipboard["sync"]?.perform()
        XCTAssertEqual(recorder.clipboardSyncs, [true, false])
    }

    func testOpeningAPopoverTellsTheWindowOnceAndNotAgainForTheSameOne() {
        @MainActor final class Window: SessionActions {
            var opened: [PillPopover?] = []
            func setSwap(_ isOn: Bool) {}
            func setPointerMode(_ mode: CursorMode) {}
            func sendKeys(_ item: SendKeysItem) {}
            func setLatched(_ modifier: LatchedModifier, _ isOn: Bool) {}
            func setClipboardSync(_ isOn: Bool) {}
            func clipboardCancel() {}
            func clipboardAllowAccess() {}
            func setMediaInsideTailscale(_ isOn: Bool) {}
            func setStatistics(_ isOn: Bool) {}
            func copyDiagnostics() {}
            func toggleFullscreen() {}
            func disconnect() {}
            func popoverChanged(_ popover: PillPopover?) { opened.append(popover) }
            func returnToDesktop() {}
            func dismissToast() {}
            func setQuality(_ settings: QualitySettings) {}
            func dismissNotice(_ scope: NoticeScope) {}
            func setMuted(_ isMuted: Bool) {}
            func setVolume(_ volume: Double) {}
            func setMicEnabled(_ isEnabled: Bool) {}
            func setMicMode(_ mode: MicMode) {}
            func selectMicDevice(_ uid: String?) {}
            func setMicNoiseSuppression(_ isEnabled: Bool) {}
            func triggerSkydiveVoiceCommand() {}
            func selectDisplay(id: UInt8) {}
            func agentControl() {}
            func setScaleMode(_ mode: ScaleMode) {}
        }
        let window = Window()
        let model = SessionModel()
        model.actions = window
        model.setPopover(.quality)
        model.setPopover(.quality)
        model.setPopover(nil)
        XCTAssertEqual(window.opened, [.quality, nil])
    }

    func testScaleModeCyclesAndComputesFitOneToOneAndFillRects() {
        XCTAssertEqual(ScaleMode.fit.next, .actualSize)
        XCTAssertEqual(ScaleMode.actualSize.next, .fill)
        XCTAssertEqual(ScaleMode.fill.next, .fit)

        let bounds = NSSize(width: 1000, height: 1000)
        let picture = NSSize(width: 1920, height: 1080)
        let fitted = ScaleMode.pictureRect(bounds: bounds, picture: picture, scale: 2, mode: .fit)
        XCTAssertEqual(fitted.width, 1000, accuracy: 0.01)
        XCTAssertEqual(fitted.height, 562.5, accuracy: 0.01)
        XCTAssertEqual(fitted.minX, 0, accuracy: 0.01)
        XCTAssertEqual(fitted.minY, 218.75, accuracy: 0.01)

        let actual = ScaleMode.pictureRect(bounds: bounds, picture: picture, scale: 2, mode: .actualSize)
        XCTAssertEqual(actual.width, 960, accuracy: 0.01)
        XCTAssertEqual(actual.height, 540, accuracy: 0.01)
        XCTAssertEqual(actual.minX, 20, accuracy: 0.01)
        XCTAssertEqual(actual.minY, 230, accuracy: 0.01)

        let filled = ScaleMode.pictureRect(bounds: bounds, picture: picture, scale: 2, mode: .fill)
        XCTAssertEqual(filled.height, 1000, accuracy: 0.01)
        XCTAssertEqual(filled.width, 1777.777, accuracy: 0.01)
        XCTAssertLessThan(filled.minX, 0)
        XCTAssertGreaterThan(ScaleMode.presenterZoom(bounds: bounds, picture: picture, scale: 2, mode: .fill), 1.7)
    }
}
