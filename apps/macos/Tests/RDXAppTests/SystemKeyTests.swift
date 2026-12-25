import AppKit
import XCTest
import RDXCore
@testable import RDXApp

@MainActor
final class SystemKeyTests: XCTestCase {
    private let holding = SystemKeyInputs(isEnabled: true, isFullscreen: true, isKeyWindow: true, isAppActive: true,
                                          hasKeyboard: true, input: .controlling, isSessionLive: true)

    func testTheSystemKeysAreTakenOnlyWhileEveryConditionHolds() {
        XCTAssertTrue(holding.wantsCapture)
        let lost: [(String, (inout SystemKeyInputs) -> Void)] = [
            ("the setting is off", { $0.isEnabled = false }),
            ("not full screen", { $0.isFullscreen = false }),
            ("not the key window", { $0.isKeyWindow = false }),
            ("the app is in the background", { $0.isAppActive = false }),
            ("the keyboard is in the pill", { $0.hasKeyboard = false }),
            ("input released", { $0.input = .released }),
            ("view only", { $0.input = .viewOnly }),
            ("no input state yet", { $0.input = nil }),
            ("the session ended", { $0.isSessionLive = false }),
        ]
        for (reason, change) in lost {
            var inputs = holding
            change(&inputs)
            XCTAssertFalse(inputs.wantsCapture, reason)
        }
    }

    func testTheGateTakesTheKeysOnceAndGivesThemBackAtTheFirstConditionLost() {
        var gate = SystemKeyGate()
        XCTAssertNil(gate.settle(SystemKeyInputs(isEnabled: true, isFullscreen: false, isKeyWindow: true,
                                                 isAppActive: true, hasKeyboard: true, input: .controlling,
                                                 isSessionLive: true)))
        XCTAssertEqual(gate.settle(holding), .capture)
        XCTAssertNil(gate.settle(holding), "already taken")
        var released = holding
        released.input = .released
        XCTAssertEqual(gate.settle(released), .release)
        XCTAssertNil(gate.settle(released), "already given back")
        XCTAssertEqual(gate.settle(holding), .capture, "input taken again")
    }

    /// While the system's keys are taken, the main menu keeps only the way out of full screen
    /// and the Display chords; every other key, Quit and Close included, is the remote
    /// computer's.
    func testWhileCapturingTheMenuKeepsOnlyFullScreenAndTheDisplayChords() throws {
        let probe = KeyMenuProbe()
        let menu = AppMainMenu()
        let items: [(String, NSEvent.ModifierFlags, Selector)] = [
            (",", .command, #selector(KeyMenuProbe.settings(_:))),
            ("q", .command, #selector(KeyMenuProbe.quit(_:))),
            ("w", .command, #selector(KeyMenuProbe.close(_:))),
            ("f", [.control, .command], #selector(KeyMenuProbe.fullscreen(_:))),
            ("1", [.control, .option, .command], #selector(KeyMenuProbe.display(_:))),
        ]
        let submenu = NSMenu(title: "Test")
        for (key, flags, action) in items {
            let item = NSMenuItem(title: key, action: action, keyEquivalent: key)
            item.keyEquivalentModifierMask = flags
            item.target = probe
            submenu.addItem(item)
        }
        let top = NSMenuItem()
        top.submenu = submenu
        menu.addItem(top)
        menu.isKeyboardRemote = { true }

        menu.isCapturingSystemKeys = { false }
        for (key, flags, _) in items {
            XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown(key, flags)), "\(key) is the menu's outside full screen")
        }

        menu.isCapturingSystemKeys = { true }
        XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown("f", [.control, .command])))
        XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown("1", [.control, .option, .command])))
        for (key, flags) in [(",", NSEvent.ModifierFlags.command), ("q", .command), ("w", .command)] {
            XCTAssertFalse(menu.performKeyEquivalent(with: try keyDown(key, flags)), "\(key) goes to the remote computer")
        }
    }

    private func keyDown(_ character: String, _ flags: NSEvent.ModifierFlags) throws -> NSEvent {
        try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: flags, timestamp: 0, windowNumber: 0, context: nil,
            characters: character, charactersIgnoringModifiers: character, isARepeat: false, keyCode: 0
        ))
    }
}

/// Answers the actions of the test menu: the menu says only whether it took the key.
private final class KeyMenuProbe: NSObject {
    @objc func settings(_ sender: Any?) {}
    @objc func quit(_ sender: Any?) {}
    @objc func close(_ sender: Any?) {}
    @objc func fullscreen(_ sender: Any?) {}
    @objc func display(_ sender: Any?) {}
}
