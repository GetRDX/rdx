import AppKit
import XCTest
import RDXCore
@testable import RDXApp

/// The host's displays in the shell (display-switch design, section 6): which display Next and
/// Previous reach, what the Display menu and the pill's popover offer and ask for, and that the
/// chords are menu keys, which the menu takes locally while the remote desktop has the
/// keyboard. The core owns the list, the labels and the switching; no session starts.
@MainActor
final class DisplayControlsTests: XCTestCase {
    private func display(_ id: UInt8, isSelectable: Bool = true) -> HostDisplay {
        HostDisplay(
            id: id, isMain: id == 1, isBuiltin: id == 1, isMirrored: false, isSelectable: isSelectable,
            pixelWidth: 2560, pixelHeight: 1440, scalePercent: 200, x: Int32(id) * 1280, y: 0,
            width: 1280, height: 720, refreshHz: 60, rotationQuarters: 0)
    }

    private func list(
        _ ids: [UInt8], current: UInt8?, notSelectable: Set<UInt8> = [],
        availability: DisplayAvailability = .available
    ) -> DisplayList {
        DisplayList(
            availability: availability, current: current, switching: false,
            displays: ids.map { display($0, isSelectable: !notSelectable.contains($0)) })
    }

    // MARK: Next and Previous

    func testNextAndPreviousCycleInListOrderOverSelectableDisplaysAndWrapAround() {
        func target(_ command: DisplayCommand, from current: UInt8) -> UInt8? {
            DisplayChoices.target(of: command, in: list([1, 2, 3, 4], current: current, notSelectable: [2]))
        }
        XCTAssertEqual(target(.next, from: 1), 3, "display 2 is listed and not available")
        XCTAssertEqual(target(.next, from: 3), 4)
        XCTAssertEqual(target(.next, from: 4), 1, "past the last display is the first")
        XCTAssertEqual(target(.previous, from: 4), 3)
        XCTAssertEqual(target(.previous, from: 3), 1)
        XCTAssertEqual(target(.previous, from: 1), 4, "before the first display is the last")
    }

    func testNextAndPreviousFollowTheListsOrderNotTheNumbers() {
        let shuffled = list([3, 1, 2], current: 1)
        XCTAssertEqual(DisplayChoices.target(of: .next, in: shuffled), 2)
        XCTAssertEqual(DisplayChoices.target(of: .previous, in: shuffled), 3)
    }

    func testNextAndPreviousChooseNothingWhenNoOtherDisplayCanBeShown() {
        for shown in [list([1], current: 1), list([1, 2], current: 1, notSelectable: [2]), list([], current: nil)] {
            XCTAssertNil(DisplayChoices.target(of: .next, in: shown))
            XCTAssertNil(DisplayChoices.target(of: .previous, in: shown))
        }
    }

    func testWithoutAShownDisplayNextIsTheFirstAvailableAndPreviousTheLast() {
        let none = list([1, 2, 3], current: nil, notSelectable: [1])
        XCTAssertEqual(DisplayChoices.target(of: .next, in: none), 2)
        XCTAssertEqual(DisplayChoices.target(of: .previous, in: none), 3)
        let unlisted = list([1, 2, 3], current: 9)
        XCTAssertEqual(DisplayChoices.target(of: .next, in: unlisted), 1)
        XCTAssertEqual(DisplayChoices.target(of: .previous, in: unlisted), 3)
    }

    func testChoosingByPositionNamesTheDisplayAtThatPlaceAndOnlyWhenTheHostWillShowIt() {
        let shown = list([4, 2, 7], current: 4, notSelectable: [2])
        XCTAssertEqual(DisplayChoices.target(of: .choose(position: 1), in: shown), 4)
        XCTAssertNil(DisplayChoices.target(of: .choose(position: 2), in: shown), "listed and not available")
        XCTAssertEqual(DisplayChoices.target(of: .choose(position: 3), in: shown), 7)
        for position in [0, 4, -1] { XCTAssertNil(DisplayChoices.target(of: .choose(position: position), in: shown)) }
        XCTAssertNil(DisplayChoices.target(of: .choose(position: 1), in: nil))
    }

    // MARK: The Display menu

    private func commands(_ entries: [DisplayMenuEntry]) -> [DisplayMenuEntry] {
        entries.filter { if case .command = $0.kind { return true } else { return false } }
    }

    func testTheMenuHasAnItemPerDisplayInTheCoresWordsAndMarksTheCurrent() throws {
        let shown = list([1, 2, 3], current: 3, notSelectable: [2])
        let entries = DisplayChoices.entries(for: shown)
        XCTAssertEqual(entries.count, 12, "nine places, a separator, Next and Previous")
        for (index, entry) in entries.prefix(3).enumerated() {
            XCTAssertEqual(entry.kind, .command(.choose(position: index + 1)))
            XCTAssertEqual(entry.title, displayLabel(display: shown.displays[index]))
        }
        XCTAssertEqual(entries.prefix(3).map(\.isOn), [false, false, true])
        XCTAssertEqual(entries.map(\.isHidden), Array(repeating: false, count: 3) + Array(repeating: true, count: 6) + [false, false, false])
        XCTAssertEqual(entries[9].kind, .separator)
        XCTAssertEqual(entries[10].kind, .command(.next))
        XCTAssertEqual(entries[10].title, displayWords().next)
        XCTAssertEqual(entries[11].kind, .command(.previous))
        XCTAssertEqual(entries[11].title, displayWords().previous)
        // What can run is the key window's to say, from the same rule as the popover's.
        XCTAssertEqual((1...3).map { DisplayChoices.target(of: .choose(position: $0), in: shown) }, [1, nil, 3])
    }

    func testOnlyTheFirstNineDisplaysHaveAPositionChordAndEveryDigitHasAnItem() {
        let many = commands(DisplayChoices.entries(for: list(Array(1...12), current: 1)))
        XCTAssertEqual(Array(many.prefix(9)).map(\.chord), (1...9).map { String($0) })
        XCTAssertEqual(Array(many.dropFirst(9).prefix(3)).map(\.chord), [nil, nil, nil], "a tenth key does not exist")
        XCTAssertTrue(many.prefix(12).allSatisfy { !$0.isHidden })

        let few = commands(DisplayChoices.entries(for: list([1], current: 1)))
        XCTAssertEqual(Array(few.prefix(9)).map(\.chord), (1...9).map { String($0) }, "a digit with no display is still the menu's")
        XCTAssertEqual(few.prefix(9).map(\.isHidden), [false] + Array(repeating: true, count: 8))
    }

    func testTowardAHostWithoutAChoiceTheMenuSaysSoAndOffersNoDisplay() throws {
        let unsupported = DisplayChoices.entries(for: list([], current: nil, availability: .hostUnsupported))
        XCTAssertEqual(unsupported.first?.kind, .note)
        XCTAssertEqual(unsupported.first?.title, Words.display.unsupported)
        XCTAssertTrue(commands(unsupported).prefix(9).allSatisfy(\.isHidden))

        for undecided in [DisplayChoices.entries(for: nil),
                          DisplayChoices.entries(for: list([], current: nil, availability: .unknown))] {
            XCTAssertNil(undecided.first { $0.kind == .note }, "nothing is said before the host answers")
            XCTAssertNil(undecided.first { $0.kind == .separator })
            XCTAssertTrue(commands(undecided).prefix(9).allSatisfy(\.isHidden))
        }
        for command in [DisplayCommand.next, .previous, .choose(position: 1)] {
            XCTAssertNil(DisplayChoices.target(of: command, in: list([1, 2], current: 1, availability: .hostUnsupported)))
        }
    }

    func testTheChordsAreMenuItemsWithControlOptionCommandKeyEquivalents() throws {
        let entries = DisplayChoices.entries(for: list([1, 2], current: 1))
        let items = DisplayMenu.menuItems(for: entries, keys: .standard)
        let choices = items.filter { $0.action == #selector(SessionWindow.selectDisplayFromMenu(_:)) }
        XCTAssertEqual(choices.map(\.tag), Array(1...9), "an item selects by position")
        XCTAssertEqual(choices.map(\.keyEquivalent), (1...9).map { String($0) })
        XCTAssertEqual(choices.map(\.isHidden), [false, false] + Array(repeating: true, count: 7))
        XCTAssertEqual(choices.prefix(2).map(\.state), [.on, .off])
        let next = try XCTUnwrap(items.first { $0.action == #selector(SessionWindow.nextDisplayFromMenu(_:)) })
        let previous = try XCTUnwrap(items.first { $0.action == #selector(SessionWindow.previousDisplayFromMenu(_:)) })
        XCTAssertEqual(next.keyEquivalent, rightArrow)
        XCTAssertEqual(previous.keyEquivalent, leftArrow)
        for item in choices + [next, previous] {
            XCTAssertEqual(item.keyEquivalentModifierMask, [.control, .option, .command])
            XCTAssertNil(item.target, "the key window's session answers")
        }
        XCTAssertTrue(items.contains { $0.isSeparatorItem })

        let altShift = DisplayMenu.menuItems(for: entries, keys: .altShift)
        for item in altShift where !item.keyEquivalent.isEmpty {
            XCTAssertEqual(item.keyEquivalentModifierMask, [.option, .shift], "the chosen shortcut keys")
        }
    }

    /// The menu-key rule (`docs/native-viewer.md`, "Keys and the release chord"): while the
    /// video has the keyboard the menu keeps only its own items. The chords reach the remote
    /// computer unless the menu takes them, so they must match as menu keys, arrows included,
    /// and a chord the session cannot use (no such display) is still the menu's.
    func testWhileTheRemoteDesktopHasTheKeyboardTheMenuTakesTheChordsAndNothingNear() throws {
        let probe = DisplayMenuProbe()
        let menu = AppMainMenu()
        let submenu = NSMenu(title: "Display")
        for item in DisplayMenu.menuItems(for: DisplayChoices.entries(for: list([1, 2, 3], current: 1)), keys: .standard) {
            item.target = probe
            submenu.addItem(item)
        }
        let top = NSMenuItem()
        top.submenu = submenu
        menu.addItem(top)
        menu.isKeyboardRemote = { true }

        let chord: NSEvent.ModifierFlags = [.control, .option, .command]
        let arrow: NSEvent.ModifierFlags = [.numericPad, .function]
        let codes: [UInt16] = [18, 19, 20, 21, 23, 22, 26, 28, 25]
        for (index, code) in codes.enumerated() {
            XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown(String(index + 1), keyCode: code, flags: chord)),
                          "⌃⌥⌘\(index + 1), with or without a display behind it")
        }
        XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown(rightArrow, keyCode: 124, flags: chord.union(arrow))))
        XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown(leftArrow, keyCode: 123, flags: chord.union(arrow))))

        // The release chord, a digit with other modifiers, and the arrow alone are the remote computer's.
        XCTAssertFalse(menu.performKeyEquivalent(with: try keyDown("1", keyCode: 18, flags: [.control, .option, .shift])))
        XCTAssertFalse(menu.performKeyEquivalent(with: try keyDown("1", keyCode: 18, flags: [.command])))
        XCTAssertFalse(menu.performKeyEquivalent(with: try keyDown(rightArrow, keyCode: 124, flags: arrow)))
    }

    // MARK: The pill

    private func model(_ shown: DisplayList?) -> (SessionModel, ChromeActionsRecorder) {
        let model = SessionModel()
        let recorder = ChromeActionsRecorder()
        model.actions = recorder
        model.state = .presenting
        model.displayList = shown
        return (model, recorder)
    }

    func testTheDisplayControlIsInThePillOnlyForAHostWithAChoiceOfDisplays() throws {
        let (two, _) = model(list([1, 2], current: 1))
        let item = try XCTUnwrap(two.pillItems.first { $0.kind == .display })
        XCTAssertEqual(item.spoken, pillLabel(control: .display, isOn: false))
        XCTAssertEqual(item.kind.popover, .display)

        for none in [list([1], current: 1), list([], current: nil, availability: .hostUnsupported),
                     list([], current: nil, availability: .unknown)] {
            let (model, _) = model(none)
            XCTAssertFalse(model.pillItems.contains { $0.kind == .display })
        }
        let (unstarted, _) = model(nil)
        XCTAssertFalse(unstarted.pillItems.contains { $0.kind == .display })
    }

    func testThePopoverListsTheDisplaysMarksTheCurrentOneAndAsksTheWindowForTheChoice() throws {
        let (model, recorder) = model(list([1, 2, 3, 4], current: 2, notSelectable: [4]))
        let rows = model.sections(for: .display).flatMap(\.rows)
        let displays = rows.prefix(4)
        XCTAssertEqual(displays.map(\.title), model.displayList!.displays.map { displayLabel(display: $0) })
        XCTAssertEqual(displays.map(\.isEnabled), [true, true, true, false])
        let marks = displays.map { row -> Bool? in
            if case .radio(let isOn) = row.style { return isOn }
            return nil
        }
        XCTAssertEqual(marks, [false, true, false, false])
        XCTAssertEqual(displays.last?.spoken, displays.last?.title)
        XCTAssertEqual(rows[1].spoken, rows[1].title + ", " + Words.quality.on)
        XCTAssertTrue(rows[0].closesPopover)

        let next = try XCTUnwrap(rows.first { $0.title == displayWords().next })
        let previous = try XCTUnwrap(rows.first { $0.title == displayWords().previous })
        rows[0].perform()
        next.perform()
        previous.perform()
        XCTAssertEqual(recorder.selectedDisplays, [1, 3, 1], "from 2: the display, Next, then Previous")
    }

    func testNothingOfTheDisplaysIsOfferedOrAskedForUnlessTheSessionIsPresenting() {
        let (model, recorder) = model(list([1, 2], current: 1))
        model.state = .connecting
        XCTAssertFalse(model.pillItems.contains { $0.kind == .display })
        XCTAssertTrue(model.sections(for: .display).isEmpty)
        model.run(.next)
        model.run(.choose(position: 2))
        XCTAssertEqual(recorder.selectedDisplays, [])
        model.state = .presenting
        model.run(.next)
        XCTAssertEqual(recorder.selectedDisplays, [2])
    }

    func testTheMenuActionsAskForTheSameDisplaysAsTheirItems() {
        let (model, recorder) = model(list([5, 6, 7], current: 6))
        model.run(.choose(position: 3))
        model.run(.next)
        model.run(.previous)
        model.run(.choose(position: 9))
        XCTAssertEqual(recorder.selectedDisplays, [7, 7, 5], "a position with no display asks for nothing")
    }

    // MARK: Helpers

    private var rightArrow: String { String(Unicode.Scalar(UInt32(NSRightArrowFunctionKey))!) }
    private var leftArrow: String { String(Unicode.Scalar(UInt32(NSLeftArrowFunctionKey))!) }

    private func keyDown(_ character: String, keyCode: UInt16, flags: NSEvent.ModifierFlags) throws -> NSEvent {
        try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: flags, timestamp: 0, windowNumber: 0, context: nil,
            characters: character, charactersIgnoringModifiers: character, isARepeat: false, keyCode: keyCode))
    }
}

/// Answers the Display menu's actions, as the key window's session does. The menu says only
/// whether it took the key.
private final class DisplayMenuProbe: NSObject, NSMenuItemValidation {
    /// Three displays are listed: a position beyond them has nothing to select.
    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        item.action != #selector(selectDisplayFromMenu(_:)) || item.tag <= 3
    }
    @objc func selectDisplayFromMenu(_ sender: Any?) {}
    @objc func nextDisplayFromMenu(_ sender: Any?) {}
    @objc func previousDisplayFromMenu(_ sender: Any?) {}
}
