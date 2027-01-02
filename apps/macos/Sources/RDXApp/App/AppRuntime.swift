import AppKit
import Darwin
import os
import RDXCore

public final class AppLogSink: LogSink {
    private static let sessionLogger = Logger(subsystem: Identity.bundleIdentifier, category: "session")
    private static let attemptLogger = Logger(subsystem: Identity.bundleIdentifier, category: "attempt")
    private static let pathLogger = Logger(subsystem: Identity.bundleIdentifier, category: "path")
    private static let inputLogger = Logger(subsystem: Identity.bundleIdentifier, category: "input")
    private static let mediaLogger = Logger(subsystem: Identity.bundleIdentifier, category: "media")
    private static let audioLogger = Logger(subsystem: Identity.bundleIdentifier, category: "audio")

    public init() {}

    public func log(level: LogLevel, category: LogCategory, message: String) {
        let logger: Logger
        switch category {
        case .session: logger = Self.sessionLogger
        case .attempt: logger = Self.attemptLogger
        case .path: logger = Self.pathLogger
        case .input: logger = Self.inputLogger
        case .media: logger = Self.mediaLogger
        case .audio: logger = Self.audioLogger
        }
        switch level {
        case .error: logger.error("\(message, privacy: .private)")
        case .notice: logger.notice("\(message, privacy: .private)")
        case .info: logger.info("\(message, privacy: .private)")
        case .debug: logger.debug("\(message, privacy: .private)")
        }
    }
}

@MainActor
public enum AppRuntime {
    /// The app as the channel's instance, for a launch with no arguments or a CLI's
    /// bootstrap. The instance decides when the app ends (`AppShell.appEnded`), and the
    /// process exits there: this does not return.
    public static func run(launch: AppLaunch, claimed: ClaimedApp, services: PlatformServices) {
        let app = ViewerApplication.shared
        // Every launch starts without a Dock icon and a menu bar, and the first window makes the
        // app a regular one (`AppShell.becomeRegular`): a CLI's bootstrap opens no window until
        // a host admits it, and a launch with no arguments hands the home window to the
        // interface and ends where no window keeps the app.
        app.setActivationPolicy(.accessory)
        let shell = AppShell(launch: launch, claimed: claimed, services: services)
        app.delegate = shell
        install(AppMenus.build(actions: shell), in: app)
        quitOnTerminate()
        withExtendedLifetime(shell) { app.run() }
    }

    /// Step 1's hand form on the development channel (`RDXMain <device>`): one session
    /// window, no instance, and the process ends with the window.
    public static func run(command: SessionCommand, services: PlatformServices) {
        let app = ViewerApplication.shared
        app.setActivationPolicy(.regular)
        let delegate = HandFormDelegate(command: command, services: services)
        app.delegate = delegate
        install(AppMenus.build(actions: nil), in: app)
        quitOnTerminate()
        withExtendedLifetime(delegate) { app.run() }
    }

    /// Kept for the process's life: the source that turns SIGTERM into Quit.
    private static var terminate: DispatchSourceSignal?

    /// SIGTERM, which `rdx update` sends an older copy of the app before it removes it, quits
    /// the app as its Quit command does, so its sessions close and its owner drains, instead
    /// of the process ending where it stands. The signal's own action becomes a handler that
    /// does nothing, rather than SIG_IGN, which a program this process starts would inherit;
    /// the dispatch source sees the signal either way.
    ///
    /// Quit starts from the run loop, as the menu's Quit does, never inside the source's own
    /// block: the app answers Quit later (`.terminateLater`) from blocks on the main queue, and
    /// AppKit waits for that answer inside `terminate`, where a main-queue block that is still
    /// running lets no other main-queue block run. Quit so started waited for good.
    static func quitOnTerminate() {
        var action = sigaction()
        action.__sigaction_u = __sigaction_u(__sa_handler: { _ in })
        sigemptyset(&action.sa_mask)
        // A handler that interrupts a blocking call would make it fail with EINTR.
        action.sa_flags = SA_RESTART
        sigaction(SIGTERM, &action, nil)
        let source = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
        source.setEventHandler {
            RunLoop.main.perform(inModes: [.common]) { NSApplication.shared.terminate(nil) }
        }
        source.resume()
        terminate = source
    }

    private static func install(_ menu: AppMainMenu, in app: NSApplication) {
        app.mainMenu = menu
        // The Window menu is the last one: AppKit lists the open windows in it.
        app.windowsMenu = menu.items.last?.submenu
    }
}

@MainActor
private final class HandFormDelegate: NSObject, NSApplicationDelegate {
    private let command: SessionCommand
    private let services: PlatformServices
    private var window: SessionWindow?
    private var quitPending = false

    init(command: SessionCommand, services: PlatformServices) {
        self.command = command
        self.services = services
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let window = SessionWindow(command: command)
        window.isHandForm = true
        self.window = window
        window.didFinish = { [weak self] in
            guard let self else { return }
            if self.quitPending { NSApplication.shared.reply(toApplicationShouldTerminate: true) }
            else { NSApplication.shared.terminate(nil) }
        }
        window.show(services: services)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let window, !window.finished else { return .terminateNow }
        quitPending = true
        window.requestClose()
        return window.finished ? .terminateNow : .terminateLater
    }

    func applicationWillTerminate(_ notification: Notification) {
        GlobalHotKeys.restoreAll()
        exit(window?.exitStatus ?? 0)
    }
}

@MainActor
private final class ViewerApplication: NSApplication {
    override func sendEvent(_ event: NSEvent) {
        if event.type == .keyUp && event.modifierFlags.contains(.command) {
            keyWindow?.sendEvent(event)
        } else {
            super.sendEvent(event)
        }
    }
}
