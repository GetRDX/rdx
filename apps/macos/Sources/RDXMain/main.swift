import Foundation
import Darwin
import RDXApp
import RDXCore
import RDXPresenter

/// The app as the channel's instance, for a launch with no arguments or a CLI's bootstrap.
/// The Rust side reads the launch whole (the CLI's nonce stays there), and a process that
/// finds the instance running hands its launch over and ends.
func runInstance() -> Never {
    do {
        let launch = try readLaunch(arguments: Array(CommandLine.arguments.dropFirst()))
        switch try claimInstance(launch: launch) {
        case .handedOver:
            exit(0)
        case .here(let claimed):
            let services = try platform(log: AppLogSink())
            // The process's first thread is the main actor's; the app runs there until its
            // instance ends it.
            MainActor.assumeIsolated { AppRuntime.run(launch: launch, claimed: claimed, services: services) }
            exit(0)
        }
    } catch LaunchError.Unsupported {
        AppOutput.error("RDX: invalid arguments.\n" + AppArguments.usage)
        exit(2)
    } catch ClaimError.Failed(let message) {
        AppOutput.error("RDX: " + message)
        exit(1)
    } catch {
        AppOutput.failed("RDX: the app could not start.", error: error)
        exit(1)
    }
}

do {
    let startup = try Startup.prepare(worker: { rdx_app_clipboard_worker() }, arguments: {
        Array(CommandLine.arguments.dropFirst())
    })
    switch startup {
    case .workerFinished:
        fflush(nil)
        exit(0)
    case .launch(.help):
        FileHandle.standardOutput.write(Data((AppArguments.usage + "\n").utf8))
        exit(0)
    case .launch(.version):
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
            ?? "unversioned development build"
        FileHandle.standardOutput.write(Data((Identity.executableName + " " + version + "\n").utf8))
        exit(0)
    case .launch(.home), .launch(.bootstrap):
        runInstance()
    case .launch(.run(let command)):
        do {
            let services = try platform(log: AppLogSink())
            // The process's first thread is the main actor's; the app runs there until it exits.
            MainActor.assumeIsolated { AppRuntime.run(command: command, services: services) }
            exit(0)
        } catch {
            AppOutput.failed("RDX: platform services could not be initialized.", error: error)
            exit(1)
        }
    }
} catch {
    AppOutput.error("RDX: invalid arguments.\n" + AppArguments.usage)
    exit(2)
}
