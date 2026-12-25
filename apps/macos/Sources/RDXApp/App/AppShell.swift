import AppKit
import Darwin
import os
import RDXCore

/// What the instance asks of the shell, on the core's threads. Each call only hands off to
/// the main queue and returns: the instance calls from a thread of its own, or from inside
/// the shell's call into it, and waits for nothing. This object must not hold the
/// `AppInstance` (the instance holds this).
final class ShellBridge: SessionWindows, AppLifetime {
    @MainActor weak var shell: AppShell?

    func openSession(window: UInt64) {
        DispatchQueue.main.async { [weak self] in self?.shell?.openSession(window) }
    }

    func closeSession(window: UInt64) {
        DispatchQueue.main.async { [weak self] in self?.shell?.closeSession(window) }
    }

    func raiseHome() {
        DispatchQueue.main.async { [weak self] in self?.shell?.raiseHome() }
    }

    func end() {
        DispatchQueue.main.async { [weak self] in self?.shell?.appEnded() }
    }
}

/// The app as the channel's instance: the session windows it keeps, the lifetime the instance
/// decides, and the menu commands. The home window is the interface's, which the app only
/// opens; every decision about the windows it keeps is the router's.
@MainActor
final class AppShell: NSObject, NSApplicationDelegate, AppMenuActions {
    private let launch: AppLaunch
    private let claimed: ClaimedApp
    private let services: PlatformServices
    private let bridge = ShellBridge()
    private var instance: AppInstance?
    private var router = WindowRouter()
    private var windows: [Int: SessionWindow] = [:]
    /// The guest link windows, by the router's number for them: windows of their own, apart
    /// from the owner's sessions, each with a session of its own.
    private var guestWindows: [Int: GuestWindow] = [:]
    /// Links the app was opened with, before its instance started (`application(_:open:)`).
    /// They are held for no longer than that, and nothing else reads them.
    private var pendingLinks: [URL] = []
    private var isQuitting = false
    /// A hand-over of the home window is under way: the interface was just opened and is
    /// watched, or the launch alert or a repair is up. Another request meanwhile opens nothing.
    private var isHandingOver = false
    /// Modal guest-link prompts currently on screen, counted as open windows so `Instance`
    /// never settles and exits while the person is answering a confirmation or refusal dialog.
    private var openGuestPrompts: UInt32 = 0
    /// The rule for what is offered when the window does not open, for this process's life.
    private let recovery = launchRecovery()
    private var isEnded = false

    init(launch: AppLaunch, claimed: ClaimedApp, services: PlatformServices) {
        self.launch = launch
        self.claimed = claimed
        self.services = services
        super.init()
        bridge.shell = self
    }

    // MARK: Starting

    func applicationDidFinishLaunching(_ notification: Notification) {
        do {
            instance = try claimed.start(launch: launch, services: services, windows: bridge, lifetime: bridge)
        } catch ClaimError.Failed(let message) {
            AppOutput.error(appNotStarted(reason: message))
            exit(1)
        } catch {
            AppOutput.error(appNotStarted(reason: "the app could not start."))
            exit(1)
        }
        // A bootstrap launch opens no window: the CLI's request opens one when a host admits
        // it, and `rdx join --list` works without any. A launch by a guest link opens the
        // guest's window and not the owner's list of devices. A launch of the home window
        // hands it to the interface, and the app ends once that opened, where nothing keeps it.
        let links = pendingLinks
        pendingLinks = []
        if launch.kind() == .home && links.isEmpty { handHomeOver() }
        openGuestLinks(links)
        // A link that was cancelled or refused opened no window: the instance reads an app
        // with none as over, and the app ends instead of sitting there with nothing.
        if launch.kind() == .home && !links.isEmpty { reportWindows() }
    }

    /// A URL was opened with the app: the link a guest was sent (`rdx://guest/…`, or the
    /// `https` link itself). The system calls this as the app starts when the URL started it,
    /// and then possibly before `applicationDidFinishLaunching` has started the instance, so
    /// such a URL waits for it. A URL is never passed on in argv: this is the one way in.
    func application(_ application: NSApplication, open urls: [URL]) {
        guard instance != nil else {
            pendingLinks.append(contentsOf: urls)
            return
        }
        openGuestLinks(urls)
    }

    /// The first window shown makes the app a regular one, with a Dock icon and a menu bar.
    /// The app starts without them (`AppRuntime.run`): a CLI's bootstrap shows nothing until a
    /// host admits it, and a launch with no arguments hands the home window to the interface
    /// and ends.
    private func becomeRegular() {
        guard NSApplication.shared.activationPolicy() != .regular else { return }
        NSApplication.shared.setActivationPolicy(.regular)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }

    // MARK: The home window

    private static let interfaceLog = Logger(subsystem: Identity.bundleIdentifier, category: "interface")

    /// The home window is the GPUI interface's, which travels in this app's bundle
    /// (`Contents/Helpers`): every request for it opens the interface, whose own launch raises
    /// the copy that runs. LaunchServices opens it as an app of its own, so it answers for its
    /// own privacy access and outlives this app. Every hand-over is watched until the
    /// interface's window opened or the watch gave it up (`InterfaceWatch`, the core's rule).
    /// Until the watch is over (alert and repair included) the hand-over counts to the instance
    /// as one more open window, so that the app, where nothing else keeps it, ends with the
    /// interface started and never before; a session window still keeps it.
    ///
    /// Where no interface is there, the system did not start it, or it ended before its window
    /// opened, the app says so in one alert (`LaunchAlert`) that offers Repair, which the person
    /// presses and nothing else runs, and Quit. How often it comes back is the core's rule
    /// (`LaunchRecovery`); when that offers nothing the app logs one line and ends where no
    /// window keeps it. Only one hand-over, alert or repair is under way at a time: a request
    /// for the home window meanwhile opens nothing (issue #722).
    private func handHomeOver(afterRepair repair: AppRepair? = nil) {
        guard !isQuitting, !isHandingOver else { return }
        isHandingOver = true
        // Tell the instance before any modal launch alert or repair starts so a closing owner
        // cannot settle open == 0 and exit out from under the handover.
        reportWindows()
        // Begun just before the interface is opened: it writes the record the interface reads.
        let watch = interfaceWatchBegin(repair: repair)
        switch interfaceBundle() {
        case .missing(let reason):
            Self.interfaceLog.notice("The interface was not opened: \(reason, privacy: .public)")
            settle(watch.notOpened(why: .missing), watch)
        case .found(let path):
            openInterface(at: URL(fileURLWithPath: path, isDirectory: true), watch: watch)
        }
    }

    private func openInterface(at bundle: URL, watch: InterfaceWatch) {
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.createsNewApplicationInstance = true
        configuration.activates = true
        // Empty, but in a development build that asks for the launch fault.
        configuration.arguments = developmentInterfaceArguments()
        // The system lets the app it opens take the front only where the active app yields to
        // it.
        if let identifier = Bundle(url: bundle)?.bundleIdentifier {
            NSApplication.shared.yieldActivation(toApplicationWithBundleIdentifier: identifier)
        }
        NSWorkspace.shared.openApplication(at: bundle, configuration: configuration) { [weak self] interface, error in
            // The error's domain and code only: its text can name a path of this account's.
            let failure = error.map { "\(($0 as NSError).domain) \(($0 as NSError).code)" }
            DispatchQueue.main.async { self?.interfaceStarted(interface, failure: failure, watch: watch) }
        }
    }

    private func interfaceStarted(_ interface: NSRunningApplication?, failure: String?, watch: InterfaceWatch) {
        guard !isQuitting else { return }
        if let failure {
            Self.interfaceLog.error("The interface did not open (\(failure, privacy: .public))")
            settle(watch.notOpened(why: .notStarted), watch)
            return
        }
        // Looks about every 200 ms, as the core's watch expects; the watch ends by its own clock.
        Task { @MainActor [weak self] in
            while !Task.isCancelled {
                guard let self, !self.isQuitting else { return }
                let state = watch.check(isEnded: interface?.isTerminated ?? false)
                if state != .pending {
                    self.settle(state, watch)
                    return
                }
                try? await Task.sleep(for: .milliseconds(200))
            }
        }
    }

    /// The watch's word: the hand-over is over, or the failure flow begins.
    private func settle(_ state: WatchState, _ watch: InterfaceWatch) {
        guard !isQuitting else { return }
        switch state {
        case .pending:
            return
        case .opened, .unconfirmed:
            Self.interfaceLog.notice("The interface launch ended: \(Self.word(state), privacy: .public)")
            isHandingOver = false
            // Told now: an app with no window and nothing else to do ends here.
            reportWindows()
        case .failed:
            Self.interfaceLog.error("The interface launch ended: \(Self.word(state), privacy: .public)")
            offerRecovery(after: watch)
        }
    }

    private static func word(_ state: WatchState) -> String {
        switch state {
        case .pending: "pending"
        case .opened: "opened"
        case .failed: "failed"
        case .unconfirmed: "unconfirmed"
        }
    }

    /// What the core's rule offers after a launch, or a repair after one, failed: the alert,
    /// or nothing more.
    private func offerRecovery(after watch: InterfaceWatch) {
        guard !isQuitting else { return }
        switch recovery.onFailure() {
        case .giveUp:
            Self.interfaceLog.error("The interface did not open, and no more is offered")
            endHandOver()
        case .alert:
            Self.interfaceLog.notice("The launch alert is shown")
            let words = launchAlertWords()
            switch LaunchAlert.ask(words) {
            case .quit:
                Self.interfaceLog.notice("The launch alert was answered: quit")
                endHandOver()
            case .repair:
                Self.interfaceLog.notice("The launch alert was answered: repair")
                recovery.onRepair()
                repair(afterFailed: watch, line: words.repairing)
            }
        }
    }

    /// Repair, with the progress window up: the bundled `rdx` runs off the main thread and
    /// the window stays live until it answers.
    private func repair(afterFailed watch: InterfaceWatch, line: String) {
        let progress = RepairProgress(line: line)
        progress.show()
        Task.detached(priority: .userInitiated) { [weak self] in
            let result = repairApp()
            await self?.repaired(result, after: watch, progress: progress)
        }
    }

    private func repaired(_ result: AppRepair, after watch: InterfaceWatch, progress: RepairProgress) {
        progress.close()
        guard !isQuitting else { return }
        switch result {
        case .done:
            Self.interfaceLog.notice("The repair went through")
            isHandingOver = false
            handHomeOver(afterRepair: .done)
        case .failed:
            Self.interfaceLog.error("The repair did not go through")
            watch.repairFailed()
            offerRecovery(after: watch)
        }
    }

    /// Nothing more is offered, or Quit was pressed: the app ends where no window keeps it
    /// (a session window still does, and is left open).
    private func endHandOver() {
        isHandingOver = false
        reportWindows()
    }

    // MARK: Windows

    /// While the hand-over is watched, alerted or repaired it counts as one more open window
    /// (not running), so a session window that ends meanwhile does not let the instance end the
    /// app before the verdict or under the alert (the Windows shell does the same).
    private func reportWindows() {
        let counts = router.counts
        let handOver: UInt32 = isHandingOver ? 1 : 0
        instance?.windows(open: counts.open + handOver + openGuestPrompts, running: counts.running)
    }

    /// The owner admitted a session for a CLI's request, in the window `number`.
    func openSession(_ number: UInt64) {
        guard let instance, !isQuitting else { return }
        switch router.admit(window: number) {
        case .ignore:
            break
        case .nextAttempt(let id):
            windows[id]?.showNextAttempt()
        case .open:
            let window = SessionWindow(command: SessionCommand.admitted, admitted: (window: number, sessions: instance))
            open(window, admitted: number)
        }
    }

    /// The owner's session for `number` ended before it was the window's to keep: a terminal
    /// manages it. The window closes, and the terminal keeps the words.
    func closeSession(_ number: UInt64) {
        guard let id = router.slot(admitted: number)?.id else { return }
        windows[id]?.requestClose()
    }

    /// A later launch of the home window reached this app: the interface shows it.
    func raiseHome() {
        if !isQuitting { handHomeOver() }
    }

    private func open(_ window: SessionWindow, admitted: UInt64) {
        becomeRegular()
        let id = router.add(admitted: admitted)
        windows[id] = window
        window.isRunningChanged = { [weak self] isRunning in
            self?.router.setRunning(id, isRunning)
            self?.reportWindows()
        }
        window.didRequestClose = { [weak self] in self?.router.setClosing(id) }
        window.didFinish = { [weak self] in self?.finished(id, admitted: admitted) }
        // The instance hears of the window before the session starts in it.
        reportWindows()
        window.show(services: services)
    }

    private func finished(_ id: Int, admitted: UInt64?) {
        router.remove(id)
        windows[id] = nil
        // The owner learns that the person closed it, and calls off a recovery that waited.
        if let admitted { instance?.windowClosed(window: admitted) }
        reportWindows()
        quitOnceSessionsAreClosed()
    }

    // MARK: Guest links

    private func openGuestLinks(_ urls: [URL]) {
        guard !urls.isEmpty else { return }
        openGuestPrompts += 1
        reportWindows()
        defer {
            openGuestPrompts -= 1
            reportWindows()
        }
        for url in urls { openGuestLink(url.absoluteString) }
    }

    /// Opens a guest window for `link` (a URL's text, or text the person pasted) if the core reads it as a guest link and, where it asks,
    /// the person says so; otherwise says why, in the core's sentence. The link is read once
    /// to be asked about and once to be opened, and kept nowhere in between.
    private func openGuestLink(_ link: String) {
        guard !isQuitting else { return }
        becomeRegular()
        openGuestPrompts += 1
        reportWindows()
        defer {
            openGuestPrompts -= 1
            reportWindows()
        }
        switch GuestLinkIntake.read(link) {
        case .refused(let sentence):
            GuestPrompts.refuse(sentence)
        case .accepted(let check):
            if check.needsConfirmation && !GuestPrompts.confirm(check) { return }
            // The app may have been told to quit while the question was up.
            guard !isQuitting else { return }
            openGuestWindow(link, host: check.host)
        }
    }

    private func openGuestWindow(_ link: String, host: String) {
        let window = GuestWindow(host: host)
        do {
            try window.start(link: link)
        } catch {
            GuestPrompts.refuse(GuestLinkIntake.sentence(for: error))
            return
        }
        let id = router.add(admitted: nil)
        guestWindows[id] = window
        window.isRunningChanged = { [weak self] isRunning in
            self?.router.setRunning(id, isRunning)
            self?.reportWindows()
        }
        window.didRequestClose = { [weak self] in self?.router.setClosing(id) }
        window.didFinish = { [weak self] in
            self?.router.remove(id)
            self?.guestWindows[id] = nil
            self?.reportWindows()
            self?.quitOnceSessionsAreClosed()
        }
        reportWindows()
        window.show()
    }

    // MARK: Menu commands

    func pasteGuestLink(_ sender: Any?) {
        openGuestLink(GuestLinkIntake.pastedText())
    }

    // MARK: Ending

    /// The Dock icon was clicked with no window shown: the interface shows the home window. The
    /// Dock shows the icon only once a window made the app regular (`becomeRegular`).
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag && !isQuitting { handHomeOver() }
        return true
    }

    /// Quit closes every session first (each waits at most five seconds for its core), then
    /// the instance drains its owner's sessions and ends the app. The reply never comes: the
    /// instance's end is the process's. A Quit before the instance has started, such as a
    /// SIGTERM as the app opens, has no session and no instance to wait for, so the app ends
    /// at once.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if isEnded || instance == nil { return .terminateNow }
        if !isQuitting {
            isQuitting = true
            for window in windows.values { window.requestClose() }
            for window in Array(guestWindows.values) { window.requestClose() }
            quitOnceSessionsAreClosed()
        }
        return .terminateLater
    }

    func applicationWillTerminate(_ notification: Notification) {
        GlobalHotKeys.restoreAll()
    }

    private func quitOnceSessionsAreClosed() {
        guard isQuitting, windows.isEmpty, guestWindows.isEmpty else { return }
        instance?.quit()
    }

    /// Nothing keeps the app any more, it gave way to another build's launch, or Quit drained
    /// the owner. The process ends now: its instance lock is let go of a moment after the
    /// instance ended, and a process that lingers would hold the owner's lock and the
    /// pairing store from the next launch.
    func appEnded() {
        guard !isEnded else { return }
        isEnded = true
        GlobalHotKeys.restoreAll()
        for window in NSApplication.shared.windows { window.orderOut(nil) }
        exit(0)
    }
}

extension SessionCommand {
    /// The command of a window the app's owner opened: it has no target of its own, and
    /// the window never starts a session for one (`SessionWindow.admitted`).
    static let admitted = SessionCommand(
        target: .tailscale(""), insideTailscale: false, printsStats: false, window: nil, display: nil,
        faults: [], quality: .noFlags
    )
}
