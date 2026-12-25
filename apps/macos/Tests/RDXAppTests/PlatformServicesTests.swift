import XCTest
import RDXCore
@testable import RDXApp

/// The services are an object Rust makes (`platform(log:)`), and the app uses it from both
/// sides of the bindings: the windows ask it for folders through Swift, and the app hands it
/// back to Rust, which asks it in turn. Every Swift call on it runs through the same Rust
/// entry that lifts the object handed back, so a call that answers here is the object
/// crossing both ways. An object Rust made that came back as a Swift one crashed the app at
/// launch.
final class PlatformServicesTests: XCTestCase {
    func testRustServicesAnswerThroughTheBindingsAsMainUsesThem() throws {
        let services = try platform(log: AppLogSink())
        XCTAssertFalse(services.pairingStoreRoot().isEmpty)
        // Each was the first call of a launch that crashed: the Settings window asks the one,
        // a development session the other. What they answer depends on the build's channel.
        _ = services.settingsRoot()
        _ = services.observationDirectory()
        // The path comes from the monitor the object made as it was built; the record crosses
        // the bindings by value.
        _ = services.networkPath()
        // The clipboard is Rust's too, handed out by the services. A spent deadline is
        // answered before the platform is asked, so nothing of this computer's is read.
        let clipboard = try XCTUnwrap(services.clipboard())
        guard case .failed(reason: .timedOut) = clipboard.readText(deadlineMs: 0) else {
            return XCTFail("Expected the clipboard to answer that its deadline had passed")
        }
    }
}
