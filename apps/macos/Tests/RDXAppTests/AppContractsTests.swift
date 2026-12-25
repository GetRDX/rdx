import AppKit
import XCTest
import RDXCore
@testable import RDXApp

final class AppContractsTests: XCTestCase {
    func testHandFormsKeepTheirTargetAndOptions() throws {
        let tailscale = try AppArguments.parse(["--inside-tailscale", "--stats", "192.0.2.1"])
        guard case .run(let command) = tailscale else { return XCTFail("Expected a session") }
        XCTAssertEqual(command.target, .tailscale("192.0.2.1"))
        XCTAssertTrue(command.insideTailscale)
        XCTAssertTrue(command.printsStats)
        XCTAssertNil(command.window)
        XCTAssertEqual(command.faults, [])

        guard case .run(let paired) = try AppArguments.parse(["--lan", "192.0.2.2"]) else {
            return XCTFail("Expected a saved-pairing session")
        }
        XCTAssertEqual(paired.target, .lan("192.0.2.2"))
        XCTAssertFalse(paired.insideTailscale)
    }

    /// A URL reaches the app by Apple Event (`AppShell.application(_:open:)`), never as an
    /// argument: a command line that names one is refused whatever the scheme, so that
    /// nothing typed or scripted starts a session or a guest through argv, and a guest link's
    /// secret is never left in a process listing.
    func testAmbiguousAndUnsupportedArgumentsRefuseWithoutEchoingValues() {
        for arguments in [
            ["--stats"], ["192.0.2.1", "192.0.2.2"],
            ["192.0.2.1", "--lan", "192.0.2.2"], ["--lan"],
            ["--lan", "192.0.2.1", "--lan", "192.0.2.2"],
            ["--inside-tailscale", "--lan", "192.0.2.1"],
            ["--unknown", "192.0.2.1"], ["rdx://192.0.2.1"],
            ["rdx://join"], [GuestFixture.link(scheme: "rdx", authority: "guest/relay.example.test")],
            [GuestFixture.link(scheme: "https", authority: "relay.example.test")],
        ] {
            XCTAssertThrowsError(try AppArguments.parse(arguments)) { error in
                let text = String(describing: error)
                XCTAssertFalse(text.contains("192.0.2.") || text.contains("relay.example") || text.contains(GuestFixture.secret), text)
            }
        }
    }

    func testAGuestLinkInEitherFormIsAcceptedWithItsHostAndAskedAboutOnlyWhereItGoesElsewhere() throws {
        for (url, host, asks) in [
            (GuestFixture.link(scheme: "https", authority: "Relay.Example.Test:8443"), "relay.example.test:8443", true),
            (GuestFixture.link(scheme: "rdx", authority: "guest/relay.example.test"), "relay.example.test", true),
            (GuestFixture.link(scheme: "rdx", authority: "guest/127.0.0.1:8765"), "127.0.0.1:8765", false),
            (GuestFixture.link(scheme: "http", authority: "[::1]:8765"), "[::1]:8765", false),
        ] {
            guard case .accepted(let check) = GuestLinkIntake.read(url) else {
                return XCTFail("Expected \(host) to be accepted")
            }
            XCTAssertEqual(check.host, host)
            XCTAssertEqual(check.needsConfirmation, asks, host)
            XCTAssertTrue(check.question.contains(host), "the question names where the link goes")
            XCTAssertFalse(check.question.contains(GuestFixture.secret))
            XCTAssertFalse(check.connectTitle.isEmpty || check.cancelTitle.isEmpty)
        }
    }

    func testPastedTextReachesTheCoreAsItIsAndNothingButTextIsALink() throws {
        let board = NSPasteboard(name: NSPasteboard.Name("rdx.test.\(UUID().uuidString)"))
        defer { board.releaseGlobally() }
        let link = GuestFixture.link(scheme: "https", authority: "relay.example.test")

        board.clearContents()
        board.setString(link, forType: .string)
        guard case .accepted(let check) = GuestLinkIntake.read(GuestLinkIntake.pastedText(from: board)) else {
            return XCTFail("Expected the pasted link to be accepted")
        }
        XCTAssertEqual(check.host, "relay.example.test")

        // The core reads what was pasted, so surrounding space is not removed by the shell.
        board.clearContents()
        board.setString(" \(link)\n", forType: .string)
        guard case .refused = GuestLinkIntake.read(GuestLinkIntake.pastedText(from: board)) else {
            return XCTFail("Expected padded text to reach the core unchanged and be refused")
        }

        for contents in [Optional<Data>.none, Data(link.utf8)] {
            board.clearContents()
            if let contents { board.setData(contents, forType: NSPasteboard.PasteboardType("rdx.test.data")) }
            XCTAssertEqual(GuestLinkIntake.pastedText(from: board), "")
            guard case .refused(let sentence) = GuestLinkIntake.read(GuestLinkIntake.pastedText(from: board)) else {
                return XCTFail("Expected a refusal for a pasteboard without text")
            }
            XCTAssertEqual(sentence, guestErrorSentence(error: .NotAGuestLink))
        }
    }

    func testAnythingButAWellFormedGuestLinkIsRefusedWithOneSentenceThatEchoesNothing() throws {
        let id = GuestFixture.id, secret = GuestFixture.secret
        for url in [
            "rdx://192.0.2.1", "rdx://join", "rdx://guest", "rdx://guest/",
            "rdx://guest/relay.example.test/g/\(id)",
            "rdx://guest/relay.example.test/g/\(id)#",
            "rdx://guest/relay.example.test/g/\(id)#\(secret)A",
            "rdx://guest/relay.example.test/g/\(id)?x=1#\(secret)",
            "rdx://guest/relay.example.test/g/ABCD#\(secret)",
            "rdx://guest/relay.example.test:0/g/\(id)#\(secret)",
            "rdx://relay.example.test/g/\(id)#\(secret)",
            "http://relay.example.test/g/\(id)#\(secret)",
            "ftp://relay.example.test/g/\(id)#\(secret)",
        ] {
            guard case .refused(let sentence) = GuestLinkIntake.read(url) else {
                return XCTFail("Expected a refusal for a malformed link")
            }
            XCTAssertFalse(sentence.isEmpty)
            for echoed in [secret, id, "relay.example", "192.0.2.", "join"] {
                XCTAssertFalse(sentence.contains(echoed), "the refusal repeats \(echoed)")
            }
        }
    }

    func testTheDisplayFlagIsAPositionFromOneToSixteenAndNothingWithoutIt() throws {
        guard case .run(let plain) = try AppArguments.parse(["192.0.2.1"]) else { return XCTFail("Expected a session") }
        XCTAssertNil(plain.display, "no flag asks for the main display by saying nothing")
        for (text, number) in [("1", UInt8(1)), ("7", 7), ("16", 16)] {
            guard case .run(let command) = try AppArguments.parse(["--stats", "--display", text, "--lan", "192.0.2.2"])
            else { return XCTFail("Expected a session for \(text)") }
            XCTAssertEqual(command.display, number, text)
            XCTAssertEqual(command.target, .lan("192.0.2.2"), "the flag takes only its own value")
            XCTAssertTrue(command.printsStats)
        }
    }

    func testADisplayNumberOutsideOneToSixteenOrNotPlainDigitsIsRefused() {
        for value in ["0", "02", "00", "17", "255", "256", "99999", "-1", "+1", "two", "", "1.5", " 1", "1 ", "0x2", "\u{663}"] {
            XCTAssertThrowsError(try AppArguments.parse(["--display", value, "192.0.2.1"]), value) { error in
                guard case .display = error as? ArgumentError else { return XCTFail("Expected a display refusal for \(value)") }
            }
        }
        XCTAssertThrowsError(try AppArguments.parse(["192.0.2.1", "--display"])) { error in
            guard case .missingValue = error as? ArgumentError else { return XCTFail("Expected a missing value") }
        }
        XCTAssertThrowsError(try AppArguments.parse(["--display", "1", "--display", "2", "192.0.2.1"])) { error in
            guard case .duplicate = error as? ArgumentError else { return XCTFail("Expected a duplicate") }
        }
        XCTAssertTrue(AppArguments.usage.contains("--display"))
    }

    func testQualityFlagsReachTheSessionCommandThroughTheCoresParser() throws {
        guard case .run(let plain) = try AppArguments.parse(["192.0.2.1"]) else { return XCTFail("Expected a session") }
        XCTAssertNil(plain.quality.quality, "no flag asks for nothing, so the host's saved settings apply")
        XCTAssertFalse(plain.quality.forgetQuality)

        guard case .run(let command) = try AppArguments.parse([
            "--scale", "50", "--filter", "sharp", "--no-remember", "--stats", "192.0.2.1",
        ]) else { return XCTFail("Expected a session") }
        let settings = try XCTUnwrap(command.quality.quality)
        XCTAssertEqual(settings.mode, .manual, "--scale alone means manual")
        XCTAssertEqual(settings.scalePermille, 500)
        XCTAssertEqual(settings.filter, .sharp)
        XCTAssertTrue(command.quality.forgetQuality)
        XCTAssertTrue(command.printsStats, "the shell's own options are read beside the quality flags")
        XCTAssertEqual(command.target, .tailscale("192.0.2.1"))
    }

    func testAQualityFlagTheCoreRefusesRefusesTheLaunchAndEchoesNoValue() {
        for arguments in [
            ["--scale", "9", "192.0.2.1"], ["--priority", "5", "192.0.2.1"],
            ["--quality", "auto", "--quality", "manual", "192.0.2.1"],
            ["--preset", "melted", "192.0.2.1"], ["--max-bitrate", "0.1", "192.0.2.1"],
            ["--no-remember", "--no-remember", "192.0.2.1"], ["192.0.2.1", "--max-fps"],
        ] {
            XCTAssertThrowsError(try AppArguments.parse(arguments)) { error in
                let text = String(describing: error)
                XCTAssertFalse(text.contains("192.0.2.") || text.contains("melted"), text)
            }
        }
    }

    func testWindowSizeIsTakenWhole() throws {
        guard case .run(let command) = try AppArguments.parse([
            "--window", "1600x1000", "192.0.2.1",
        ]) else { return XCTFail("Expected a session") }
        XCTAssertEqual(command.window, WindowSize(width: 1600, height: 1000))
        for value in ["1600", "1600x", "1600x1000x2", "479x1000", "1600x2161"] {
            XCTAssertThrowsError(try AppArguments.parse(["--window", value, "192.0.2.1"]))
        }
    }

    #if RDX_APP_DEVELOPMENT
    func testDevelopmentFaultIsTakenWhole() throws {
        guard case .run(let command) = try AppArguments.parse([
            "--fault", "decode_error:1500", "192.0.2.1",
        ]) else { return XCTFail("Expected a session") }
        XCTAssertEqual(command.faults, [.decodeError(afterMilliseconds: 1500)])
        guard case .run(let coreFault) = try AppArguments.parse([
            "--fault", "drop_ratio:2000:25", "192.0.2.1",
        ]) else { return XCTFail("Expected a core fault") }
        XCTAssertEqual(coreFault.faults, [.core("drop_ratio:2000:25")])
        for value in ["decode_error:soon", "decode_error:10:1", "melt", "drop_ratio:0"] {
            XCTAssertThrowsError(try AppArguments.parse(["--fault", value, "192.0.2.1"]))
        }
    }

    func testSeveralFaultsOfDifferentKindsAreKeptInOrderAndARepeatedKindIsRefused() throws {
        guard case .run(let command) = try AppArguments.parse([
            "--fault", "impair:0:relay", "--fault", "route:relayed", "--fault", "decode_error:5", "192.0.2.1",
        ]) else { return XCTFail("Expected a session") }
        XCTAssertEqual(command.faults, [.core("impair:0:relay"), .core("route:relayed"),
                                        .decodeError(afterMilliseconds: 5)])
        for pair in [["impair:0:relay", "impair:100:relay"], ["route:relayed", "route:relayed"],
                     ["decode_error:1", "decode_error:2"]] {
            XCTAssertThrowsError(try AppArguments.parse(
                ["--fault", pair[0], "--fault", pair[1], "192.0.2.1"])) { error in
                guard case .duplicate = error as? ArgumentError else {
                    return XCTFail("Expected a duplicate for \(pair)")
                }
            }
        }
    }
    #else
    func testABuildWithoutTheDevelopmentConditionKnowsNoFaultOption() {
        XCTAssertThrowsError(try AppArguments.parse(["--fault", "decode_error:1500", "192.0.2.1"])) { error in
            guard case .unsupported = error as? ArgumentError else {
                return XCTFail("Expected an unsupported argument")
            }
        }
        XCTAssertFalse(AppArguments.usage.contains("--fault"))
    }
    #endif

    func testNonSessionForms() throws {
        XCTAssertEqual(try AppArguments.parse(["--help"]), .help)
        XCTAssertEqual(try AppArguments.parse(["--version"]), .version)
    }

    func testMacScrollSignAndAutoRepeatReachTheCoreConvention() {
        XCTAssertEqual(InputMapping.scroll(deltaX: 1.25, deltaY: 2.5), ScrollDelta(x: -1.25, y: -2.5))
        XCTAssertEqual(InputMapping.scroll(deltaX: -3, deltaY: -4), ScrollDelta(x: 3, y: 4))
        XCTAssertEqual(InputMapping.keyTransition(isDown: true, isRepeat: false), .down)
        XCTAssertEqual(InputMapping.keyTransition(isDown: true, isRepeat: true), .repeat)
        XCTAssertEqual(InputMapping.keyTransition(isDown: false, isRepeat: true), .up)
    }

    func testWheelCarriesFractionsIndependentlyAcrossBothAxes() throws {
        var wheel = WheelAccumulator()
        XCTAssertNil(wheel.steps(deltaX: 0.25, deltaY: -0.5, precise: true))
        let vertical = try XCTUnwrap(wheel.steps(deltaX: 0.5, deltaY: -0.75, precise: true))
        XCTAssertEqual(vertical.0, 0)
        XCTAssertEqual(vertical.1, 1)
        let horizontal = try XCTUnwrap(wheel.steps(deltaX: 0.5, deltaY: -0.5, precise: true))
        XCTAssertEqual(horizontal.0, -1)
        XCTAssertEqual(horizontal.1, 0)
        let both = try XCTUnwrap(wheel.steps(deltaX: 0.75, deltaY: -0.25, precise: true))
        XCTAssertEqual(both.0, -1)
        XCTAssertEqual(both.1, 1)
    }

    func testWheelScalesLineScrollingToPixels() throws {
        var wheel = WheelAccumulator()
        let steps = try XCTUnwrap(wheel.steps(deltaX: 1.5, deltaY: -2, precise: false))
        XCTAssertEqual(steps.0, -60)
        XCTAssertEqual(steps.1, 80)
    }

    func testWheelClampsLargeDeltasWithoutKeepingOverflow() throws {
        var wheel = WheelAccumulator()
        let clamped = try XCTUnwrap(wheel.steps(
            deltaX: Double.greatestFiniteMagnitude, deltaY: -Double.greatestFiniteMagnitude, precise: false
        ))
        XCTAssertEqual(clamped.0, -4096)
        XCTAssertEqual(clamped.1, 4096)
        XCTAssertNil(wheel.steps(deltaX: 0, deltaY: 0, precise: true))
        let next = try XCTUnwrap(wheel.steps(deltaX: 1, deltaY: -1, precise: true))
        XCTAssertEqual(next.0, -1)
        XCTAssertEqual(next.1, 1)
    }

    func testWheelInvalidInputPreservesFiniteRemainders() throws {
        var wheel = WheelAccumulator()
        XCTAssertNil(wheel.steps(deltaX: 0.5, deltaY: -0.5, precise: true))
        for (x, y) in [(Double.nan, 0.0), (0.0, Double.infinity), (-Double.infinity, 0.0)] {
            XCTAssertNil(wheel.steps(deltaX: x, deltaY: y, precise: true))
        }
        let next = try XCTUnwrap(wheel.steps(deltaX: 0.5, deltaY: -0.5, precise: true))
        XCTAssertEqual(next.0, -1)
        XCTAssertEqual(next.1, 1)
    }

    func testClipboardWorkerIsAskedBeforeArgumentsAndStopsStartup() throws {
        var steps: [String] = []
        let decision = try Startup.prepare(worker: {
            steps.append("worker")
            return true
        }, arguments: {
            steps.append("arguments")
            return ["--unknown"]
        })
        XCTAssertEqual(decision, .workerFinished)
        XCTAssertEqual(steps, ["worker"])

        steps = []
        XCTAssertEqual(try Startup.prepare(worker: {
            steps.append("worker")
            return false
        }, arguments: {
            steps.append("arguments")
            return ["--help"]
        }), .launch(.help))
        XCTAssertEqual(steps, ["worker", "arguments"])
    }
}

/// A guest link's parts as the core reads them: base 32 of 16 bytes for the id and of 32 for
/// the secret, whose last character carries only zero bits. Both are fixtures, not a link
/// any host holds.
enum GuestFixture {
    static let id = "ABCDEFGHIJKLMNOPQRSTUVWXYA"
    static let secret = String(repeating: "SECRET", count: 8) + "SECA"

    static func link(scheme: String, authority: String) -> String {
        "\(scheme)://\(authority)/g/\(id)#\(secret)"
    }
}
