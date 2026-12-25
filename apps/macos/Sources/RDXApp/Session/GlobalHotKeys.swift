import Darwin

/// The window server's global hotkeys (⌘Tab, ⌘Space, Mission Control, ⌘⇧3/4/5 and the rest),
/// which a full screen session turns off while it takes the system's keys for the remote
/// computer.
///
/// The calls are private ones of CoreGraphics (re-exported by SkyLight), which UTM and
/// VirtualBox use too; they need no permission. They are looked up at run time, so a system
/// without them leaves the keys as they were. The mode belongs to this process's connection
/// to the window server and ends with the process.
///
///     CGSConnectionID CGSMainConnectionID(void);
///     CGError CGSSetGlobalHotKeyOperatingMode(CGSConnectionID, uint32_t mode);  // 0 enable, 1 disable
@MainActor
enum GlobalHotKeys {
    private struct Calls {
        typealias Connection = @convention(c) () -> UInt32
        typealias SetMode = @convention(c) (UInt32, UInt32) -> Int32
        let connection: Connection
        let setMode: SetMode

        /// `RTLD_DEFAULT` of `<dlfcn.h>`, a macro Swift does not import: every image of the process.
        private static let everyImage = UnsafeMutableRawPointer(bitPattern: -2)

        static func resolve() -> Calls? {
            guard let connection = dlsym(everyImage, "CGSMainConnectionID"),
                  let setMode = dlsym(everyImage, "CGSSetGlobalHotKeyOperatingMode") else { return nil }
            return Calls(connection: unsafeBitCast(connection, to: Connection.self),
                         setMode: unsafeBitCast(setMode, to: SetMode.self))
        }

        func apply(_ mode: UInt32) -> Bool {
            setMode(connection(), mode) == 0
        }
    }

    private static let enable: UInt32 = 0
    private static let disable: UInt32 = 1
    private static let calls = Calls.resolve()
    /// The window that turned them off. The mode is the process's, not a window's, so a window
    /// that did not turn them off does not turn them back on.
    private static var holder: ObjectIdentifier?

    /// Turns the hotkeys off for `owner`. False when the system refused or has no such call; the
    /// keys then stay the system's.
    @discardableResult
    static func disable(for owner: AnyObject) -> Bool {
        guard let calls, calls.apply(disable) else { return false }
        holder = ObjectIdentifier(owner)
        return true
    }

    /// Turns them on again, if `owner` is the one that turned them off.
    static func restore(for owner: AnyObject) {
        guard holder == ObjectIdentifier(owner) else { return }
        restoreAll()
    }

    /// Turns them on again whoever turned them off: the app is ending.
    static func restoreAll() {
        guard holder != nil else { return }
        // A refusal leaves the mode as it is; the connection ends with the process.
        if calls?.apply(enable) == true { holder = nil }
    }
}
