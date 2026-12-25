import AppKit
import RDXCore

/// What the app's menus ask of the shell that owns them.
@MainActor
@objc protocol AppMenuActions: NSObjectProtocol {
    func pasteGuestLink(_ sender: Any?)
}

/// The main menu. The viewer's menus hold only what serves its own windows, the session and
/// guest windows: the home window, with Settings, the updater, the Welcome, the palette, the
/// pages and the search, is the interface's, and so are the keys that went with them. While the
/// remote desktop has the keyboard, every key the menu has no item for belongs to the remote
/// computer: the video view asks this menu first (`VideoView.performKeyEquivalent`), and the
/// menu answers only for its own items.
///
/// In a full screen session that takes the system's keys (`SystemKeyInputs`), the menu keeps
/// only Ctrl+Cmd+F and the Display chords: Quit and Close go to the remote computer too.
@MainActor
final class AppMainMenu: NSMenu {
    /// Whether the remote desktop has the keyboard.
    var isKeyboardRemote: () -> Bool = { NSApplication.shared.keyWindow?.firstResponder is VideoView }
    /// Whether the session in the key window takes the system's keys for the remote computer:
    /// then the menu keeps only what `KeyRules.keepsMenuKey` names for its `shortcutKeys`.
    var isCapturingSystemKeys: () -> Bool = { (NSApplication.shared.keyWindow as? SessionWindow)?.wantsSystemKeys ?? false }
    /// The shortcut keys of the session in the key window; the standard ones for any other.
    var shortcutKeys: () -> ShortcutKeys = { (NSApplication.shared.keyWindow as? SessionWindow)?.model.shortcutKeys ?? .standard }
    /// Keeps the Send Keys submenu's delegate: a menu holds its delegate weakly.
    var sendKeys: SendKeysMenu?
    /// Keeps the Display menu's controller, which is also its delegate.
    var displays: DisplayMenu?

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard isKeyboardRemote() else { return super.performKeyEquivalent(with: event) }
        if isCapturingSystemKeys(),
           !KeyRules.keepsMenuKey(characters: event.charactersIgnoringModifiers, flags: event.modifierFlags, keys: shortcutKeys()) {
            return false
        }
        return items.contains { $0.submenu?.performKeyEquivalent(with: event) ?? false }
    }
}

/// The Send Keys submenu of the Window menu: the key window's session offers the keys its
/// host's platform needs and this computer would take for itself.
@MainActor
final class SendKeysMenu: NSObject, NSMenuDelegate {
    private let items: () -> [SendKeysItem]

    init(items: @escaping () -> [SendKeysItem]) {
        self.items = items
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        for item in items() {
            let entry = NSMenuItem(title: item.title, action: #selector(SessionWindow.sendKeysFromMenu(_:)), keyEquivalent: "")
            entry.representedObject = item
            menu.addItem(entry)
        }
    }
}

/// The Display menu: the key window's session offers its host's displays, a mark on the one
/// shown, then Next and Previous. The chords are the items' own key equivalents, so that the
/// main menu takes them locally while the remote desktop has the keyboard (`AppMainMenu`); a
/// key the video view read itself would go to the remote computer.
///
/// The items stand ready between uses, rebuilt when the key window's list changes, because a
/// key equivalent is looked up without the menu being opened.
@MainActor
final class DisplayMenu: NSObject, NSMenuDelegate {
    let menu = NSMenu(title: Words.display.title)
    private var built: [DisplayMenuEntry] = []
    private var builtKeys = ShortcutKeys.standard

    override init() {
        super.init()
        menu.delegate = self
        refresh()
    }

    /// The list of the key window's session; none when another window is key.
    private var list: DisplayList? { (NSApplication.shared.keyWindow as? SessionWindow)?.model.displayList }

    /// The shortcut keys of the key window's session, whose modifiers the chords carry.
    private var sessionKeys: ShortcutKeys { (NSApplication.shared.keyWindow as? SessionWindow)?.model.shortcutKeys ?? .standard }

    /// Rebuilds the items when what they say, or the modifiers of their chords, has changed.
    func refresh() {
        let entries = DisplayChoices.entries(for: list)
        let keys = sessionKeys
        guard entries != built || keys != builtKeys else { return }
        built = entries
        builtKeys = keys
        menu.removeAllItems()
        for item in Self.menuItems(for: entries, keys: keys) { menu.addItem(item) }
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        refresh()
    }

    /// The items for `entries`. A choice carries its place in the host's list as its tag and is
    /// resolved against the list when it runs; none has a target, so the key window answers.
    static func menuItems(for entries: [DisplayMenuEntry], keys: ShortcutKeys) -> [NSMenuItem] {
        entries.map { entry in
            let item: NSMenuItem
            switch entry.kind {
            case .separator: return .separator()
            case .note:
                // No action, so the menu never enables it.
                return NSMenuItem(title: entry.title, action: nil, keyEquivalent: "")
            case .command(.choose(let position)):
                item = NSMenuItem(title: entry.title, action: #selector(SessionWindow.selectDisplayFromMenu(_:)), keyEquivalent: "")
                item.tag = position
            case .command(.next):
                item = NSMenuItem(title: entry.title, action: #selector(SessionWindow.nextDisplayFromMenu(_:)), keyEquivalent: "")
            case .command(.previous):
                item = NSMenuItem(title: entry.title, action: #selector(SessionWindow.previousDisplayFromMenu(_:)), keyEquivalent: "")
            }
            if let chord = entry.chord {
                item.keyEquivalent = chord
                item.keyEquivalentModifierMask = KeyRules.displayModifiers(keys)
            }
            item.state = entry.isOn ? .on : .off
            item.isHidden = entry.isHidden
            return item
        }
    }
}

@MainActor
enum AppMenus {
    /// The menu bar of the app. `actions` is the shell that takes a pasted guest link; without
    /// one the item has no one to answer it and stays disabled.
    static func build(actions: AppMenuActions?) -> AppMainMenu {
        let menu = AppMainMenu()
        let window = windowMenu(menu)
        let display = DisplayMenu()
        menu.displays = display
        for submenu in [appMenu(actions), display.menu, window] {
            let item = NSMenuItem()
            item.submenu = submenu
            menu.addItem(item)
        }
        return menu
    }

    private static func appMenu(_ actions: AppMenuActions?) -> NSMenu {
        let menu = NSMenu(title: Identity.executableName)
        let paste = menu.addItem(withTitle: Words.all.pasteGuestLink, action: #selector(AppMenuActions.pasteGuestLink(_:)), keyEquivalent: "")
        paste.target = actions
        menu.addItem(.separator())
        menu.addItem(withTitle: quitApp(appName: Identity.executableName), action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        return menu
    }

    /// Window shortcuts other than Close and full screen are left out on purpose: a
    /// shortcut here is taken from the remote session (`README.md`, "Keys while the video
    /// has the keyboard").
    private static func windowMenu(_ main: AppMainMenu) -> NSMenu {
        let menu = NSMenu(title: Words.all.menuWindow)
        menu.addItem(withTitle: Words.all.menuMinimize, action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "")
        menu.addItem(withTitle: Words.all.close, action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        let fullscreen = menu.addItem(withTitle: Words.all.menuEnterFullScreen, action: #selector(NSWindow.toggleFullScreen(_:)), keyEquivalent: "f")
        fullscreen.keyEquivalentModifierMask = [.control, .command]
        menu.addItem(.separator())
        // The target stays nil, so the key window answers, and only a session window can.
        menu.addItem(withTitle: Words.all.fitToRemoteScreen, action: #selector(SessionWindow.fitToRemoteScreen(_:)), keyEquivalent: "")
        let sendKeys = NSMenuItem(title: pillCommandLabel(command: .sendKeys, isOn: false), action: #selector(SessionWindow.sendKeysMenu(_:)), keyEquivalent: "")
        let keys = SendKeysMenu { (NSApplication.shared.keyWindow as? SessionWindow)?.sendKeysItems ?? [] }
        let submenu = NSMenu(title: pillCommandLabel(command: .sendKeys, isOn: false))
        submenu.delegate = keys
        sendKeys.submenu = submenu
        main.sendKeys = keys
        menu.addItem(sendKeys)
        return menu
    }
}
