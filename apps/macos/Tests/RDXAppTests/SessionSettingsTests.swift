import XCTest
import RDXCore
@testable import RDXApp

@MainActor
final class SessionSettingsTests: XCTestCase {
    func testAComputerThatKeepsNoSettingsKeepsMediaInsideTailscale() {
        let model = SessionModel()
        model.adopt(settings: nil)
        XCTAssertTrue(model.isMediaInsideTailscale, "settings that cannot be loaded take the narrower meaning")
    }

    func testSavedShortcutKeysSetTheChordsOfTheSessionAndTheReleaseChordItsHintNames() {
        let model = SessionModel()
        XCTAssertEqual(model.shortcutKeys, .standard, "before a session is started")
        let saved = ViewerSettings(
            cursorMode: .local, modifierSwap: true, systemShortcuts: false, mediaInsideTailscale: true,
            showStatistics: false, windowWidth: 1280, windowHeight: 800, pillAnchor: 5000,
            shortcutKeys: .controlShift, sessionWindow: .window, audioDelay: .balanced, clipboardSync: true)
        model.adopt(settings: saved)
        XCTAssertEqual(model.shortcutKeys, .controlShift)
        model.input = .controlling
        XCTAssertEqual(model.hint?.hasSuffix("Control+Shift+Escape releases"), true)
    }

    func testSavedSettingsAreTakenAsTheyAre() {
        let model = SessionModel()
        XCTAssertFalse(model.isSwapOn, "modifiers pass through until the swap is chosen")
        let saved = ViewerSettings(
            cursorMode: .remote, modifierSwap: true, systemShortcuts: true, mediaInsideTailscale: false,
            showStatistics: true, windowWidth: 1280, windowHeight: 800, pillAnchor: 5000,
            shortcutKeys: .standard, sessionWindow: .window, audioDelay: .balanced, clipboardSync: false,
            micNoiseSuppression: true)
        model.adopt(settings: saved)
        XCTAssertTrue(model.isSwapOn)
        XCTAssertEqual(model.pointerMode, .remote)
        XCTAssertFalse(model.isMediaInsideTailscale)
        XCTAssertTrue(model.isShowingStatistics)
        XCTAssertFalse(model.isClipboardSyncOn)
        XCTAssertTrue(model.isMicNoiseSuppressionOn)
        model.adopt(settings: ViewerSettings(
            cursorMode: .remote, modifierSwap: false, systemShortcuts: true, mediaInsideTailscale: false,
            showStatistics: true, windowWidth: 1280, windowHeight: 800, pillAnchor: 5000,
            shortcutKeys: .standard, sessionWindow: .window, audioDelay: .balanced, clipboardSync: true,
            micNoiseSuppression: false))
        XCTAssertTrue(model.isClipboardSyncOn)
        XCTAssertFalse(model.isMicNoiseSuppressionOn)
    }

    func testOnlyANewDesktopSessionSetToFullscreenEntersItAndOnlyOutOfFullScreen() {
        XCTAssertTrue(FullScreenAtOpen.entersFullScreen(setting: .fullscreen, isAppStream: false, isFullScreen: false))
        XCTAssertFalse(FullScreenAtOpen.entersFullScreen(setting: .window, isAppStream: false, isFullScreen: false))
        XCTAssertFalse(FullScreenAtOpen.entersFullScreen(setting: .fullscreen, isAppStream: true, isFullScreen: false),
                       "an app stream always opens as a window")
        XCTAssertFalse(FullScreenAtOpen.entersFullScreen(setting: .fullscreen, isAppStream: false, isFullScreen: true),
                       "toggling would leave it")
    }

    /// The sync switch and the chrome's other toggles go through one writer that reads the
    /// file again for each change, so a toggle after the switch does not turn sync back on.
    func testASessionToggleAfterTheClipboardSyncSwitchKeepsIt() throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("rdx-session-settings-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: false)
        addTeardownBlock { try? FileManager.default.removeItem(at: url) }
        let writer = SettingsWriter(root: url.path)
        let toggles: [SettingsChange] = [
            .modifierSwap(true), .cursorMode(.remote), .mediaInsideTailscale(false), .showStatistics(true)]
        for toggle in toggles {
            let done = expectation(description: "saved")
            writer.save(.clipboardSync(false)) { _ in }
            writer.save(toggle) { _ in done.fulfill() }
            wait(for: [done], timeout: 10)
            XCTAssertFalse(Settings.load(root: url.path).get().clipboardSync, "\(toggle)")
        }
    }

    private func temporaryRoot() throws -> String {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("rdx-session-settings-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: false)
        addTeardownBlock { try? FileManager.default.removeItem(at: url) }
        return url.path
    }

    private func saved(_ change: SettingsChange, at root: String) -> ViewerSettings? {
        let done = expectation(description: "saved")
        let result = ResultBox()
        SettingsWriter(root: root).save(change) { settings in
            result.value = settings
            done.fulfill()
        }
        wait(for: [done], timeout: 10)
        return result.value
    }

    /// The record is replaced whole, so a change reads the file when it is made. A choice
    /// another program saved after the window opened (`rdx viewer swap`, a session's window
    /// size) is kept, and only the field that changed differs.
    func testAChangeKeepsWhatWasSavedByOthersSinceTheWindowOpened() throws {
        let root = try temporaryRoot()
        let opened = Settings.load(root: root).get()
        var other = opened
        other.windowWidth = 1700
        other.windowHeight = 900
        other.modifierSwap = !opened.modifierSwap
        try Settings.load(root: root).set(settings: other)

        let result = saved(.showStatistics(!opened.showStatistics), at: root)

        var expected = other
        expected.showStatistics = !opened.showStatistics
        XCTAssertEqual(result, expected)
        XCTAssertEqual(Settings.load(root: root).get(), expected)
    }

    func testAChangeThatCannotBeSavedGivesNothingAndWritesNothing() throws {
        let root = try temporaryRoot() + "/absent"
        XCTAssertNil(saved(.modifierSwap(false), at: root))
        XCTAssertFalse(FileManager.default.fileExists(atPath: root))
    }
}

private final class ResultBox: @unchecked Sendable {
    var value: ViewerSettings?
}
