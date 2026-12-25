// swift-tools-version: 5.9
// The RDX app for macOS: an AppKit window with SwiftUI chrome over the Rust viewer core.
//
// The app links one Rust static library, `librdx_app.a` (crate `rdx-app`, which holds the
// viewer core), with generated Swift bindings built first:
//
//     python3 scripts/app_bindings.py       (from the repository's root)
//     xcrun swift build                      (from this directory)
//
// Generated bindings are build output under the repository's `target/` and are never
// checked in.
import Foundation
import PackageDescription

// Every path outside this package is built from this file's own place and never written
// out, so the repository may be checked out anywhere.
let repository = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()  // apps/macos
    .deletingLastPathComponent()  // apps
    .deletingLastPathComponent()  // the repository's root

/// The Cargo profile whose library is linked: `debug` unless `RDX_RUST_PROFILE` names another.
let rustProfile = ProcessInfo.processInfo.environment["RDX_RUST_PROFILE"] ?? "debug"
let rustDirectory = rustProfile == "dev" ? "debug" : rustProfile
/// The development options (`--fault`, the probe's window size) are compiled only when
/// `RDX_APP_DEVELOPMENT` is `1`. They call what the core exports with its `development`
/// feature, so the bindings must have been generated from a library built with it
/// (`README.md`). Off by default: a normal build knows no fault option.
let appDevelopment = ProcessInfo.processInfo.environment["RDX_APP_DEVELOPMENT"] == "1"
let developmentSwift: [SwiftSetting] = appDevelopment ? [.define("RDX_APP_DEVELOPMENT")] : []
let developmentCxx: [CXXSetting] = appDevelopment ? [.define("RDX_PRESENTER_DEVELOPMENT", to: "1")] : []
/// The headed agent's side of a window (`AgentShell.swift`) is compiled unless `RDX_APP_AGENT`
/// is `0`. It calls what `rdx-app` exports with its `agent-mcp` feature, which
/// `scripts/app_bindings.py` builds the bindings with on every channel (`README.md`). A build
/// with `RDX_APP_AGENT=0` has no agent, and its pill never shows one.
let appAgent = ProcessInfo.processInfo.environment["RDX_APP_AGENT"] != "0"
let agentSwift: [SwiftSetting] = appAgent ? [.define("RDX_APP_AGENT")] : []
/// The release channel's identity (`Identity.swift`) is compiled only when `RDX_BUILD_CHANNEL`
/// is `release`, the channel the Rust library is then built for too (`scripts/app/bundle.py
/// --channel release`). Anything else builds the development identity.
let releaseChannel = ProcessInfo.processInfo.environment["RDX_BUILD_CHANNEL"] == "release"
let channelSwift: [SwiftSetting] = releaseChannel ? [.define("RDX_RELEASE_CHANNEL")] : []
let appSwiftSettings: [SwiftSetting] = developmentSwift + agentSwift + channelSwift
let presenterCxxSettings: [CXXSetting] = developmentCxx + [
    .unsafeFlags([
        "-std=c++20", "-fobjc-arc",
        "-I", repository.appendingPathComponent("native/presenter/include").path,
        "-I", repository.appendingPathComponent("native/presenter/src").path,
        "-I", repository.appendingPathComponent("crates/rdx-viewer-core/include").path,
    ]),
]
/// Where Cargo leaves `librdx_app.a`.
let rustLibraries = repository.appendingPathComponent("target").appendingPathComponent(rustDirectory).path

let bindings = repository.appendingPathComponent("target/bindings/swift")
let bindingFiles = [
    "rdx_viewer_core.swift", "rdx_viewer_coreFFI.h", "rdx_viewer_coreFFI.modulemap",
    "rdx_app.swift", "rdx_appFFI.h",
]
let coreSources = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("Sources/RDXCore")
let sourceLinks = ["rdx_viewer_core.swift", "FFI/rdx_viewer_coreFFI.h", "FFI/module.modulemap"]
let bindingPaths = bindingFiles.map { bindings.appendingPathComponent($0) }
    + sourceLinks.map { coreSources.appendingPathComponent($0) }
guard bindingPaths.allSatisfy({ FileManager.default.fileExists(atPath: $0.path) }) else {
    fputs("RDXCore bindings are missing. Run python3 scripts/app_bindings.py --profile \(rustProfile) from the repository root before swift build.\n", stderr)
    exit(1)
}

let package = Package(
    name: "RDXApp",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "RDXMain", targets: ["RDXMain"]),
    ],
    targets: [
        // The C frame interface between the viewer core and a presenter, as a module Swift
        // can import. It holds no code of its own: the header is the core's.
        .target(name: "RDXFrameSink"),
        .systemLibrary(name: "rdx_viewer_coreFFI", path: "Sources/RDXCore/FFI"),
        // The header of what `rdx-app` itself exports (the platform services). Its module map
        // is this package's own and names the generated header by its place under `target/`.
        .systemLibrary(name: "rdx_appFFI", path: "Sources/RDXAppFFI"),
        // The generator writes one Swift file per Rust crate, and `rdx_app.swift` names the
        // core's types without importing them: both files belong to this one module. The
        // generator links the core's file into `Sources/RDXCore`; the plugin copies the other
        // into the build directory, because a manifest may not write and a link is not tracked.
        //
        // Generated Target, InterfaceAddress and LocalInterface lose Rust's Debug redaction.
        // Never print or log those values. Callbacks arrive on core threads and need UI dispatch.
        .target(
            name: "RDXCore",
            dependencies: ["rdx_viewer_coreFFI", "rdx_appFFI"],
            exclude: ["FFI"],
            linkerSettings: [
                .unsafeFlags(["-L", rustLibraries]),
                .linkedLibrary("rdx_app"),
                .linkedFramework("SystemConfiguration"),
                // The path monitor behind `PlatformServices.networkPath`.
                .linkedFramework("Network"),
            ],
            plugins: [.plugin(name: "StageAppBindings")]
        ),
        .plugin(name: "StageAppBindings", capability: .buildTool()),
        .target(
            name: "RDXPresenter",
            path: "Sources/RDXApp/Presenter",
            cxxSettings: presenterCxxSettings,
            linkerSettings: [
                .linkedLibrary("c++"),
                .linkedFramework("Foundation"), .linkedFramework("QuartzCore"),
                .linkedFramework("Metal"), .linkedFramework("CoreVideo"),
                .linkedFramework("CoreMedia"), .linkedFramework("VideoToolbox"),
                .linkedFramework("CoreGraphics"), .linkedFramework("CoreFoundation"),
                .linkedFramework("AppKit"),
            ]
        ),
        // A session's sound output: the default output unit, whose real-time render callback
        // pulls the core's samples through `rdx_audio_output.h` and runs no Swift. The core's
        // symbols come from `librdx_app.a`, which `RDXCore` links.
        .target(
            name: "RDXAudio",
            linkerSettings: [.linkedFramework("AudioToolbox"), .linkedFramework("CoreAudio")]
        ),
        // The app: everything but the entry point, so that it can be tested as a library.
        .target(
            name: "RDXApp",
            dependencies: ["RDXFrameSink", "RDXCore", "RDXPresenter", "RDXAudio"],
            exclude: ["Presenter"],
            swiftSettings: appSwiftSettings
        ),
        // The executable. Packaging gives it the name `Identity.executableName` says.
        .executableTarget(name: "RDXMain", dependencies: ["RDXApp", "RDXCore", "RDXPresenter"]),
        .testTarget(name: "RDXAppTests", dependencies: ["RDXApp", "RDXCore", "RDXPresenter"], swiftSettings: appSwiftSettings),
    ]
)
