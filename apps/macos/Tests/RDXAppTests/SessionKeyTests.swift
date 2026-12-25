import AppKit
import XCTest
import RDXCore
@testable import RDXApp

final class SessionKeyTests: XCTestCase {
    func testAMenuTakenShortcutIsNeverPutUpOnTheRemoteComputer() {
        var keys = KeyForwarder()
        // Control and Command went down on the remote computer; F was then taken by the
        // menu (full screen), so only the release of input puts them up.
        XCTAssertEqual(keys.pressed(0x3b, isRepeat: false), .down)
        XCTAssertEqual(keys.pressed(0x37, isRepeat: false), .down)
        keys.releaseAll()
        XCTAssertFalse(keys.released(0x03), "F never went down there")
        XCTAssertFalse(keys.released(0x3b), "Control was put up by the release")
        XCTAssertFalse(keys.released(0x37), "Command was put up by the release")
    }

    func testAKeyThatWentDownIsPutUpOnceAndARepeatStaysARepeat() {
        var keys = KeyForwarder()
        XCTAssertEqual(keys.pressed(0x00, isRepeat: false), .down)
        XCTAssertEqual(keys.pressed(0x00, isRepeat: true), .repeat)
        XCTAssertTrue(keys.released(0x00))
        XCTAssertFalse(keys.released(0x00))
    }

    func testModifierEventsNameTheSideAndCapsLockIsAlwaysATap() {
        XCTAssertEqual(ModifierKeys.change(keyCode: 0x3e, rawFlags: 0x2000), .down)
        XCTAssertEqual(ModifierKeys.change(keyCode: 0x3e, rawFlags: 0x1), .up, "left Control is down, not right")
        XCTAssertEqual(ModifierKeys.change(keyCode: 0x37, rawFlags: 0), .up)
        XCTAssertEqual(ModifierKeys.change(keyCode: MacKey.capsLock, rawFlags: 0x10000), .tap)
        XCTAssertEqual(ModifierKeys.change(keyCode: MacKey.capsLock, rawFlags: 0), .tap)
        XCTAssertNil(ModifierKeys.change(keyCode: 0x00, rawFlags: 0x8))
    }

    func testThePillChordIsControlOptionCommandTAndNothingMore() {
        let chord: NSEvent.ModifierFlags = [.control, .option, .command]
        XCTAssertTrue(KeyRules.isPillChord(keyCode: MacKey.t, flags: chord, keys: .standard))
        XCTAssertTrue(KeyRules.isPillChord(keyCode: MacKey.t, flags: chord.union(.capsLock), keys: .standard))
        XCTAssertFalse(KeyRules.isPillChord(keyCode: MacKey.t, flags: chord.union(.shift), keys: .standard))
        XCTAssertFalse(KeyRules.isPillChord(keyCode: MacKey.t, flags: [.control, .option], keys: .standard))
        XCTAssertFalse(KeyRules.isPillChord(keyCode: 0x00, flags: chord, keys: .standard))
    }

    func testTheMicChordIsControlOptionCommandMAndNothingMore() {
        let standard: NSEvent.ModifierFlags = [.control, .option, .command]
        XCTAssertTrue(KeyRules.isMicChord(keyCode: MacKey.m, flags: standard, keys: .standard))
        XCTAssertTrue(KeyRules.isMicChord(keyCode: MacKey.m, flags: standard.union(.capsLock), keys: .standard))
        XCTAssertFalse(KeyRules.isMicChord(keyCode: MacKey.m, flags: standard.union(.shift), keys: .standard))
        XCTAssertFalse(KeyRules.isMicChord(keyCode: MacKey.m, flags: [.control, .option], keys: .standard))
        XCTAssertFalse(KeyRules.isMicChord(keyCode: MacKey.t, flags: standard, keys: .standard))
    }

    func testTabTakesInputOnlyAloneAndOnlyWhileInputIsReleased() {
        XCTAssertTrue(KeyRules.takesInput(keyCode: MacKey.tab, flags: [], input: .released))
        XCTAssertTrue(KeyRules.takesInput(keyCode: MacKey.tab, flags: .capsLock, input: .released))
        XCTAssertFalse(KeyRules.takesInput(keyCode: MacKey.tab, flags: [], input: .controlling))
        XCTAssertFalse(KeyRules.takesInput(keyCode: MacKey.tab, flags: [], input: .viewOnly))
        XCTAssertFalse(KeyRules.takesInput(keyCode: MacKey.tab, flags: [], input: nil))
        XCTAssertFalse(KeyRules.takesInput(keyCode: MacKey.tab, flags: [.command], input: .released))
    }

    func testOnlyAClickOrTabTakesInputBackAfterTheReleaseChordNotAfterAnOrdinaryFocusLoss() {
        XCTAssertFalse(KeyRules.retakesInput(isReleasedByChord: true))
        XCTAssertTrue(KeyRules.retakesInput(isReleasedByChord: false), "Cmd-Tab away and back, a popover closing")
    }

    func testEnteringFullScreenTakesInputOnlyWhileLiveAndKeyAndLeavingNever() {
        XCTAssertTrue(KeyRules.fullScreenTakesInput(isEntering: true, isPresenting: true, isKeyWindow: true))
        XCTAssertFalse(KeyRules.fullScreenTakesInput(isEntering: false, isPresenting: true, isKeyWindow: true))
        XCTAssertFalse(KeyRules.fullScreenTakesInput(isEntering: true, isPresenting: false, isKeyWindow: true))
        XCTAssertFalse(KeyRules.fullScreenTakesInput(isEntering: true, isPresenting: true, isKeyWindow: false))
    }

    func testTheReleaseChordIsControlOptionShiftEscapeAndNothingLess() {
        let chord: NSEvent.ModifierFlags = [.control, .option, .shift]
        XCTAssertTrue(KeyRules.isReleaseChord(keyCode: MacKey.escape, flags: chord, keys: .standard))
        XCTAssertTrue(KeyRules.isReleaseChord(keyCode: MacKey.escape, flags: chord.union(.capsLock), keys: .standard))
        XCTAssertFalse(KeyRules.isReleaseChord(keyCode: MacKey.escape, flags: [.control, .option], keys: .standard))
        XCTAssertFalse(KeyRules.isReleaseChord(keyCode: MacKey.escape, flags: chord.union(.command), keys: .standard))
        XCTAssertFalse(KeyRules.isReleaseChord(keyCode: MacKey.t, flags: chord, keys: .standard))
    }

    /// The pill chord (T), the release chord (Escape) and the menu's keys each take the pair of
    /// modifiers the person chose in place of their own, and a chord of another choice is not
    /// the session's: Control+Option+Command+T typed under Control+Shift reaches the remote
    /// computer.
    func testEveryChordTakesTheModifiersOfTheShortcutKeysAndNoOtherChoices() {
        let pairs: [(ShortcutKeys, NSEvent.ModifierFlags)] = [
            (.controlAlt, [.control, .option]),
            (.controlShift, [.control, .shift]),
            (.altShift, [.option, .shift]),
        ]
        for (keys, pair) in pairs {
            XCTAssertTrue(KeyRules.isPillChord(keyCode: MacKey.t, flags: pair, keys: keys), "\(keys) pins the pill")
            XCTAssertTrue(KeyRules.isMicChord(keyCode: MacKey.m, flags: pair, keys: keys), "\(keys) toggles mic")
            XCTAssertTrue(KeyRules.isReleaseChord(keyCode: MacKey.escape, flags: pair, keys: keys), "\(keys) releases")
            XCTAssertTrue(KeyRules.keepsMenuKey(characters: "1", flags: pair, keys: keys), "\(keys) keeps the Display chords")
            XCTAssertFalse(KeyRules.isPillChord(keyCode: MacKey.t, flags: pair.union(.command), keys: keys))
            XCTAssertFalse(KeyRules.isMicChord(keyCode: MacKey.m, flags: pair.union(.command), keys: keys))
            XCTAssertFalse(KeyRules.keepsMenuKey(characters: "1", flags: [.control, .option, .command], keys: keys))
            XCTAssertEqual(KeyRules.displayModifiers(keys), pair)
        }
        XCTAssertFalse(KeyRules.isPillChord(keyCode: MacKey.t, flags: [.control, .option, .command], keys: .controlShift))
        XCTAssertFalse(KeyRules.isMicChord(keyCode: MacKey.m, flags: [.control, .option, .command], keys: .controlShift))
        XCTAssertFalse(KeyRules.isReleaseChord(keyCode: MacKey.escape, flags: [.control, .option, .shift], keys: .controlShift))
        XCTAssertEqual(KeyRules.displayModifiers(.standard), [.control, .option, .command])
    }

    func testLeavingFullScreenIsTheSameChordWhateverTheShortcutKeys() {
        for keys in [ShortcutKeys.standard, .controlAlt, .controlShift, .altShift] {
            XCTAssertTrue(KeyRules.keepsMenuKey(characters: "f", flags: [.control, .command], keys: keys))
        }
    }

    func testSendKeysPutTheModifiersDownInOrderAndUpInReverse() {
        let command: UInt16 = 0xe3
        let tab: UInt16 = 0x2b
        XCTAssertEqual(SendKeys.events(for: [command, tab]), [
            KeyEvent(usage: command, transition: .down), KeyEvent(usage: tab, transition: .down),
            KeyEvent(usage: tab, transition: .up), KeyEvent(usage: command, transition: .up),
        ])
        XCTAssertEqual(SendKeys.events(for: [command]), [
            KeyEvent(usage: command, transition: .down), KeyEvent(usage: command, transition: .up),
        ])
    }

    func testMacOSSendKeysIncludeControlSpaceAndSkydiveVoiceCommandIsGatedOnActiveMic() {
        let macItems = SendKeys.items(for: .macos)
        XCTAssertTrue(macItems.contains(SendKeysItem(title: "⌃Space", chord: [0xe0, 0x2c])))
        XCTAssertEqual(SendKeys.events(for: [0xe0, 0x2c]), [
            KeyEvent(usage: 0xe0, transition: .down), KeyEvent(usage: 0x2c, transition: .down),
            KeyEvent(usage: 0x2c, transition: .up), KeyEvent(usage: 0xe0, transition: .up),
        ])

        for notReady: MicUiState in [
            .unavailable, .off, .starting, .hostOff, .driverMissing, .driverError,
            .paused, .disallowed, .permissionDenied, .noInputDevice,
            .turnedOffReconnect, .turnedOffInterrupted,
        ] {
            XCTAssertNil(SendKeys.voiceCommandChord(for: notReady), "⌃Space must wait until Active (\(notReady))")
        }
        XCTAssertEqual(SendKeys.voiceCommandChord(for: .active), SendKeysItem(title: "⌃Space", chord: [0xe0, 0x2c]))
    }

    func testLatchedModifiersGoDownWithTheNextKeyAndUpWithItsRelease() {
        var latch = LatchedKeys()
        XCTAssertTrue(latch.begin(code: 0x08, isRepeat: false).isEmpty, "nothing is latched")
        latch.modifiers = [.command, .control]
        XCTAssertTrue(latch.begin(code: 0x08, isRepeat: true).isEmpty, "a repeat is not the next key")
        let downs = latch.begin(code: 0x08, isRepeat: false)
        XCTAssertEqual(downs, [
            KeyEvent(usage: 0xe0, transition: .down), KeyEvent(usage: 0xe3, transition: .down),
        ])
        XCTAssertTrue(latch.modifiers.isEmpty, "a latch serves one key")
        XCTAssertTrue(latch.end(code: 0x09).isEmpty, "another key's release is not this one's")
        XCTAssertEqual(latch.end(code: 0x08), [
            KeyEvent(usage: 0xe3, transition: .up), KeyEvent(usage: 0xe0, transition: .up),
        ])
        XCTAssertTrue(latch.end(code: 0x08).isEmpty)
    }

    func testGivingUpInputLeavesNoLatchedKeyToPutUpLater() {
        var latch = LatchedKeys()
        latch.modifiers = [.command]
        XCTAssertFalse(latch.begin(code: 0x08, isRepeat: false).isEmpty)
        latch.cancelServing()
        XCTAssertTrue(latch.end(code: 0x08).isEmpty)
    }
}
