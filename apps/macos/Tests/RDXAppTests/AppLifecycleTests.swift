import AppKit
import XCTest
import RDXCore
@testable import RDXApp

/// What the app decides about its windows and its menus, apart from AppKit windows: which
/// click raises and which opens, what the instance is told it keeps, which key the menu
/// takes from the remote desktop. Hosts here are made up; none is printed.
@MainActor
final class AppLifecycleTests: XCTestCase {
    // MARK: Routing

    func testAWindowTheOwnerOpenedIsShownItsNextAttemptAndNeverASecondWindow() {
        var router = WindowRouter()
        XCTAssertEqual(router.admit(window: 1 << 32 | 1), .open)
        let id = router.add(admitted: 1 << 32 | 1)

        XCTAssertEqual(router.admit(window: 1 << 32 | 1), .nextAttempt(id))
        XCTAssertEqual(router.admit(window: 1 << 32 | 2), .open)
        router.setClosing(id)
        XCTAssertEqual(router.admit(window: 1 << 32 | 1), .ignore)
        router.remove(id)
        XCTAssertEqual(router.admit(window: 1 << 32 | 1), .open)
    }

    func testTheOwnersWindowIsFoundByItsNumberForTheTerminalsClose() {
        var router = WindowRouter()
        let id = router.add(admitted: 7)
        _ = router.add(admitted: nil)
        XCTAssertEqual(router.slot(admitted: 7)?.id, id)
        XCTAssertNil(router.slot(admitted: 8))
    }

    // MARK: What the instance is told

    func testEveryOpenWindowKeepsTheAppAndOnlyASessionThatHasNotEndedIsRunning() {
        var router = WindowRouter()
        XCTAssertTrue(router.counts == (0, 0))

        let first = router.add(admitted: 1)
        let second = router.add(admitted: nil)
        XCTAssertTrue(router.counts == (2, 2))

        // An ended session keeps its window, which keeps the app, but no longer runs.
        router.setRunning(first, false)
        XCTAssertTrue(router.counts == (2, 1))

        router.remove(second)
        XCTAssertTrue(router.counts == (1, 0))
        router.remove(first)
        XCTAssertTrue(router.counts == (0, 0))
    }

    func testOnlyAFailedOrEndedSessionHasStoppedRunning() {
        XCTAssertTrue(SessionState.connecting.isRunning)
        XCTAssertTrue(SessionState.presenting.isRunning)
        XCTAssertFalse(SessionState.failed(reason: .unreachable).isRunning)
        XCTAssertFalse(SessionState.ended(reason: .closed).isRunning)
        XCTAssertFalse(SessionState.ended(reason: .hostStopped).isRunning)
    }

    // MARK: Launch arguments

    func testNoArgumentsOpenTheInterfaceAndTheBootstrapFlagIsLeftToTheInstance() throws {
        XCTAssertEqual(try AppArguments.parse([]), .home)
        XCTAssertEqual(try AppArguments.parse(["--rdx-public", "socket", "nonce"]), .bootstrap)
        for arguments in [["--rdx-public"], ["--rdx-public", "socket"], ["--rdx-public", "socket", "nonce", "extra"]] {
            XCTAssertThrowsError(try AppArguments.parse(arguments))
        }
    }

    // MARK: Quitting

    /// SIGTERM is the app's Quit (`rdx update` and the latency bench end the app with it), and
    /// the app answers Quit later: its reply comes from blocks on the main queue (the session
    /// windows' ends, the instance's `end`). The signal must start Quit where those blocks can
    /// still run. A SIGTERM that quit from inside a main-queue block left the app waiting for
    /// its own reply for good, and the next `rdx join` reached a wedged app.
    func testSigtermQuitsWhereTheMainQueueCanStillAnswer() {
        let app = NSApplication.shared
        let earlier = app.delegate
        let delegate = LaterQuit()
        app.delegate = delegate
        defer { app.delegate = earlier }
        AppRuntime.quitOnTerminate()

        // Unwedges a quit that waits inside a main-queue block, so that the test fails rather
        // than hangs: a run-loop block still runs there, where the main queue does not.
        DispatchQueue.global().asyncAfter(deadline: .now() + 5) {
            let main = CFRunLoopGetMain()
            CFRunLoopPerformBlock(main, CFRunLoopMode.commonModes.rawValue) {
                MainActor.assumeIsolated { delegate.giveUp() }
            }
            CFRunLoopWakeUp(main)
        }
        kill(getpid(), SIGTERM)
        let deadline = Date().addingTimeInterval(10)
        while delegate.outcome == nil, Date() < deadline {
            RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.05))
        }

        XCTAssertTrue(delegate.wasAsked)
        XCTAssertEqual(delegate.outcome, .answeredFromTheMainQueue)
    }

    // MARK: Menus

    func testTheAppMenuOffersPasteGuestLinkOnceWithNoKey() throws {
        let menu = AppMenus.build(actions: nil)
        let appMenu = try XCTUnwrap(menu.items[0].submenu)
        let items = appMenu.items.filter { $0.action == #selector(AppMenuActions.pasteGuestLink(_:)) }
        XCTAssertEqual(items.map(\.title), [Words.all.pasteGuestLink])
        XCTAssertEqual(items.first?.keyEquivalent, "")
    }

    /// The interface is the home window and owns Settings, the updater, the Welcome, the palette
    /// and the pages; the viewer's own menus hold only what serves its session and guest windows.
    func testTheViewersMenusHoldNothingOfTheInterfacesHome() throws {
        let menu = AppMenus.build(actions: nil)
        XCTAssertEqual(menu.items.compactMap { $0.submenu?.title }, [Identity.executableName, Words.display.title, Words.all.menuWindow])

        let appMenu = try XCTUnwrap(menu.items[0].submenu)
        XCTAssertEqual(
            appMenu.items.map { $0.isSeparatorItem ? "-" : $0.title },
            [Words.all.pasteGuestLink, "-", quitApp(appName: Identity.executableName)]
        )

        var pending = menu.items
        while let item = pending.popLast() {
            XCTAssertNotEqual(item.keyEquivalent, ",", "\(item.title) takes the Settings key, which is the interface's")
            pending.append(contentsOf: item.submenu?.items ?? [])
        }
    }

    func testWindowMenuHoldsTheFitCommandOnce() throws {
        let menu = AppMenus.build(actions: nil)
        let window = try XCTUnwrap(menu.items[2].submenu)
        let fit = window.items.filter { $0.action == #selector(SessionWindow.fitToRemoteScreen(_:)) }
        XCTAssertEqual(fit.count, 1)
        XCTAssertNil(fit.first?.target)
        XCTAssertNotNil(window.items.first { $0.action == #selector(SessionWindow.sendKeysMenu(_:)) }?.submenu)
    }

    /// The remote desktop owns every key the menu has no item for: ⌘V, ⌘F, ⌘K and the like, which
    /// the interface's menus once took, reach the remote computer, while a key the menu does
    /// have an item for (Close, ⌘W) is still taken locally.
    func testWhileTheRemoteDesktopHasTheKeyboardTheMenuTakesOnlyTheKeysItHasItemsFor() throws {
        let target = MenuProbe()
        let menu = AppMenus.build(actions: nil)
        let window = NSMenu(title: "Window")
        window.addItem(NSMenuItem(title: "Close", action: #selector(MenuProbe.close(_:)), keyEquivalent: "w"))
        for item in window.items { item.target = target }
        let top = NSMenuItem()
        top.submenu = window
        menu.addItem(top)

        menu.isKeyboardRemote = { true }
        for key in ["v", "c", "x", "a", "f", "k", "1", ","] {
            XCTAssertFalse(menu.performKeyEquivalent(with: try keyDown(key)), key)
        }
        XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown("w")))

        // The remote rule is what lets a session that takes the system's keys send even Close
        // to the remote computer; with another view in front the menu answers as any menu does.
        menu.isCapturingSystemKeys = { true }
        XCTAssertFalse(menu.performKeyEquivalent(with: try keyDown("w")))
        menu.isKeyboardRemote = { false }
        XCTAssertTrue(menu.performKeyEquivalent(with: try keyDown("w")))
    }

    private func keyDown(_ character: String) throws -> NSEvent {
        try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: .command, timestamp: 0, windowNumber: 0, context: nil,
            characters: character, charactersIgnoringModifiers: character, isARepeat: false, keyCode: 0
        ))
    }
}

/// Answers the actions of the test menu. The menu says only whether it took the key; the
/// action itself goes through `NSApp`, which a test has none of.
private final class MenuProbe: NSObject {
    @objc func paste(_ sender: Any?) {}
    @objc func close(_ sender: Any?) {}
}

/// A delegate that answers Quit later, from the main queue, as the app's own do, and cancels
/// it, so the test process goes on.
@MainActor
private final class LaterQuit: NSObject, NSApplicationDelegate {
    enum Outcome: Equatable { case answeredFromTheMainQueue, gaveUp }

    private(set) var wasAsked = false
    private(set) var outcome: Outcome?

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        wasAsked = true
        DispatchQueue.main.async { self.answer(.answeredFromTheMainQueue) }
        return .terminateLater
    }

    func giveUp() { answer(.gaveUp) }

    private func answer(_ outcome: Outcome) {
        guard self.outcome == nil else { return }
        self.outcome = outcome
        NSApplication.shared.reply(toApplicationShouldTerminate: false)
    }
}
