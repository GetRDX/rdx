//! The command palette: which commands exist, how typed text filters them, and how a command
//! becomes work. Commands that map to the CLI are built as CLI words and go through the CLI's own
//! parser, so the grammar here cannot drift from `rdx --help`.
use super::state::Reload;
use super::ui::theme::ThemeKind;
use crate::discovery::safe_text;
use crate::{devices, host_access, host_lan, Action};

// A Windows build that cannot host answers `/host up` with that instead.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
const BACKGROUND_START_NOTICE: &str = "Use /host detach or /host daemon for background hosting.";
const QR_IN_CARD_NOTICE: &str = "A background start shows no code here. The QR code is in the code card: press c on the Host tab, then q.";
const JOIN_UNAVAILABLE: &str = "Joining is not available in this build.";
/// Longest `/join` or `/open` target: the longest DNS name.
const MAX_TARGET: usize = 253;

/// What a confirmation card says before a stateful command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirm {
    pub title: &'static str,
    pub body: &'static str,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Refresh,
    Devices,
    Doctor,
    Help,
    Log,
    Quit,
    Theme,
    Settings,
    Forget,
    Name,
    /// Which groups of the device list show (`rdx devices groups`).
    Groups,
    /// Whether the LAN hosts this computer joins are told its name. Only a build that joins
    /// a LAN host from macOS or Windows reports one.
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    ShareName,
    /// The RDX app's saved settings (`rdx viewer`), offered beside `ShareName`.
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    ViewerSettings,
    /// The quality settings the RDX app remembers (`rdx quality`), offered beside `ViewerSettings`.
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    Quality,
    /// `rdx update [<machine>] [--check]`: the newest `rdx` of this build's channel, here or
    /// on another computer.
    Update,
    Track,
    Untrack,
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    HostCode,
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    HostUp,
    /// Save whether hosts listen on this network, or show where that stands.
    HostLan,
    /// Mint one guest link and share this screen through the named splice.
    HostGuest,
    HostMedia,
    /// Save whether this computer's host shares its sound, or show where that stands.
    HostAudio,
    /// Save whether this computer's host allows viewer microphones, manage the driver, or show status.
    HostMic,
    /// Save whether the RDX account's page can open this computer (RDX Hosted), or show it.
    HostWeb,
    /// Set, clear or reset attempts on the Web Connect connection password.
    HostWebPassword,
    /// Save whether direct peer-to-peer upgrades are allowed for Web Connect and guest links.
    HostP2p,
    /// Who this computer's host lets in over Tailscale: the card, which changes nothing.
    HostAccess,
    /// The lines that grant access, in the same card.
    HostAccessSnippet,
    // Never built in a Windows build without the app catalog, which cannot join.
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    Join,
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    Disconnect,
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    Open,
    /// One application's window of a Mac's host (`rdx stream`), where the RDX app runs.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    Stream,
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    Detach,
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    Listen,
    /// Sign in to the RDX account in the account card (`account`), with the email if typed.
    SignIn,
    /// CLI words that run the command, and the card to show first, if any.
    Cli(&'static [&'static str], Option<Confirm>, Reload),
}

#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// The words after `/`, for example `host detach`.
    pub name: &'static str,
    pub arg: Option<&'static str>,
    pub summary: &'static str,
    kind: Kind,
}

impl Entry {
    fn word_count(&self) -> usize {
        self.name.split(' ').count()
    }

    /// `/detach` closes the open session at once, and its letters begin the second word of
    /// `host detach`, which a few typed letters ran before it existed. It is therefore offered
    /// only for its whole name, so a partial word never closes a session.
    fn needs_whole_name(&self) -> bool {
        matches!(self.kind, Kind::Detach)
    }

    /// The name `/autojoin` had before, and still the CLI's word for it. Typing it finds and
    /// runs the command; the list shows only the command's own name.
    fn alias(&self) -> Option<&'static str> {
        matches!(self.kind, Kind::Listen).then_some("listen")
    }

    /// Whether the list and Tab offer this command. Linux turns `stream` and Web Connect
    /// away with the CLI's words whatever the build. `/viewer` and `/quality` are the RDX
    /// app's settings, so they are offered exactly where the build can have the app
    /// (`component::has_app`: every development build, and a release build with its catalog);
    /// a build without it hides them, though typed in full they still get the CLI's answer.
    #[cfg(target_os = "linux")]
    fn is_listed(&self) -> bool {
        match self.kind {
            Kind::Stream | Kind::HostWeb | Kind::HostWebPassword | Kind::HostP2p => false,
            Kind::ViewerSettings | Kind::Quality => crate::component::has_app(),
            _ => true,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn is_listed(&self) -> bool {
        match self.kind {
            Kind::HostMic => super::host_mic::IS_SUPPORTED,
            _ => true,
        }
    }

    /// Whether the first words typed are this command's name, or its alias.
    fn is_named_by(&self, typed: &[&str]) -> bool {
        let is_spelled = |name: &str| {
            let names = name.split(' ');
            typed.len() >= names.clone().count()
                && typed
                    .iter()
                    .zip(names)
                    .all(|(word, name)| word.eq_ignore_ascii_case(name))
        };
        is_spelled(self.name) || self.alias().is_some_and(is_spelled)
    }

    /// How well the typed words name this command; None when they do not.
    fn fit(&self, typed: &[&str]) -> Option<i32> {
        let head = typed[..self.word_count().min(typed.len())].join(" ");
        let is_partial = !head.is_empty() && !head.eq_ignore_ascii_case(self.name);
        if self.needs_whole_name() && is_partial {
            return None;
        }
        let by_alias = self.alias().and_then(|alias| score(&head, alias));
        score(&head, self.name).max(by_alias)
    }
}

const LOGOUT: Confirm = Confirm {
    title: "Sign out of RDX?",
    body: "This computer forgets your RDX sign-in. Web Connect, guest links and app streaming stop until you sign in again.",
};
const REVOKE_DEVICE: Confirm = Confirm {
    title: "Sign out this device?",
    body: "It will need to sign in again before it can use your RDX account.",
};
const REVOKE_OTHER_DEVICES: Confirm = Confirm {
    title: "Sign out all other devices?",
    body: "They will need to sign in again before they can use your RDX account.",
};
const REVOKE_GUEST_LINK: Confirm = Confirm {
    title: "Revoke guest link?",
    body:
        "Anyone using this link is disconnected within a few seconds, and the link stops working.",
};
const HOST_DOWN: Confirm = Confirm {
    title: "Stop hosting?",
    body: "Stops RDX hosting on this computer. A connected device loses its session.",
};
const DAEMON_REMOVE: Confirm = Confirm {
    title: "Remove sign-in startup?",
    body: "Stops hosting and removes RDX from starting at sign-in.",
};
/// `/forget-key` clears what this computer believes a Tailscale host by, so it says when to.
const FORGET_KEY: Confirm = Confirm {
    title: "Clear the saved host key?",
    body: "This computer then saves the next key that host signs with. Clear it only when RDX's pairing storage on that computer was reset.",
};
#[cfg(target_os = "macos")]
const HOST_RESET: Confirm = Confirm {
    title: "Reset startup state?",
    body: "Clears an interrupted startup removal. Device identity and pairings are kept.",
};
// A build that cannot host cannot add the rule either: the card would promise an administrator
// prompt that never comes. Starting a host adds the rules by itself, so the card says what the
// command adds beyond that before Windows may ask for approval, which no output shows while the
// command runs.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
const ALLOW_FIREWALL: Confirm = Confirm {
    title: "Add the firewall rules now?",
    body: "Hosting adds RDX's Windows Firewall rules by itself when it starts. This adds any that are missing now and turns RDX's rules back on. Windows may ask for administrator approval.",
};

/// What the line of a running command adds, if anything. A Windows background start adds the
/// host's firewall rules first where a network the host serves lacks them, and so does `/host
/// allow-firewall`: Windows' consent prompt can come up while the command runs, and the line in
/// which the command says so is captured with the rest of its output, shown only once it ends.
/// Most starts change nothing, so it says "may".
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub fn running_note(label: &str) -> Option<&'static str> {
    const FIREWALL_MAY_ASK: &str =
        "Windows may ask for administrator approval to add RDX's firewall rules.";
    let is_firewall_step = matches!(label, "host detach" | "host daemon" | "host allow-firewall");
    is_firewall_step.then_some(FIREWALL_MAY_ASK)
}

/// Other builds add no firewall rules.
#[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
pub fn running_note(_label: &str) -> Option<&'static str> {
    None
}

const fn entry(
    name: &'static str,
    arg: Option<&'static str>,
    summary: &'static str,
    kind: Kind,
) -> Entry {
    Entry {
        name,
        arg,
        summary,
        kind,
    }
}

/// What a background start takes besides its name: the settings to save first.
// Written short, because the palette never cuts a usage and takes the room from its summary:
// the whole media flag leaves `host detach` no room for its summary in the 80-column
// window. `TAKES_ONLY` has the flags whole.
const BACKGROUND_FLAGS: Option<&str> = Some("[--[no-]lan|audio|mic|media…]");
/// The same flags in the sentence that turns away every other word.
const TAKES_ONLY: &str = "--lan, --no-lan, --audio, --no-audio, --mic, --no-mic, --media-inside-tailscale or --no-media-inside-tailscale";
/// What a sign-in start takes. On Windows it may also run with administrator rights; the
/// pairs share one bracket so the usage fits the palette's row at its smallest size
/// (`DAEMON_TAKES_ONLY` has the flags whole).
#[cfg(target_os = "windows")]
const DAEMON_FLAGS: Option<&str> = Some("[--[no-](lan|audio|mic|media…|elevated)]");
#[cfg(not(target_os = "windows"))]
const DAEMON_FLAGS: Option<&str> = BACKGROUND_FLAGS;
const DAEMON_TAKES_ONLY: &str = "--lan, --no-lan, --audio, --no-audio, --mic, --no-mic, --media-inside-tailscale, --no-media-inside-tailscale, --elevated or --no-elevated";
/// What `/name` takes. With the id alone it asks for the name in a card.
const NAME_ARGUMENTS: &str = "<id> [nickname|--clear]";
/// What `/viewer` takes: nothing to show the settings, a name to show one, and a value
/// after it to save that one (`on` or `off` for the switches, megabits or `default` for the
/// bitrate ceiling, a rate or `max` for the frame-rate cap, a codec or `auto` for the codec,
/// and the word of the choice for the rest). The palette's row holds the usage whole in the
/// smallest window, which leaves no room for the names: `/viewer` alone shows every setting
/// by name, and the usage notice gives the names and their values.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-app-catalog")),
    allow(dead_code)
)]
const VIEWER_ARGUMENTS: &str = "[<setting> [<value>]]";
const VIEWER_USAGE: &str = "Usage: /viewer [swap|inside-tailscale|system-shortcuts|statistics [on|off] | cursor [local|remote] | bitrate-ceiling [local|remote|cellular [2-1000|host|default]] | frame-rate [max|30|60|120|144|240] | codec [auto|av1|hevc|hevc444|h264] | shortcut-keys [standard|control-alt|control-shift|alt-shift] | session-window [window|fullscreen] | audio-delay [lowest|balanced|smoothest] | reconnect-for [30s|2m|10m|until-closed] | clipboard [on|off]]";
/// What `/quality` takes: nothing to show what is remembered, `default` to save the mode
/// and priority a new device starts with, `reset` to forget one device's settings or all.
/// The palette's row holds the usage whole in the smallest window, which leaves no room for
/// the priority flag: the usage notice names it.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-app-catalog")),
    allow(dead_code)
)]
const QUALITY_ARGUMENTS: &str = "[default auto|manual | reset <device>|--all]";
const QUALITY_USAGE: &str =
    "Usage: /quality [default auto|manual [--priority 0-4] | reset <device>|--all]";

const UPDATE_USAGE: &str = "Usage: /update [<machine>] [--check] | /update --repair";
/// The question before the RDX app is reinstalled, for a window that did not open.
const UPDATE_REPAIR: Confirm = Confirm {
    title: "Repair the RDX app?",
    body: "Reinstalls the RDX app that this rdx uses, in place of the copy that is installed.",
};
/// The question before another computer is asked to update; the card names the computer.
const UPDATE_OTHER: Confirm = Confirm {
    title: rdx_words::update::CONFIRM_TITLE,
    body: rdx_words::update::CONFIRM_BODY,
};
const UPDATE: Confirm = Confirm {
    title: rdx_words::update::LOCAL_CONFIRM_TITLE,
    body: rdx_words::update::LOCAL_CONFIRM_BODY,
};

const QUALITY_RESET: Confirm = Confirm {
    title: "Reset quality settings?",
    body: "Forgets this device's remembered quality settings, its notice choice included. It starts from the default again.",
};
const QUALITY_RESET_ALL: Confirm = Confirm {
    title: "Reset all quality settings?",
    body: "Forgets every device's remembered quality settings and notice choices. The default is kept, unless the file cannot be read: then it is replaced and the default goes too.",
};

/// Only commands that work. `host up` is listed only where the interface can host by itself,
/// and `join` only in a build that can join. An argument in brackets may be left out.
pub const CATALOG: &[Entry] = &[
    entry(
        "refresh",
        None,
        "Reload devices, pairings, doctor and host",
        Kind::Refresh,
    ),
    entry("devices", None, "Show saved pairings", Kind::Devices),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "join",
        Some("<target>"),
        "Join a Tailscale device, LAN address or saved host",
        Kind::Join,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "disconnect",
        None,
        "Disconnect the active session",
        Kind::Disconnect,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "open",
        Some(OPEN_ARGS),
        "Join in a window that outlives rdx tui",
        Kind::Open,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "stream",
        Some(STREAM_ARGS),
        "Show one app of a Mac's host in the RDX app",
        Kind::Stream,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "detach",
        None,
        "Move the session to its own window",
        Kind::Detach,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "autojoin",
        None,
        "Join hosts as they start hosting, on or off",
        Kind::Listen,
    ),
    entry(
        "forget",
        Some("<id>"),
        "Forget a saved pairing",
        Kind::Forget,
    ),
    entry(
        "name",
        Some(NAME_ARGUMENTS),
        "Name a saved pairing or a Tailscale machine, or clear its name",
        Kind::Name,
    ),
    entry(
        "forget-key",
        Some("<device>"),
        "Clear the key saved for a Tailscale host",
        Kind::Cli(
            &["devices", "forget-key"],
            Some(FORGET_KEY),
            Reload::Nothing,
        ),
    ),
    entry(
        "groups",
        Some("[show|hide <group>]"),
        "Show or hide a group of the device list",
        Kind::Groups,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "share-name",
        Some("[on|off]"),
        "Share this computer's name with hosts it joins",
        Kind::ShareName,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "viewer",
        Some(VIEWER_ARGUMENTS),
        "Show or save the RDX app's settings for its next session",
        Kind::ViewerSettings,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    entry(
        "quality",
        Some(QUALITY_ARGUMENTS),
        "Show or reset the quality settings the app remembers",
        Kind::Quality,
    ),
    entry(
        "track",
        Some("[name]"),
        "Choose which Tailscale machines are scanned",
        Kind::Track,
    ),
    entry(
        "untrack",
        Some("<name>"),
        "Stop tracking a Tailscale machine",
        Kind::Untrack,
    ),
    entry("doctor", None, "Show the capability report", Kind::Doctor),
    entry(
        "host detach",
        BACKGROUND_FLAGS,
        "Host in the background until sign-out",
        Kind::Cli(&["host", "--detach"], None, Reload::Host),
    ),
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    entry(
        "host up",
        Some("[--[no-]lan|audio|mic|media…]"),
        "Host from the interface until it closes",
        Kind::HostUp,
    ),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    entry(
        "host up",
        Some("[--qr] [--[no-]lan|audio|mic|media…]"),
        "Host from the interface until it closes",
        Kind::HostUp,
    ),
    entry(
        "host lan",
        Some("[on|off|reset-attempts]"),
        "Turn LAN hosting on or off, show it, or reset pairing attempts",
        Kind::HostLan,
    ),
    // Before `host guest`, whose two words also begin these commands' three.
    entry(
        "host guest list",
        None,
        "Show your guest links and their status",
        Kind::Cli(&["host", "guest", "list"], None, Reload::Nothing),
    ),
    entry(
        "host guest revoke",
        Some("<id>"),
        "Revoke a guest link so it stops working",
        Kind::Cli(
            &["host", "guest", "revoke"],
            Some(REVOKE_GUEST_LINK),
            Reload::Nothing,
        ),
    ),
    entry(
        "host guest",
        Some("[--seconds n] [--input] [--audio] [--mic]"),
        "Mint a guest link and share this screen; off turns it off",
        Kind::HostGuest,
    ),
    entry(
        "host media",
        Some("[inside-tailscale on|off]"),
        "Keep Tailscale media inside Tailscale, or show it",
        Kind::HostMedia,
    ),
    entry(
        "host audio",
        Some("[on|off]"),
        "Share this computer's sound, or show it",
        Kind::HostAudio,
    ),
    entry(
        "host mic",
        Some("[status|on|off|install|uninstall]"),
        "Allow viewer microphones, manage the driver, or show status",
        Kind::HostMic,
    ),
    // Before `host web`, whose two words also begin this command's three.
    entry(
        "host web password",
        Some("[clear|reset-attempts]"),
        "Set the password a browser needs to open this computer, remove it, or end its pause",
        Kind::HostWebPassword,
    ),
    entry(
        "host web",
        Some("[on|off]"),
        "Let your RDX account's page open this computer in a browser, or show it",
        Kind::HostWeb,
    ),
    entry(
        "host p2p",
        Some("[on|off]"),
        "Allow direct peer-to-peer for Web Connect and guest links, or show it",
        Kind::HostP2p,
    ),
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    entry(
        "host code",
        None,
        "Show a one-time pairing code",
        Kind::HostCode,
    ),
    // Before `host access`, whose two words also begin this command's three.
    entry(
        "host access snippet",
        Some("[device…|--all]"),
        "Show the lines that grant access",
        Kind::HostAccessSnippet,
    ),
    entry(
        "host access",
        None,
        "Show who may connect over Tailscale",
        Kind::HostAccess,
    ),
    entry(
        "host down",
        None,
        "Stop hosting",
        Kind::Cli(&["host", "down"], Some(HOST_DOWN), Reload::Host),
    ),
    entry(
        "host daemon",
        DAEMON_FLAGS,
        "Host now and at every sign-in",
        Kind::Cli(&["host", "--daemon"], None, Reload::Host),
    ),
    entry(
        "host daemon-remove",
        None,
        "Stop hosting and remove sign-in startup",
        Kind::Cli(
            &["host", "--daemon-remove"],
            Some(DAEMON_REMOVE),
            Reload::Host,
        ),
    ),
    #[cfg(target_os = "macos")]
    entry(
        "host reset",
        None,
        "Clear an interrupted startup removal",
        Kind::Cli(&["host", "reset"], Some(HOST_RESET), Reload::Host),
    ),
    #[cfg(target_os = "macos")]
    entry(
        "host permissions",
        None,
        "Show RDX Host's permission window",
        Kind::Cli(&["host", "permissions"], None, Reload::Host),
    ),
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    entry(
        "host allow-firewall",
        None,
        "Add firewall rules now; hosting adds them too",
        Kind::Cli(
            &["host", "allow-firewall"],
            Some(ALLOW_FIREWALL),
            Reload::Host,
        ),
    ),
    entry(
        "host status",
        Some("<target>"),
        "Show a host's status; for this computer, its own host",
        Kind::Cli(&["host", "status"], None, Reload::Nothing),
    ),
    entry(
        "host list --all",
        Some("[--redact]"),
        "List every host process, daemon registration, and who holds port 49379",
        Kind::Cli(&["host", "list", "--all"], None, Reload::Nothing),
    ),
    entry(
        "theme",
        Some("night|day|terminal"),
        "Switch the colour theme and save it",
        Kind::Theme,
    ),
    entry(
        "settings",
        None,
        "Interface, viewer, hosting, privacy",
        Kind::Settings,
    ),
    entry(
        "auth login",
        Some("[<email>]"),
        "Sign in to your RDX account with the code it emails",
        Kind::SignIn,
    ),
    entry(
        "auth status",
        None,
        "Show who is signed in here, and the plan",
        Kind::Cli(&["auth", "status"], None, Reload::Nothing),
    ),
    entry(
        "auth devices",
        None,
        "Show the devices signed in to your RDX account",
        Kind::Cli(&["auth", "devices"], None, Reload::Nothing),
    ),
    // Before `auth revoke`, whose two words also begin this command's three.
    entry(
        "auth revoke --others",
        None,
        "Sign out every device but this computer",
        Kind::Cli(
            &["auth", "revoke", "--others"],
            Some(REVOKE_OTHER_DEVICES),
            Reload::Nothing,
        ),
    ),
    entry(
        "auth revoke",
        Some("<id>"),
        "Sign out one device signed in to your RDX account",
        Kind::Cli(&["auth", "revoke"], Some(REVOKE_DEVICE), Reload::Nothing),
    ),
    entry(
        "auth logout",
        None,
        "Sign this computer out of your RDX account",
        Kind::Cli(&["auth", "logout"], Some(LOGOUT), Reload::Nothing),
    ),
    entry("log", None, "Show the activity log", Kind::Log),
    entry("help", None, "Show keys and commands", Kind::Help),
    entry(
        "version",
        None,
        "Show the RDX version",
        Kind::Cli(&["--version"], None, Reload::Nothing),
    ),
    entry(
        "update",
        Some("[<machine>] [--check] | --repair"),
        "Update rdx here or on another computer, or repair the RDX app",
        Kind::Update,
    ),
    entry("quit", None, "Leave the terminal interface", Kind::Quit),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Internal {
    Refresh,
    ShowPairings,
    ShowDoctor,
    Help,
    Log,
    Quit,
    Disconnect,
    Detach,
    /// Turn listening on or off; None toggles it.
    Listen(Option<bool>),
    /// Mint one guest link; its card opens once the host waits at the splice (`guest`).
    HostGuest(crate::host_guest::Command),
    /// Turn the guest link off.
    GuestOff,
    /// Track the Tailscale machine with this name; without one, open the track card.
    Track(Option<String>),
    /// Stop tracking the machine with this name.
    Untrack(String),
    Theme(ThemeKind),
    /// Open the Settings card.
    Settings,
    /// Open the account card, with the email if one was typed.
    SignIn(Option<String>),
    /// Open the card that sets the connection password (`/host web password`).
    WebPassword,
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    HostCode,
    /// Host from this interface: with these settings saved first, if they were given (the
    /// sound setting, the media route, then the LAN hosting setting, as the CLI saves them),
    /// and with code cards that open on their QR code.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    HostUp {
        flags: Flags,
        qr: bool,
    },
    /// Run `rdx host lan on` or `off`: save whether hosts listen on this network.
    LanHosting(bool),
    /// What `rdx host lan` prints is what the Host tab shows.
    ShowHost,
    /// Run `rdx host media inside-tailscale on` or `off`: save whether the media of
    /// sessions admitted over Tailscale stays inside Tailscale.
    MediaInsideTailscale(bool),
    /// What `rdx host media` prints: the Host tab's line, said in the notice as well.
    ShowHostMedia,
    /// Run `rdx host audio on` or `off`: save whether this computer's host shares its sound.
    SoundSharing(bool),
    /// What `rdx host audio` prints, said in the notice, with the tab shown.
    ShowHostAudio,
    /// Run `rdx host mic on` or `off`: save whether this computer's host allows viewer microphones.
    HostMic(bool),
    /// What `rdx host mic status` prints, said in the notice, with the Host tab shown.
    ShowHostMic,
    /// Run `rdx host p2p on` or `off`: save whether direct peer-to-peer upgrades are allowed.
    HostP2p(bool),
    /// What `rdx host p2p` prints, said in the notice, with the Host tab shown.
    ShowHostP2p,
    /// What `rdx host access` does with these words: show who may connect over Tailscale,
    /// or show the lines that grant access. The interface shows in a card what the command
    /// prints, so that no device's name goes to the activity log.
    HostAccess(host_access::Command),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub argv: Vec<String>,
    pub label: String,
    pub confirm: Option<Confirm>,
    pub reload: Reload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Notice(String),
    Internal(Internal),
    /// A forget request whose id the parser accepted; the reducer resolves it to a pairing.
    Forget {
        id: String,
    },
    /// A nickname for a pairing, or none to clear it. The parser accepted the id and the
    /// name; the reducer resolves the id to a pairing.
    Name {
        id: String,
        name: Option<String>,
    },
    /// A pairing to name in the card that `n` opens: `/name` with an id and nothing behind
    /// it. The parser accepted the id; the reducer resolves it to a pairing.
    AskName {
        id: String,
    },
    /// A target for the managed session; the viewer owner's target grammar judges it.
    Join {
        value: String,
    },
    /// A target to join in a window of its own, as `rdx join` would.
    Open {
        value: String,
    },
    /// As `Open`, for the display named, as `rdx join <target> --display` would, or for the
    /// application named by its bundle identifier, as `rdx stream <target> <app>` would.
    OpenOn {
        value: String,
        display: Option<u8>,
        app: Option<String>,
    },
    /// `/stream <target>` with no bundle identifier: the host's applications are listed, and the
    /// application `app` names (or the one picked in a card) is opened as `OpenOn` does.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[cfg_attr(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        allow(dead_code)
    )]
    StreamApps {
        value: String,
        app: Option<String>,
    },
    Run(Run),
}

/// Subsequence score: None when `query` does not occur in order in `name`; higher is better.
/// Runs of adjacent letters and word starts score more, and a shorter name wins a tie.
pub fn score(query: &str, name: &str) -> Option<i32> {
    // Nothing typed yet: every command ties, so the list keeps the catalog's order.
    if query.is_empty() {
        return Some(0);
    }
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let mut from = 0;
    let mut total = 0;
    let mut previous: Option<usize> = None;
    for wanted in query.to_lowercase().chars() {
        let index = from + name[from..].iter().position(|c| *c == wanted)?;
        total += 1;
        if previous.map_or(index == 0, |last| last + 1 == index) {
            total += 4;
        }
        if index == 0 || matches!(name[index - 1], ' ' | '-') {
            total += 2;
        }
        previous = Some(index);
        from = index + 1;
    }
    Some(total * 10 - name.len() as i32)
}

fn words(input: &str) -> Vec<&str> {
    input.trim_start_matches('/').split_whitespace().collect()
}

/// Commands that fit what was typed so far, best first; all of them for empty input. Only the
/// leading words that could name the command are scored, so arguments never hide it.
pub fn matches(input: &str) -> Vec<&'static Entry> {
    let typed = words(input);
    let mut scored: Vec<(i32, usize, &Entry)> = CATALOG
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.is_listed())
        .filter_map(|(index, entry)| entry.fit(&typed).map(|found| (found, index, entry)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, entry)| entry).collect()
}

/// The text Tab puts in the prompt: the chosen command's name, then any arguments already typed.
pub fn complete(input: &str, selected: usize) -> Option<String> {
    let entry = *matches(input).get(selected)?;
    let typed = words(input);
    let rest = typed.get(entry.word_count()..).unwrap_or_default();
    let mut text = entry.name.to_string();
    let takes_argument = entry.arg.is_some_and(|arg| !is_optional(arg));
    if takes_argument || !rest.is_empty() {
        text.push(' ');
        text.push_str(&rest.join(" "));
    }
    Some(text)
}

fn exact(typed: &[&str]) -> Option<&'static Entry> {
    CATALOG.iter().find(|entry| entry.is_named_by(typed))
}

/// The place for a saved pairing in what is typed: behind `/forget ` or `/name `. The
/// palette offers the saved pairings there.
pub struct PairingPlace {
    entry: &'static Entry,
    /// What is typed for the pairing so far, which narrows the pairings that are offered.
    pub typed: String,
}

impl PairingPlace {
    /// The input with `id` where the pairing was being typed. `/name` goes on to the
    /// nickname, so its id is followed by a space; the pairing is all `/forget` takes.
    pub fn with(&self, id: &str) -> String {
        let rest = match self.entry.kind {
            Kind::Forget => "",
            _ => " ",
        };
        format!("{} {id}{rest}", self.entry.name)
    }
}

/// Where the input stands at the place for a saved pairing: behind the space after
/// `/forget` or `/name`. All that follows `/forget` is typed for the pairing, which is the
/// only thing it takes. After `/name` it is one word, and the place ends with the space
/// behind it, where the nickname begins. None while the command is still being typed.
pub fn pairing_place(input: &str) -> Option<PairingPlace> {
    let typed = words(input);
    let entry = exact(typed.get(..1)?)?;
    let rest = &typed[1..];
    let is_word_open = !input.ends_with(char::is_whitespace);
    let typed = match (entry.kind, rest) {
        (Kind::Forget | Kind::Name, []) if !is_word_open => String::new(),
        (Kind::Forget, [_, ..]) => rest.join(" "),
        (Kind::Name, [pairing]) if is_word_open => (*pairing).to_owned(),
        _ => return None,
    };
    Some(PairingPlace { entry, typed })
}

/// Whether `typed` names `name` up to a prefix of its last word (for example `host web p` for
/// `host web password`).
fn is_prefix_of_name(name: &str, typed: &[&str]) -> bool {
    let words: Vec<&str> = name.split(' ').collect();
    if typed.len() < words.len() {
        return false;
    }
    let Some((last_name, init_names)) = words.split_last() else {
        return false;
    };
    let last_typed = typed[init_names.len()];
    init_names
        .iter()
        .zip(typed)
        .all(|(expected, got)| got.eq_ignore_ascii_case(expected))
        && last_name
            .get(..last_typed.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(last_typed))
}

/// The command Enter runs for what is typed: the highlighted row when it is a longer command
/// whose words `typed` is already prefixing (or explicitly highlighted via Down from its
/// shorter prefix), else the command `typed` names in full, and else the highlighted row.
fn chosen(typed: &[&str], input: &str, selected: usize) -> Option<&'static Entry> {
    let highlighted = matches(input).get(selected).copied();
    match (exact(typed), highlighted) {
        (Some(exact), Some(picked))
            if picked.word_count() > exact.word_count()
                && ((selected > 0 && typed.len() == exact.word_count())
                    || is_prefix_of_name(picked.name, typed)) =>
        {
            Some(picked)
        }
        (Some(exact), _) => Some(exact),
        (None, picked) => picked,
    }
}

/// The input that stands at the place for a saved pairing, where Enter on `input` would
/// run a command that takes one with none typed: `forget ` for `forget`, and for part of
/// that name while its row is highlighted. Enter goes on to it where pairings are offered
/// there, in place of answering with the usage. None for any other input.
pub fn before_pairing(input: &str, selected: usize) -> Option<String> {
    let typed = words(input);
    let entry = chosen(&typed, input, selected).filter(|_| !typed.is_empty())?;
    let takes_pairing = matches!(entry.kind, Kind::Forget | Kind::Name);
    let is_alone = typed.len() <= entry.word_count();
    (takes_pairing && is_alone).then(|| format!("{} ", entry.name))
}

/// The commands that join, by every name they are typed under.
fn is_join_word(word: &str) -> bool {
    matches!(word, "join" | "open" | "autojoin" | "listen")
}

/// Turns what was typed, and which row was highlighted, into something to do.
pub fn resolve(input: &str, selected: usize) -> Resolved {
    let typed = words(input);
    let notice = |text: &str| Resolved::Notice(text.to_string());
    match typed.as_slice() {
        [] => return notice("Type a command, for example /refresh."),
        ["host", "up", flags @ ..] => {
            if let Some(resolved) = host_up(flags) {
                return resolved;
            }
        }
        // `/detach` is left out: where joining is unavailable it is not a command, and the word
        // goes on finding `host detach` as it always did.
        [word, ..] if !crate::CAN_JOIN && is_join_word(word) => return notice(JOIN_UNAVAILABLE),
        // The CLI's spelling turns auto-join on, and never off.
        ["join", "--listen"] => return Resolved::Internal(Internal::Listen(Some(true))),
        _ => {}
    }
    let Some(entry) = chosen(&typed, input, selected) else {
        return notice("Unknown command. Type / to see the commands.");
    };
    let args = typed.get(entry.word_count()..).unwrap_or_default();
    match (entry.arg, args.is_empty()) {
        (None, false) => Resolved::Notice(format!("/{} takes no arguments.", entry.name)),
        (Some(arg), true) if !is_optional(arg) => {
            Resolved::Notice(format!("Usage: /{} {arg}", entry.name))
        }
        _ => build(entry, args),
    }
}

/// Whether a catalog argument may be left out: it is written in brackets.
fn is_optional(arg: &str) -> bool {
    arg.starts_with('[')
}

/// The settings a start's flags save, and the start under them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    /// `--lan` or `--no-lan`.
    pub lan: Option<bool>,
    /// `--media-inside-tailscale` or `--no-media-inside-tailscale`.
    pub media: Option<bool>,
    /// `--audio` or `--no-audio`.
    pub audio: Option<bool>,
    /// `--mic` or `--no-mic`.
    pub mic: Option<bool>,
}

/// The flags of a parsed start and the start itself. The parser wraps the start once for
/// each flag, in an order of its own that has changed before, and every reader of a start
/// looks through all of them: a reader of only the outermost one sees no start at all
/// under a flag it does not know.
pub(super) fn peel(mut action: &Action) -> (Flags, &Action) {
    let mut flags = Flags::default();
    loop {
        action = match action {
            Action::LanHosting { enabled, then } => {
                flags.lan = Some(*enabled);
                &**then
            }
            Action::SoundSharing { enabled, then } => {
                flags.audio = Some(*enabled);
                &**then
            }
            Action::MicForwarding { enabled, then } => {
                flags.mic = Some(*enabled);
                &**then
            }
            Action::MediaInsideTailscale { enabled, then } => {
                flags.media = Some(*enabled);
                &**then
            }
            start => return (flags, start),
        };
    }
}

/// What `/host up` answers to words the CLI's parser does not take as a start.
#[cfg(target_os = "macos")]
const HOST_UP_USAGE: &str = "Usage: /host up [--qr] [--lan|--no-lan] [--audio|--no-audio] [--mic|--no-mic] [--media-inside-tailscale|--no-media-inside-tailscale]";

/// `/host up`, which never runs as a CLI command: `rdx host` takes over a terminal. None when
/// the catalog's own entry resolves it. On macOS the interface hosts with the flags of
/// `rdx host up`, read by the CLI's own parser, and saves the settings they name first; a
/// background start has commands of its own.
#[cfg(target_os = "macos")]
fn host_up(flags: &[&str]) -> Option<Resolved> {
    use crate::host_args::{parse, Host, Start};
    let words: Vec<&str> = std::iter::once("up").chain(flags.iter().copied()).collect();
    Some(match parse(&words) {
        Some(Ok(Host::Start {
            start: Start::Foreground,
            lan,
            qr,
            media_inside_tailscale: media,
            audio,
            mic,
            elevated: None,
        })) => {
            let flags = Flags {
                lan,
                media,
                audio,
                mic,
            };
            Resolved::Internal(Internal::HostUp { flags, qr })
        }
        Some(Ok(_)) => Resolved::Notice(BACKGROUND_START_NOTICE.into()),
        Some(Err(message)) => Resolved::Notice(message.into()),
        None => Resolved::Notice(HOST_UP_USAGE.into()),
    })
}

/// On Linux the words after `/host up` are read by the CLI's own parser as well. The LAN
/// hosting, media route and sound settings that were given are saved first. `--qr` is kept,
/// as Linux prints one, and a background start has a command of its own.
#[cfg(target_os = "linux")]
fn host_up(flags: &[&str]) -> Option<Resolved> {
    let words = ["host", "up"].iter().chain(flags).map(ToString::to_string);
    let action = match parse_words(words.collect()) {
        Ok((action, _)) => action,
        Err(message) => return Some(Resolved::Notice(message)),
    };
    let (flags, start) = peel(&action);
    let (qr, start) = match start {
        Action::WithQr(then) => (true, &**then),
        start => (false, start),
    };
    Some(match start {
        Action::HostUp => Resolved::Internal(Internal::HostUp { flags, qr }),
        _ => Resolved::Notice(BACKGROUND_START_NOTICE.into()),
    })
}

/// On Windows the words after `/host up` are read by the CLI's own parser too. A build that
/// cannot host says so first, before anything is saved, as the CLI does. The flags are told
/// apart whatever order they were typed in (`peel`), and `--qr` opens the code cards on their
/// QR code, as on macOS.
#[cfg(target_os = "windows")]
fn host_up(flags: &[&str]) -> Option<Resolved> {
    let words = ["host", "up"].iter().chain(flags).map(ToString::to_string);
    let action = match parse_words(words.collect()) {
        Ok((action, _)) => action,
        Err(message) => return Some(Resolved::Notice(message)),
    };
    let (saved, start) = peel(&action);
    let (qr, start) = match start {
        Action::WithQr(then) => (true, &**then),
        start => (false, start),
    };
    host_up_from_here(start, saved, qr)
}

/// The interface hosts with the LAN hosting, media route and sound settings that were
/// given, which it saves first. A plain `/host up` is left to the catalog's own entry; a
/// background start has commands of its own.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn host_up_from_here(start: &Action, flags: Flags, qr: bool) -> Option<Resolved> {
    match start {
        Action::HostUp if flags == Flags::default() && !qr => None,
        Action::HostUp => Some(Resolved::Internal(Internal::HostUp { flags, qr })),
        _ => Some(Resolved::Notice(BACKGROUND_START_NOTICE.into())),
    }
}

/// A Windows build that cannot host says so with the CLI's words, and saves nothing.
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
fn host_up_from_here(_start: &Action, _flags: Flags, _qr: bool) -> Option<Resolved> {
    Some(Resolved::Notice(crate::HOST_CATALOG_MISSING.into()))
}

fn build(entry: &Entry, args: &[&str]) -> Resolved {
    match entry.kind {
        Kind::Refresh => Resolved::Internal(Internal::Refresh),
        Kind::Devices => Resolved::Internal(Internal::ShowPairings),
        Kind::Doctor => Resolved::Internal(Internal::ShowDoctor),
        Kind::Help => Resolved::Internal(Internal::Help),
        Kind::Log => Resolved::Internal(Internal::Log),
        Kind::Quit => Resolved::Internal(Internal::Quit),
        Kind::Theme => theme(args),
        Kind::Settings => Resolved::Internal(Internal::Settings),
        Kind::Forget => forget(args),
        Kind::Name => name(args),
        Kind::ShareName => share_name(args),
        Kind::Groups => groups(args),
        Kind::ViewerSettings => viewer_settings(args),
        Kind::Quality => quality_settings(args),
        Kind::Update => update(args),
        Kind::Track if args.is_empty() => Resolved::Internal(Internal::Track(None)),
        Kind::Track => machine(args, |name| Internal::Track(Some(name))),
        Kind::Untrack => machine(args, Internal::Untrack),
        Kind::Join => match target_of(args, "join") {
            Ok(value) => Resolved::Join { value },
            Err(text) => Resolved::Notice(text),
        },
        Kind::Open => open_on(args),
        #[cfg(any(
            target_os = "macos",
            all(target_os = "windows", feature = "windows-app-catalog")
        ))]
        Kind::Stream => stream(args),
        #[cfg(target_os = "linux")]
        Kind::Stream => stream_on_linux(args),
        Kind::Disconnect => Resolved::Internal(Internal::Disconnect),
        Kind::Detach => Resolved::Internal(Internal::Detach),
        Kind::Listen => Resolved::Internal(Internal::Listen(None)),
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        Kind::HostCode => Resolved::Internal(Internal::HostCode),
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        Kind::HostUp => {
            let plain = Internal::HostUp {
                flags: Flags::default(),
                qr: false,
            };
            host_up(args).unwrap_or(Resolved::Internal(plain))
        }
        Kind::HostLan => host_lan(args),
        Kind::HostGuest => host_guest(args),
        Kind::HostMedia => host_media(args),
        Kind::HostAudio => host_audio(args),
        Kind::HostMic => host_mic(args),
        Kind::HostWeb => host_web(args),
        Kind::HostWebPassword => host_web_password(args),
        Kind::HostP2p => host_p2p(args),
        Kind::HostAccess => Resolved::Internal(Internal::HostAccess(host_access::Command::Show)),
        Kind::HostAccessSnippet => access_snippet(args),
        Kind::SignIn => sign_in(args),
        Kind::Cli(prefix, confirm, reload) => cli(entry, prefix, args, confirm, reload),
    }
}

/// `/auth login [<email>]`: the email, if one word was typed, is judged in the card's
/// first request as `rdx auth login --email` judges it.
fn sign_in(args: &[&str]) -> Resolved {
    match args {
        [] => Resolved::Internal(Internal::SignIn(None)),
        [email] => Resolved::Internal(Internal::SignIn(Some(safe_text(email)))),
        _ => Resolved::Notice("Usage: /auth login [<email>]".into()),
    }
}

/// `/host guest <flags>`: the words after it are judged by the parser of `rdx host guest`,
/// and a refusal is said in the same sentence, but the interface's usage. `/host guest off`
/// turns the interface's link off, which the CLI does with Ctrl+C.
fn host_guest(args: &[&str]) -> Resolved {
    if args == ["off"] {
        return Resolved::Internal(Internal::GuestOff);
    }
    let words = ["host", "guest"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostGuest(command), _)) => Resolved::Internal(Internal::HostGuest(command)),
        Ok(_) => Resolved::Notice(rdx_words::guest::TUI_USAGE.into()),
        Err(refusal) if refusal == crate::host_guest::USAGE => {
            Resolved::Notice(rdx_words::guest::TUI_USAGE.into())
        }
        Err(refusal) => Resolved::Notice(refusal),
    }
}

/// `/host lan [on|off|reset-attempts]`: the word after it is judged by the parser of `rdx host
/// lan`. The reducer runs `on` or `off`, after the question it asks before a viewer's session
/// ends; `reset-attempts` runs as the CLI command, which ends no session. Without a word it
/// shows the Host tab, which says what `rdx host lan` prints.
fn host_lan(args: &[&str]) -> Resolved {
    use host_lan::Command::{Hosting, ResetAttempts, Show};
    let words = ["host", "lan"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostLan(Show), _)) => Resolved::Internal(Internal::ShowHost),
        Ok((Action::HostLan(Hosting { enabled }), _)) => {
            Resolved::Internal(Internal::LanHosting(enabled))
        }
        Ok((Action::HostLan(ResetAttempts), argv)) => Resolved::Run(Run {
            argv,
            label: "host lan reset-attempts".into(),
            confirm: None,
            reload: Reload::Host,
        }),
        _ => Resolved::Notice(LAN_USAGE.into()),
    }
}

const LAN_USAGE: &str = "Usage: /host lan [on|off|reset-attempts]";

/// `/host media [inside-tailscale on|off]`: the words after it are judged by the parser of
/// `rdx host media`. Without a word it shows the Host tab and says its line.
fn host_media(args: &[&str]) -> Resolved {
    use crate::host_media::Command::{InsideTailscale, Show};
    let words = ["host", "media"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostMedia(Show), _)) => Resolved::Internal(Internal::ShowHostMedia),
        Ok((Action::HostMedia(InsideTailscale { enabled }), _)) => {
            Resolved::Internal(Internal::MediaInsideTailscale(enabled))
        }
        _ => Resolved::Notice("Usage: /host media [inside-tailscale on|off]".into()),
    }
}

/// `/host audio [on|off]`: the word after it is judged by the parser of `rdx host audio`.
/// The reducer runs that command, after the question it asks before the sound of a viewer
/// stops. Without a word it shows the Host tab and says what `rdx host audio` prints.
fn host_audio(args: &[&str]) -> Resolved {
    use crate::host_audio::Command::{Set, Show};
    let words = ["host", "audio"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostAudio(Show), _)) => Resolved::Internal(Internal::ShowHostAudio),
        Ok((Action::HostAudio(Set { enabled }), _)) => {
            Resolved::Internal(Internal::SoundSharing(enabled))
        }
        _ => Resolved::Notice("Usage: /host audio [on|off]".into()),
    }
}

/// `/host mic [status|on|off|install|uninstall]`: the words after it are judged by the parser of
/// `rdx host mic`. `on` and `off` go through the reducer (with a confirmation card when turning
/// microphone forwarding off during an active session); `install` and `uninstall` run the CLI
/// command and reload host state; `status` or no word shows the Host tab and reports status.
fn host_mic(args: &[&str]) -> Resolved {
    use crate::host_mic::Command::{Install, Set, Show, Uninstall};
    let words = ["host", "mic"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostMic(_), _)) if !super::host_mic::IS_SUPPORTED => {
            Resolved::Notice(rdx_words::mic::cli::NO_SETTING.into())
        }
        Ok((Action::HostMic(Show), _)) => Resolved::Internal(Internal::ShowHostMic),
        Ok((Action::HostMic(Set { enabled }), _)) => Resolved::Internal(Internal::HostMic(enabled)),
        Ok((Action::HostMic(Install), argv)) => Resolved::Run(Run {
            argv,
            label: "host mic install".into(),
            confirm: None,
            reload: Reload::Host,
        }),
        Ok((Action::HostMic(Uninstall), argv)) => Resolved::Run(Run {
            argv,
            label: "host mic uninstall".into(),
            confirm: None,
            reload: Reload::Host,
        }),
        _ => Resolved::Notice(rdx_words::mic::cli::TUI_USAGE.into()),
    }
}

/// `/host web [on|off]`: the words after it are judged by the parser of `rdx host web`, and the
/// interface runs that command; its answer is the notice. Nothing is asked first: turning it
/// off ends a web session, which its viewer sees, and the owner is the one who typed it.
fn host_web(args: &[&str]) -> Resolved {
    let words = ["host", "web"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostWeb(_), argv)) => Resolved::Run(Run {
            label: argv.join(" "),
            argv,
            confirm: None,
            reload: Reload::Host,
        }),
        _ => Resolved::Notice(
            "Usage: /host web [on|off], or /host web password [clear|reset-attempts]".into(),
        ),
    }
}

/// `/host web password [clear|reset-attempts]`: without a word it opens the password card;
/// `clear` and `reset-attempts` run the CLI commands.
fn host_web_password(args: &[&str]) -> Resolved {
    let words = ["host", "web", "password"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((
            Action::HostWebPassword(crate::host_web_password::Command::Set { stdin: false }),
            _,
        )) => Resolved::Internal(Internal::WebPassword),
        Ok((
            Action::HostWebPassword(
                crate::host_web_password::Command::Clear
                | crate::host_web_password::Command::ResetAttempts,
            ),
            argv,
        )) => Resolved::Run(Run {
            label: argv.join(" "),
            argv,
            confirm: None,
            reload: Reload::Host,
        }),
        _ => Resolved::Notice("Usage: /host web password [clear|reset-attempts]".into()),
    }
}

/// `/host p2p [on|off]`: the word after it is judged by the parser of `rdx host p2p`. On macOS
/// and Windows, `on` or `off` saves the setting and alone it shows the Host tab and its status;
/// on Linux every valid form answers with the CLI's refusal.
fn host_p2p(args: &[&str]) -> Resolved {
    use crate::host_p2p::Command::{Set, Show};
    let words = ["host", "p2p"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::HostP2p(Show), _)) => {
            if !super::host_p2p::IS_SUPPORTED {
                return Resolved::Notice(rdx_words::guest::host_p2p::NO_SETTING.into());
            }
            Resolved::Internal(Internal::ShowHostP2p)
        }
        Ok((Action::HostP2p(Set { enabled }), _)) => {
            if !super::host_p2p::IS_SUPPORTED {
                return Resolved::Notice(rdx_words::guest::host_p2p::NO_SETTING.into());
            }
            Resolved::Internal(Internal::HostP2p(enabled))
        }
        _ => Resolved::Notice("Usage: /host p2p [on|off]".into()),
    }
}

/// The answer to a word after `/host access snippet` that begins or ends with a quote. A
/// terminal takes a name with a blank in it between quotes. Here every blank parts what is
/// typed and a quote is a character like any other, so the words would be names that no
/// device has, quotes and all.
const NO_QUOTES: &str = "The palette takes no quotes. Type the device's Tailscale name, or select it in /host access and press s.";

/// `/host access snippet …`: the words after it are judged by the parser of
/// `rdx host access`, so each of them names one device and only `--all` stands for every one.
fn access_snippet(args: &[&str]) -> Resolved {
    let is_quote = |c: char| matches!(c, '"' | '\'');
    let is_quoted = |word: &&str| word.starts_with(is_quote) || word.ends_with(is_quote);
    if args.iter().any(is_quoted) {
        return Resolved::Notice(NO_QUOTES.into());
    }
    let words: Vec<&str> = std::iter::once("snippet")
        .chain(args.iter().copied())
        .collect();
    match host_access::parse(&words) {
        Ok(command) => Resolved::Internal(Internal::HostAccess(command)),
        Err(_) => Resolved::Notice("Usage: /host access snippet [device…|--all]".into()),
    }
}

fn theme(args: &[&str]) -> Resolved {
    match args {
        [name] => ThemeKind::parse(name).map_or_else(
            || Resolved::Notice("Unknown theme. Use night, day or terminal.".into()),
            |kind| Resolved::Internal(Internal::Theme(kind)),
        ),
        _ => Resolved::Notice("Usage: /theme night|day|terminal".into()),
    }
}

/// One target, plain text and of a length a name or address can have. Whether it is a
/// Tailscale computer or an address on this network that answers is for the join path to say
/// when the session starts.
fn target_of(args: &[&str], command: &str) -> Result<String, String> {
    let [value] = args else {
        return Err(format!("Usage: /{command} <target>"));
    };
    if value.chars().count() > MAX_TARGET {
        return Err("That target is too long.".into());
    }
    if safe_text(value) != *value {
        return Err("That target has characters that cannot be used.".into());
    }
    Ok((*value).to_string())
}

/// `/track <name>` and `/untrack <name>`: the name is plain text, its words joined by one
/// space. Which machine it names is for the reducer to say once Tailscale has been read.
fn machine(args: &[&str], command: impl FnOnce(String) -> Internal) -> Resolved {
    let name = args.join(" ");
    if name.chars().count() > MAX_TARGET {
        return Resolved::Notice("That name is too long.".into());
    }
    if safe_text(&name) != name {
        return Resolved::Notice("That name has characters that cannot be used.".into());
    }
    Resolved::Internal(command(name))
}

fn parse_words(words: Vec<String>) -> Result<(Action, Vec<String>), String> {
    crate::parse(&words)
        .map(|action| (action, words))
        .map_err(str::to_string)
}

fn forget(args: &[&str]) -> Resolved {
    let words = ["devices", "forget"]
        .iter()
        .chain(args)
        .map(ToString::to_string);
    match parse_words(words.collect()) {
        Ok((Action::Devices(devices::Command::Forget { id }), _)) => Resolved::Forget { id },
        Ok(_) => Resolved::Notice("That command is not available here.".into()),
        Err(message) => Resolved::Notice(message),
    }
}

/// The words `rdx devices name` takes for this id and nickname; no nickname clears it.
pub fn name_words(id: &str, nickname: Option<&str>) -> Vec<String> {
    let nickname = nickname.unwrap_or("--clear");
    ["devices", "name", id, nickname].map(String::from).to_vec()
}

/// `/name <id> [nickname|--clear]`: the CLI's parser judges the id and the name, as it does
/// for `rdx devices name`. With nothing behind the id the name is asked for in a card, and
/// nothing is cleared: the palette fills in an id, and the Enter that follows it must not
/// take a name away. Only `--clear` clears.
fn name(args: &[&str]) -> Resolved {
    let Some((id, nickname)) = args.split_first() else {
        return Resolved::Notice(format!("Usage: /name {NAME_ARGUMENTS}"));
    };
    let nickname = (!nickname.is_empty()).then(|| nickname.join(" "));
    // A Tailscale machine has no card to ask in, and a bare id must clear nothing.
    if nickname.is_none() && rdx_devices::device_names::is_machine_id(id) {
        return Resolved::Notice(format!("Usage: /name {NAME_ARGUMENTS}"));
    }
    match (named(id, nickname.as_deref()), nickname) {
        (Resolved::Name { id, .. }, None) => Resolved::AskName { id },
        (resolved, _) => resolved,
    }
}

/// A nickname for the pairing `id`, or none to clear its name, as the CLI's parser judges
/// both: for `/name`, and for a name typed into the name card, where an empty one clears.
pub fn named(id: &str, nickname: Option<&str>) -> Resolved {
    match parse_words(name_words(id, nickname)) {
        Ok((Action::Devices(devices::Command::Name { id, name }), _)) => {
            Resolved::Name { id, name }
        }
        // A Tailscale machine's name is kept on this computer only: no pairing is touched.
        Ok((Action::Devices(devices::Command::NameMachine { id, .. }), argv)) => {
            Resolved::Run(Run {
                argv,
                label: format!("name {id}"),
                confirm: None,
                reload: Reload::Names,
            })
        }
        Ok(_) => Resolved::Notice("That command is not available here.".into()),
        Err(message) => Resolved::Notice(message),
    }
}

/// `/groups [show|hide <group>]`: shows which groups of the Devices list show, or saves one,
/// through `rdx devices groups`, whose answer is the notice; the list then reads them again.
fn groups(args: &[&str]) -> Resolved {
    let words = ["devices", "groups"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::Devices(devices::Command::Groups(_)), argv)) => Resolved::Run(Run {
            argv,
            label: "groups".into(),
            confirm: None,
            reload: Reload::DeviceGroups,
        }),
        Ok(_) => Resolved::Notice("That command is not available here.".into()),
        Err(_) => Resolved::Notice(
            "Usage: /groups [show|hide local|tailscale|not-responding|offline]".into(),
        ),
    }
}

/// `/share-name [on|off]`: shows the setting, or saves it, through `rdx devices share-name`,
/// whose answer is the notice. The CLI's parser judges the word after it.
fn share_name(args: &[&str]) -> Resolved {
    let words = ["devices", "share-name"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::Devices(devices::Command::ShareName { .. }), argv)) => Resolved::Run(Run {
            argv,
            label: "share-name".into(),
            confirm: None,
            reload: Reload::Nothing,
        }),
        Ok(_) => Resolved::Notice("That command is not available here.".into()),
        Err(_) => Resolved::Notice("Usage: /share-name [on|off]".into()),
    }
}

/// `/open <target> --display <n>`: the words are judged as `rdx join` judges them, the flag
/// before or after the target, and the target as `/open` judges it. A `--viewer` is told
/// what `rdx join` tells it.
fn open_on(args: &[&str]) -> Resolved {
    use crate::join_args::{parse, Join, Refusal};
    let (target, display) = match parse(args) {
        Ok(Join::Target { target, display }) => (target, display),
        Err(Refusal::ViewerChoice) => return Resolved::Notice(rdx_words::NO_VIEWER_CHOICE.into()),
        Ok(Join::Listen) | Err(Refusal::Invalid) => {
            return Resolved::Notice(format!("Usage: /open {OPEN_ARGS}"))
        }
    };
    match (target_of(&[&target], "open"), display) {
        (Ok(value), None) => Resolved::Open { value },
        (Ok(value), display) => Resolved::OpenOn {
            value,
            display,
            app: None,
        },
        (Err(text), _) => Resolved::Notice(text),
    }
}

/// What `/open` takes.
const OPEN_ARGS: &str = "<target> [--display n]";

/// `/stream <target> [app]`: as `rdx stream <target> [app]`, in the RDX app. A bundle
/// identifier, a name or no application: the host's list is asked for, off the interface's
/// thread, a card lists it, and what was typed is judged against it as `rdx stream` judges it.
#[cfg(any(
    target_os = "macos",
    all(target_os = "windows", feature = "windows-app-catalog")
))]
fn stream(args: &[&str]) -> Resolved {
    use crate::stream_args::{parse, Stream};
    let Some(Stream { target, app }) = parse(args) else {
        return Resolved::Notice(format!("Usage: /stream {STREAM_ARGS}"));
    };
    let value = match target_of(&[&target], "stream") {
        Ok(value) => value,
        Err(text) => return Resolved::Notice(text),
    };
    Resolved::StreamApps { value, app }
}

/// `/stream` on Linux, where `rdx stream` reads its words and then says that it runs on macOS
/// and Windows only: an RDX app window of one application is theirs.
#[cfg(target_os = "linux")]
fn stream_on_linux(args: &[&str]) -> Resolved {
    match crate::stream_args::parse(args) {
        Some(_) => Resolved::Notice(rdx_words::stream::MACOS_OR_WINDOWS_ONLY.into()),
        None => Resolved::Notice(format!("Usage: /stream {STREAM_ARGS}")),
    }
}

/// What `/stream` takes.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-app-catalog")
))]
const STREAM_ARGS: &str = "<target> [app]";

/// `/viewer [<setting> [<value>]]`: shows the RDX app's saved settings, or saves one,
/// through `rdx viewer`, whose answer is the notice.
/// The CLI's parser judges the words.
fn viewer_settings(args: &[&str]) -> Resolved {
    let words = ["viewer"].iter().chain(args);
    match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::Viewer(_), argv)) => Resolved::Run(Run {
            argv,
            label: "viewer".into(),
            confirm: None,
            reload: Reload::Nothing,
        }),
        Ok(_) => Resolved::Notice("That command is not available here.".into()),
        Err(_) => Resolved::Notice(VIEWER_USAGE.into()),
    }
}

/// `/quality [default auto|manual [--priority 0-4] | reset <device>|--all]`: shows what the
/// RDX app remembers, saves the default, or forgets a device's settings (after a card), through
/// `rdx quality`, whose answer is the notice. The CLI's parser judges the words. The script
/// form stays in a terminal.
fn quality_settings(args: &[&str]) -> Resolved {
    use crate::quality_cmd::{Command, Target};
    let words = ["quality"].iter().chain(args);
    let usage = || Resolved::Notice(QUALITY_USAGE.into());
    let (command, argv) = match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::Quality(command), argv)) => (command, argv),
        Ok(_) => return Resolved::Notice("That command is not available here.".into()),
        Err(_) => return usage(),
    };
    let confirm = match command {
        Command::Show { json: true } => return usage(),
        Command::Reset(Target::Device(_)) => Some(QUALITY_RESET),
        Command::Reset(Target::All) => Some(QUALITY_RESET_ALL),
        Command::Show { json: false } | Command::Default { .. } => None,
    };
    Resolved::Run(Run {
        argv,
        label: "quality".into(),
        confirm,
        reload: Reload::Nothing,
    })
}

/// `/update [<machine>] [--check]`: the words are judged by the parser of `rdx update`, and the
/// command's answer is the notice. Installing, here or on another computer, asks first in a
/// card; `--check` changes nothing and asks nothing. The other computer is typed as `/join`
/// takes one, and the card names it.
fn update(args: &[&str]) -> Resolved {
    use crate::update::Command;
    let words = ["update"].iter().chain(args);
    let (command, argv) = match parse_words(words.map(ToString::to_string).collect()) {
        Ok((Action::Update(command), argv)) => (command, argv),
        Ok(_) => return Resolved::Notice("That command is not available here.".into()),
        Err(_) => return Resolved::Notice(UPDATE_USAGE.into()),
    };
    let confirm = match command {
        Command::Install => Some(UPDATE),
        Command::Check => None,
        Command::Remote { machine, is_check } => {
            if let Err(text) = target_of(&[machine.as_str()], "update") {
                return Resolved::Notice(text);
            }
            (!is_check).then_some(UPDATE_OTHER)
        }
        Command::Repair { for_app: None } => Some(UPDATE_REPAIR),
        Command::ForHost { .. }
        | Command::ApplyForHost { .. }
        | Command::MoveHost { .. }
        | Command::ReopenApp { .. }
        | Command::Repair { for_app: Some(_) }
        | Command::ApplyAppUpdate { .. }
        | Command::CleanupStage { .. }
        | Command::CleanViewers => {
            return Resolved::Notice("That command is not available here.".into())
        }
    };
    Resolved::Run(Run {
        argv,
        label: "update".into(),
        confirm,
        reload: Reload::Nothing,
    })
}

/// Whether a parsed action is one the palette offers. The parser accepts much more (`--qr`,
/// `--lan`, `join`, `tui`), and none of that may be reached through free-typed arguments.
fn is_offered(action: &Action) -> bool {
    match action {
        Action::Version
        | Action::HostDetach
        | Action::HostDown
        | Action::HostInstall
        | Action::HostUninstall
        | Action::HostAllowFirewall
        | Action::HostStatus { .. }
        | Action::HostList { .. }
        | Action::Devices(devices::Command::ForgetKey { .. }) => true,
        // Signing in asks for the emailed code, which the account card does instead.
        Action::Auth(command) => !matches!(command, crate::auth_cmd::Command::Login { .. }),
        Action::HostGuestLinks(_) => true,
        #[cfg(target_os = "macos")]
        Action::HostReset | Action::HostPermissions => true,
        // A background start may save the LAN hosting, media route and sound settings first,
        // as its CLI command does, in whatever order the parser nests them.
        Action::LanHosting { .. }
        | Action::SoundSharing { .. }
        | Action::MicForwarding { .. }
        | Action::MediaInsideTailscale { .. } => {
            let start = peel(action).1;
            matches!(start, Action::HostDetach | Action::HostInstall) || is_elevation(start)
        }
        // `/host daemon --elevated` on Windows; every other action is not offered.
        other => is_elevation(other),
    }
}

/// A sign-in start that also chooses administrator rights, which only Windows offers.
fn is_elevation(start: &Action) -> bool {
    cfg!(target_os = "windows") && matches!(start, Action::HostInstallElevated(_))
}

fn cli(
    entry: &Entry,
    prefix: &[&str],
    args: &[&str],
    confirm: Option<Confirm>,
    reload: Reload,
) -> Resolved {
    // An argument that may be left out is one of the flags the catalog names. The parser
    // takes other words there too, and `--daemon` would turn one background start into the
    // other under this command's name.
    // Only `/host daemon` takes the elevation flags, and only where they mean something.
    let is_daemon = cfg!(target_os = "windows") && entry.arg == DAEMON_FLAGS;
    let is_list = entry.name == "host list --all";
    let is_flag = |word: &&str| {
        matches!(
            *word,
            "--lan"
                | "--no-lan"
                | "--audio"
                | "--no-audio"
                | "--mic"
                | "--no-mic"
                | "--media-inside-tailscale"
                | "--no-media-inside-tailscale"
                | "--qr"
        ) || (is_daemon && matches!(*word, "--elevated" | "--no-elevated"))
            || (is_list && *word == "--redact")
    };
    if entry.arg.is_some_and(is_optional) && !args.iter().all(is_flag) {
        let takes = if is_daemon {
            DAEMON_TAKES_ONLY
        } else if is_list {
            "--redact"
        } else {
            TAKES_ONLY
        };
        let text = format!("/{} takes only {takes}.", entry.name);
        return Resolved::Notice(text);
    }
    let words = prefix.iter().chain(args).map(ToString::to_string).collect();
    // A start this build turns away is passed on with its flags too: the command runs and the
    // CLI answers with its own reason (a missing host catalog), and saves nothing.
    match parse_words(words) {
        Ok((action, argv)) if is_offered(&action) => Resolved::Run(Run {
            argv,
            label: entry.name.to_string(),
            confirm,
            reload,
        }),
        Ok((action, _)) => declined_start(&action, SHOWS_CODE_CARD),
        Err(message) => Resolved::Notice(message),
    }
}

/// A background host hands its codes to the interface, so the code card shows them, wherever
/// the interface has `c`: a Windows build without a host catalog has none.
const SHOWS_CODE_CARD: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
));

/// The answer to a start this build does not run. One that asked for a QR code is pointed at
/// the code card where there is one.
fn declined_start(action: &Action, shows_code_card: bool) -> Resolved {
    if shows_code_card && asks_for_qr(action) {
        Resolved::Notice(QR_IN_CARD_NOTICE.into())
    } else {
        Resolved::Notice("That command is not available here.".into())
    }
}

/// Whether `--qr` was among the words. A command run here prints its code where nobody sees
/// it, so none is asked for and there is no QR code to print either.
fn asks_for_qr(action: &Action) -> bool {
    matches!(peel(action).1, Action::WithQr(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_of(input: &str) -> Run {
        match resolve(input, 0) {
            Resolved::Run(run) => run,
            other => panic!("{input:?} resolved to {other:?}"),
        }
    }

    fn notice_of(input: &str) -> String {
        match resolve(input, 0) {
            Resolved::Notice(text) => text,
            other => panic!("{input:?} resolved to {other:?}"),
        }
    }

    #[test]
    fn scoring_needs_an_ordered_subsequence_and_prefers_tight_early_matches() {
        assert_eq!(score("xyz", "refresh"), None);
        assert!(score("hr", "host reset").is_some());
        assert!(score("fr", "refresh").is_some());
        assert!(score("ref", "refresh") > score("ref", "host daemon-remove"));
        assert!(score("host d", "host down") > score("hd", "host down"));
        assert!(score("REF", "refresh").is_some());
        assert!(score("doc", "doctor") > score("doc", "host daemon-remove"));
        assert!(score("log", "log") > score("log", "logs out"));
    }

    /// The commands Linux turns away with the CLI's words and its help does not offer: the
    /// list and Tab leave them out there. `/viewer` and `/quality` are not here: they work
    /// wherever the RDX app is had, which a development build always has, so their listing
    /// follows `component::has_app` instead (see
    /// `linux_leaves_the_commands_it_turns_away_out_of_the_list_and_tab`).
    const UNLISTED: &[&str] = if cfg!(target_os = "linux") {
        &["stream", "host web password", "host web", "host p2p"]
    } else if cfg!(target_os = "windows") {
        &["host mic"]
    } else {
        &[]
    };

    #[test]
    fn typing_filters_and_orders_the_commands() {
        let names =
            |input: &str| -> Vec<&str> { matches(input).iter().map(|entry| entry.name).collect() };
        let has_app = crate::component::has_app();
        assert_eq!(
            names(""),
            CATALOG
                .iter()
                .map(|entry| entry.name)
                .filter(|name| !UNLISTED.contains(name))
                .filter(|name| has_app || !matches!(*name, "viewer" | "quality"))
                .collect::<Vec<_>>()
        );
        assert_eq!(names("ref")[0], "refresh");
        assert_eq!(names("/ref")[0], "refresh");
        assert_eq!(names("forget a1b2")[0], "forget");
        assert!(names("zzzz").is_empty());
        let host = names("host d");
        for expected in ["host detach", "host down", "host daemon"] {
            let is_offered = !UNLISTED.contains(&expected);
            assert_eq!(host.contains(&expected), is_offered, "{host:?}");
        }
        assert!(!host.contains(&"refresh"));
        assert_eq!(names("host detach")[0], "host detach");
    }

    #[test]
    fn tab_completes_the_chosen_command_and_keeps_typed_arguments() {
        assert_eq!(complete("ref", 0).as_deref(), Some("refresh"));
        assert_eq!(complete("forg", 0).as_deref(), Some("forget "));
        assert_eq!(complete("forget a1b2", 0).as_deref(), Some("forget a1b2"));
        assert_eq!(
            complete("host d", 1).as_deref(),
            Some(matches("host d")[1].name)
        );
        assert_eq!(complete("zzzz", 0), None);
    }

    /// `/groups` runs `rdx devices groups` with the words after it, and the list reads the
    /// groups again once it has answered; a group it does not know is the usage.
    #[test]
    fn groups_runs_the_cli_and_the_list_reads_the_groups_again() {
        let run = run_of("groups hide not-responding");
        assert_eq!(run.argv, ["devices", "groups", "hide", "not-responding"]);
        assert_eq!(run.reload, Reload::DeviceGroups);
        assert!(run.confirm.is_none());
        assert_eq!(run_of("groups").argv, ["devices", "groups"]);
        assert!(notice_of("groups hide nearby").starts_with("Usage: /groups"));
    }

    #[test]
    fn cli_commands_become_the_words_the_cli_parses() {
        let cases: [(&str, &[&str], bool); 5] = [
            ("host detach", &["host", "--detach"], false),
            ("host down", &["host", "down"], true),
            ("host daemon", &["host", "--daemon"], false),
            ("host daemon-remove", &["host", "--daemon-remove"], true),
            ("version", &["--version"], false),
        ];
        for (input, argv, confirms) in cases {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            assert_eq!(run.confirm.is_some(), confirms, "{input}");
            assert_eq!(run.label, input);
        }
        assert_eq!(run_of("HOST  Detach").argv, ["host", "--detach"]);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn share_name_shows_or_saves_the_setting_through_the_cli_without_a_card() {
        let cases: [(&str, &[&str]); 3] = [
            ("share-name", &["devices", "share-name"]),
            ("share-name on", &["devices", "share-name", "on"]),
            ("share-name off", &["devices", "share-name", "off"]),
        ];
        for (input, argv) in cases {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            assert!(run.confirm.is_none(), "{input}");
        }
        assert_eq!(notice_of("share-name maybe"), "Usage: /share-name [on|off]");
    }

    /// `/viewer` runs `rdx viewer` with the words typed, so the CLI saves and answers, and
    /// the CLI's parser turns away what it does not take.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn viewer_shows_or_saves_the_apps_settings_through_the_cli_without_a_card() {
        let cases: [(&str, &[&str]); 16] = [
            ("viewer", &["viewer"]),
            ("viewer cursor", &["viewer", "cursor"]),
            (
                "viewer shortcut-keys control-alt",
                &["viewer", "shortcut-keys", "control-alt"],
            ),
            (
                "viewer reconnect-for until-closed",
                &["viewer", "reconnect-for", "until-closed"],
            ),
            ("viewer frame-rate", &["viewer", "frame-rate"]),
            ("viewer frame-rate 144", &["viewer", "frame-rate", "144"]),
            ("viewer codec", &["viewer", "codec"]),
            ("viewer codec hevc", &["viewer", "codec", "hevc"]),
            ("viewer codec hevc444", &["viewer", "codec", "hevc444"]),
            ("viewer bitrate-ceiling", &["viewer", "bitrate-ceiling"]),
            (
                "viewer bitrate-ceiling local 800",
                &["viewer", "bitrate-ceiling", "local", "800"],
            ),
            (
                "viewer bitrate-ceiling cellular default",
                &["viewer", "bitrate-ceiling", "cellular", "default"],
            ),
            ("viewer swap off", &["viewer", "swap", "off"]),
            ("viewer inside-tailscale", &["viewer", "inside-tailscale"]),
            (
                "viewer inside-tailscale on",
                &["viewer", "inside-tailscale", "on"],
            ),
            ("viewer clipboard off", &["viewer", "clipboard", "off"]),
        ];
        for (input, argv) in cases {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            assert!(run.confirm.is_none(), "{input}");
        }
        let usage = VIEWER_USAGE;
        for input in [
            "viewer frame-rate 50",
            "viewer codec vp9",
            "viewer swap maybe",
            "viewer reconnect-for 45s",
            "viewer on",
            "viewer swap on off",
            "viewer bitrate-ceiling 80",
            "viewer bitrate-ceiling local 1001",
            "viewer bitrate-ceiling remote fast",
        ] {
            assert_eq!(notice_of(input), usage, "{input}");
        }
    }

    /// `/quality` runs `rdx quality` with the words typed, so the CLI answers and its parser
    /// turns away what it does not take. A reset asks first, in a card that says which; the
    /// script form is for a terminal.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn quality_shows_saves_or_resets_through_the_cli_and_asks_before_a_reset() {
        let cases: [(&str, &[&str], Option<Confirm>); 6] = [
            ("quality", &["quality"], None),
            (
                "quality default manual",
                &["quality", "default", "manual"],
                None,
            ),
            (
                "quality default auto --priority 4",
                &["quality", "default", "auto", "--priority", "4"],
                None,
            ),
            (
                "quality reset Studio Mac",
                &["quality", "reset", "Studio", "Mac"],
                Some(QUALITY_RESET),
            ),
            (
                "quality reset --all",
                &["quality", "reset", "--all"],
                Some(QUALITY_RESET_ALL),
            ),
            ("QUALITY", &["quality"], None),
        ];
        for (input, argv, confirm) in cases {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            assert_eq!(run.confirm, confirm, "{input}");
            assert_eq!(run.reload, Reload::Nothing, "{input}");
        }
        let usage = "Usage: /quality [default auto|manual [--priority 0-4] | reset <device>|--all]";
        for input in [
            "quality --json",
            "quality default",
            "quality default auto --priority 5",
            "quality reset",
            "quality reset --all Studio",
            "quality scale 50",
        ] {
            assert_eq!(notice_of(input), usage, "{input}");
        }
    }

    /// `/update` runs `rdx update` only after a card, since it replaces the program; the
    /// check changes nothing and asks nothing. Other words get the usage and run nothing, and
    /// the hidden stages of an update a host hands over are not offered.
    #[test]
    fn update_installs_only_after_a_card_and_checks_without_one() {
        let run = run_of("update");
        assert_eq!(run.argv, ["update"]);
        assert_eq!(run.confirm, Some(UPDATE));
        let run = run_of("update --check");
        assert_eq!(run.argv, ["update", "--check"]);
        assert_eq!(run.confirm, None);
        for input in ["update --force", "update --check one two", "update a b"] {
            assert_eq!(notice_of(input), UPDATE_USAGE, "{input}");
        }
        // The stages a host starts are no command of the interface's: one would stop the host.
        let instance = "a".repeat(64);
        for input in [
            format!("update --for-host {instance} 0.2.0 -"),
            format!("update --apply-for-host {instance} detach same 1700000000"),
            "update --move-host 1700000000".to_owned(),
        ] {
            assert_eq!(
                notice_of(&input),
                "That command is not available here.",
                "{input}"
            );
        }
    }

    /// `/update --repair` reinstalls the RDX app this `rdx` uses, as `rdx update --repair`
    /// does, and asks first in a card. The form that names the asking app's process is the
    /// bridge's, not a command of the interface, and the repair takes no other word.
    #[test]
    fn update_repair_asks_first_in_a_card_and_the_apps_own_form_is_not_offered() {
        let run = run_of("update --repair");
        assert_eq!(run.argv, ["update", "--repair"]);
        assert_eq!(run.confirm, Some(UPDATE_REPAIR));
        assert_eq!(
            notice_of("update --repair --for-app 4242"),
            "That command is not available here."
        );
        for input in ["update --repair studio", "update --repair --check"] {
            assert_eq!(notice_of(input), UPDATE_USAGE, "{input}");
        }
    }

    /// Another computer is named after `/update` as `/join` names one, and updating it asks
    /// first in a card of its own; asking which build it runs changes nothing and asks
    /// nothing. A name that cannot be shown, or is too long, is turned away with the reason
    /// and nothing runs.
    #[test]
    fn updating_another_computer_asks_first_and_checking_one_asks_nothing() {
        let run = run_of("update studio");
        assert_eq!(run.argv, ["update", "studio"]);
        assert_eq!(run.confirm, Some(UPDATE_OTHER));
        for input in ["update studio --check", "update --check studio"] {
            let run = run_of(input);
            assert_eq!(run.confirm, None, "{input}");
            assert!(run.argv.contains(&"--check".to_owned()), "{input}");
        }
        let long = format!("update {}", "a".repeat(MAX_TARGET + 1));
        assert_eq!(notice_of(&long), "That target is too long.");
    }

    /// A display is named as `rdx join` names it, before or after the target; a `--viewer` is
    /// told what `rdx join` tells it, and any other word is turned away with the usage.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn open_takes_the_display_that_rdx_join_takes() {
        let value = || "Synthetic-Host".to_owned();
        for (input, display) in [
            ("open Synthetic-Host --display 2", 2),
            ("open --display 16 Synthetic-Host", 16),
        ] {
            let display = Some(display);
            assert_eq!(
                resolve(input, 0),
                Resolved::OpenOn {
                    value: value(),
                    display,
                    app: None
                },
                "{input}"
            );
        }
        for input in [
            "open Synthetic-Host --viewer webrtc",
            "open --viewer native Synthetic-Host",
            "open Synthetic-Host --viewer",
        ] {
            assert_eq!(notice_of(input), rdx_words::NO_VIEWER_CHOICE, "{input}");
        }
        let usage = "Usage: /open <target> [--display n]";
        for input in [
            "open --listen",
            "open Synthetic-Host --display 0",
            "open Synthetic-Host --display 17",
            "open Synthetic-Host --display",
        ] {
            assert_eq!(notice_of(input), usage, "{input}");
        }
    }

    /// Linux has no `rdx stream`: a command the CLI's parser takes is answered with the CLI's
    /// own refusal, and nothing is asked of the host. Words it does not take get the usage.
    #[cfg(target_os = "linux")]
    #[test]
    fn stream_on_linux_is_refused_with_the_cli_words_and_asks_no_host() {
        for input in [
            "stream Synthetic-Host",
            "stream Synthetic-Host com.apple.TextEdit",
        ] {
            assert_eq!(
                notice_of(input),
                rdx_words::stream::MACOS_OR_WINDOWS_ONLY,
                "{input}"
            );
        }
        for input in ["stream", "stream Synthetic-Host TextEdit Notes"] {
            assert_eq!(notice_of(input), "Usage: /stream <target> [app]", "{input}");
        }
    }

    /// `/stream` asks the host for its list first, whether a bundle identifier, a name or no
    /// application is typed, as `rdx stream` does; anything else is turned away with the usage.
    #[cfg(any(
        target_os = "macos",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn stream_asks_the_host_for_its_list_whatever_application_is_typed() {
        assert_eq!(
            resolve("stream Synthetic-Host com.apple.TextEdit", 0),
            Resolved::StreamApps {
                value: "Synthetic-Host".into(),
                app: Some("com.apple.TextEdit".into())
            }
        );
        assert_eq!(
            resolve("stream Synthetic-Host", 0),
            Resolved::StreamApps {
                value: "Synthetic-Host".into(),
                app: None
            }
        );
        assert_eq!(
            resolve("stream Synthetic-Host TextEdit", 0),
            Resolved::StreamApps {
                value: "Synthetic-Host".into(),
                app: Some("TextEdit".into())
            }
        );
        for input in [
            "stream",
            "stream Synthetic-Host com.apple.TextEdit --viewer webrtc",
            "stream Synthetic-Host TextEdit Notes",
            "stream --viewer",
        ] {
            assert_eq!(notice_of(input), "Usage: /stream <target> [app]", "{input}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_offers_reset_with_a_card() {
        let reset = run_of("host reset");
        assert_eq!(reset.argv, ["host", "reset"]);
        assert!(reset.confirm.is_some());
    }

    /// It only shows a window of the host's own and changes nothing, so it asks nothing first.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_offers_the_permission_window_without_a_card() {
        let permissions = run_of("host permissions");
        assert_eq!(permissions.argv, ["host", "permissions"]);
        assert!(permissions.confirm.is_none());
        // A word after it is the parser's to refuse, and runs nothing.
        notice_of("host permissions now");
    }

    #[test]
    fn host_list_runs_with_redact_and_json_stays_on_the_cli() {
        let run = run_of("host list --all");
        assert_eq!(run.argv, ["host", "list", "--all"]);
        assert!(run.confirm.is_none());
        assert_eq!(run.reload, Reload::Nothing);
        let redacted = run_of("host list --all --redact");
        assert_eq!(redacted.argv, ["host", "list", "--all", "--redact"]);
        assert!(redacted.confirm.is_none());
        assert_eq!(
            notice_of("host list --all --json"),
            "/host list --all takes only --redact."
        );
    }

    #[test]
    fn host_status_with_a_target_runs_and_without_one_is_a_usage_notice() {
        let status = run_of("host status synthetic-host");
        assert_eq!(status.argv, ["host", "status", "synthetic-host"]);
        assert_eq!(status.reload, Reload::Nothing);
        assert!(notice_of("host status").starts_with("Usage: /host status"));
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn windows_offers_the_firewall_command_behind_a_card_that_names_the_admin_prompt() {
        let run = run_of("host allow-firewall");
        assert_eq!(run.argv, ["host", "allow-firewall"]);
        assert!(run.confirm.unwrap().body.contains("administrator"));
        assert!(notice_of("host reset").contains("Unknown command"));
    }

    /// The catalog has no command that lets in a device without its grant: `/host access`
    /// takes no word, so the ones that once saved such a rule run nothing. Each word after
    /// `snippet` is one device.
    #[test]
    fn host_access_takes_the_words_of_the_cli_and_a_partly_typed_host_a_opens_its_card() {
        use host_access::{snippet::Source, Command};
        let access = |command| Resolved::Internal(Internal::HostAccess(command));
        let named = ["Studio", "garden-shed"].map(String::from).to_vec();
        for (input, expected) in [
            ("host access", Command::Show),
            ("host access snippet", Command::SnippetDevices),
            (
                "host access snippet --all",
                Command::Snippet(Source::Everyone),
            ),
            (
                "host access snippet Studio garden-shed",
                Command::Snippet(Source::Devices(named)),
            ),
        ] {
            assert_eq!(resolve(input, 0), access(expected), "{input}");
        }
        for input in ["host access all", "host access granted"] {
            assert_eq!(notice_of(input), "/host access takes no arguments.");
        }
        for input in [
            "host access snippet --json",
            "host access snippet --all Studio",
        ] {
            let usage = "Usage: /host access snippet [device…|--all]";
            assert_eq!(notice_of(input), usage, "{input}");
        }
        // A terminal takes a name with a blank in it between quotes. Here every blank parts
        // what is typed, so the quotes would be part of names that no device has: no lines
        // are asked for, and the answer says what names a device here.
        for input in [
            "host access snippet \"Synthetic host\"",
            "host access snippet 'Synthetic host'",
            "host access snippet \"Studio\"",
            "host access snippet Studio \"garden-shed",
        ] {
            let no_quotes = "The palette takes no quotes. Type the device's Tailscale name, or select it in /host access and press s.";
            assert_eq!(notice_of(input), no_quotes, "{input}");
        }
        // The shortest command that begins this way is the one a few typed letters find. It
        // opens a card and changes nothing; one more letter than `/host a` still finds this
        // one, as `/host audio` is the shorter of the two.
        for input in ["host ac", "/host acc", "HOST AC"] {
            assert_eq!(matches(input)[0].name, "host access", "{input}");
            assert_eq!(resolve(input, 0), access(Command::Show), "{input}");
        }
        // The sound command is the shorter of the two.
        for input in ["host a", "HOST A"] {
            assert_eq!(matches(input)[0].name, "host audio", "{input}");
            assert_eq!(
                resolve(input, 0),
                Resolved::Internal(Internal::ShowHostAudio),
                "{input}"
            );
        }
        // Before these commands existed `/host a` found the firewall command there, which
        // one more letter still finds.
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        {
            assert_eq!(matches("host al")[0].name, "host allow-firewall");
            assert_eq!(run_of("host al").argv, ["host", "allow-firewall"]);
        }
    }

    /// The parser nests a start once for each flag, and what the palette offers or answers
    /// is told by the start under all of them, whichever flag is outermost.
    #[test]
    fn the_palette_looks_through_every_flag_that_wraps_a_start() {
        let lan = |then| Action::LanHosting {
            enabled: false,
            then: Box::new(then),
        };
        let sound = |then| Action::SoundSharing {
            enabled: false,
            then: Box::new(then),
        };
        let media = |then| Action::MediaInsideTailscale {
            enabled: false,
            then: Box::new(then),
        };
        let qr = |then| Action::WithQr(Box::new(then));
        for background in [|| Action::HostDetach, || Action::HostInstall] {
            assert!(is_offered(&lan(background())));
            assert!(is_offered(&sound(background())));
            assert!(is_offered(&sound(lan(background()))));
            // A start that asks for a QR code is not run here, but answered (`asks_for_qr`).
            assert!(!is_offered(&lan(sound(qr(background())))));
            // The media flag is looked through like the others, wherever in the nest it sits.
            assert!(is_offered(&media(background())));
            assert!(is_offered(&sound(media(lan(background())))));
            assert!(is_offered(&media(sound(background()))));
            assert!(!is_offered(&media(sound(qr(background())))));
            assert!(asks_for_qr(&sound(lan(qr(background())))));
            assert!(asks_for_qr(&lan(sound(qr(background())))));
            assert!(!asks_for_qr(&sound(lan(background()))));
        }
        // A start that is not a background one is not offered under any flag.
        assert!(!is_offered(&sound(Action::HostUp)));
        assert!(!is_offered(&lan(sound(Action::HostDown))));
    }

    #[test]
    fn a_turned_away_start_with_qr_points_at_the_code_card_only_where_a_card_shows_it() {
        let start = Action::WithQr(Box::new(Action::HostDetach));
        assert_eq!(
            declined_start(&start, true),
            Resolved::Notice(QR_IN_CARD_NOTICE.into())
        );
        assert_eq!(
            declined_start(&start, false),
            Resolved::Notice("That command is not available here.".into())
        );
        // Without `--qr` the card has nothing to point at on any platform.
        assert_eq!(
            declined_start(&Action::HostDetach, true),
            Resolved::Notice("That command is not available here.".into())
        );
    }

    /// `/forget-key` runs `rdx devices forget-key` for one device, behind a card that says
    /// when to clear a key; the CLI's parser judges the words.
    #[test]
    fn forget_key_runs_the_cli_command_for_one_device_after_its_card() {
        let run = run_of("forget-key studio");
        assert_eq!(run.argv, ["devices", "forget-key", "studio"]);
        assert_eq!(run.confirm, Some(FORGET_KEY));
        assert_eq!(notice_of("forget-key"), "Usage: /forget-key <device>");
        assert!(notice_of("forget-key studio laptop").contains("Name one Tailscale device"));
    }

    #[test]
    fn forget_lets_the_cli_parser_judge_the_id() {
        assert_eq!(
            resolve("forget A1B2c3", 0),
            Resolved::Forget {
                id: "a1b2c3".into()
            }
        );
        assert!(notice_of("forget zz").contains("Invalid device id"));
        assert!(notice_of("forget a1b2 extra").contains("Invalid device id"));
        assert_eq!(notice_of("forget"), "Usage: /forget <id>");
    }

    #[test]
    fn name_runs_the_cli_for_a_tailscale_machine_and_a_bare_machine_id_clears_nothing() {
        let Resolved::Run(run) = resolve("name tailscale:nAbC1 Studio  Mac", 0) else {
            panic!("a machine name runs the command");
        };
        assert_eq!(
            run.argv,
            ["devices", "name", "tailscale:nAbC1", "Studio Mac"]
        );
        assert_eq!(run.reload, Reload::Names);
        let Resolved::Run(run) = resolve("name tailscale:nAbC1 --clear", 0) else {
            panic!("clearing a machine name runs the command");
        };
        assert_eq!(run.argv, ["devices", "name", "tailscale:nAbC1", "--clear"]);
        assert_eq!(
            notice_of("name tailscale:nAbC1"),
            "Usage: /name <id> [nickname|--clear]"
        );
    }

    #[test]
    fn name_lets_the_cli_parser_judge_the_id_and_the_name_and_clears_only_for_the_flag() {
        let named = |name: Option<&str>| Resolved::Name {
            id: "a1b2c3".into(),
            name: name.map(str::to_owned),
        };
        assert_eq!(resolve("name A1B2c3 Büro  Mac", 0), named(Some("Büro Mac")));
        assert_eq!(resolve("name a1b2c3 --clear", 0), named(None));
        // An id with nothing behind it clears nothing: the name is asked for.
        let asked = Resolved::AskName {
            id: "a1b2c3".into(),
        };
        assert_eq!(resolve("name A1B2c3", 0), asked);
        assert!(notice_of("name zz").contains("Invalid device id or name"));
        assert!(notice_of("name zz Studio").contains("Invalid device id or name"));
        let long = format!("name a1b2c3 {}", "x".repeat(41));
        assert!(notice_of(&long).starts_with("Invalid name"));
        assert!(notice_of("name a1b2c3 --json").starts_with("Invalid name"));
        assert_eq!(notice_of("name"), "Usage: /name <id> [nickname|--clear]");
    }

    #[test]
    fn unsupported_or_misused_input_becomes_an_honest_notice() {
        assert!(notice_of("refresh now").contains("takes no arguments"));
        // macOS takes flags after a background start, and answers `--qr` in its own test.
        if BACKGROUND_FLAGS.is_none() {
            assert!(notice_of("host detach --qr").contains("takes no arguments"));
        }
        assert!(notice_of("host down --qr").contains("takes no arguments"));
        assert!(notice_of("bogus").starts_with("Unknown command"));
        assert!(notice_of("").starts_with("Type a command"));
        assert!(notice_of("theme").starts_with("Usage: /theme"));
        assert!(notice_of("theme neon").starts_with("Unknown theme"));
    }

    #[test]
    fn join_takes_one_plain_target_and_leaves_its_grammar_to_the_join_path() {
        let cases = [
            ("join", "Usage: /join <target>"),
            ("join one two", "Usage: /join <target>"),
            ("join a\u{1b}b", "characters that cannot be used"),
        ];
        for (input, expected) in cases {
            if crate::CAN_JOIN {
                assert!(notice_of(input).contains(expected), "{input}");
            }
        }
        let long = format!("join {}", "a".repeat(MAX_TARGET + 1));
        if crate::CAN_JOIN {
            assert!(notice_of(&long).contains("too long"));
            assert_eq!(
                resolve("join 192.0.2.20", 0),
                Resolved::Join {
                    value: "192.0.2.20".into()
                }
            );
            assert_eq!(
                resolve("join Synthetic-Host", 0),
                Resolved::Join {
                    value: "Synthetic-Host".into()
                }
            );
        } else {
            for input in [
                "join synthetic",
                "open synthetic",
                "autojoin",
                "listen",
                "join --listen",
            ] {
                assert_eq!(notice_of(input), JOIN_UNAVAILABLE, "{input}");
            }
            assert_eq!(run_of("detach").argv, ["host", "--detach"]);
            assert!(notice_of("disconnect").starts_with("Unknown command"));
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn disconnect_is_offered_beside_join_and_takes_no_arguments() {
        assert_eq!(
            resolve("disconnect", 0),
            Resolved::Internal(Internal::Disconnect)
        );
        assert!(notice_of("disconnect now").contains("takes no arguments"));
        let names: Vec<_> = CATALOG.iter().map(|entry| entry.name).collect();
        assert!(names.contains(&"join") && names.contains(&"disconnect"));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn open_takes_a_target_like_join_and_detach_is_not_host_detach() {
        let value = "Synthetic-Host".to_owned();
        assert_eq!(resolve("open Synthetic-Host", 0), Resolved::Open { value });
        assert_eq!(
            notice_of("open one two"),
            "Usage: /open <target> [--display n]"
        );
        assert_eq!(resolve("detach", 0), Resolved::Internal(Internal::Detach));
        assert!(notice_of("detach now").contains("takes no arguments"));
        assert_eq!(run_of("host detach").argv, ["host", "--detach"]);
        assert_eq!(matches("detach")[0].name, "detach");
        assert!(matches("").iter().any(|entry| entry.name == "detach"));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn autojoin_toggles_under_both_its_names_and_the_cli_spelling_only_turns_it_on() {
        let toggle = Resolved::Internal(Internal::Listen(None));
        assert_eq!(resolve("autojoin", 0), toggle);
        assert_eq!(notice_of("autojoin now"), "/autojoin takes no arguments.");
        // The earlier name still runs it, whole or as far as it was typed, and is not listed.
        assert_eq!(resolve("listen", 0), toggle);
        assert_eq!(resolve("LISTEN", 0), toggle);
        assert_eq!(notice_of("listen now"), "/autojoin takes no arguments.");
        assert_eq!(matches("lis")[0].name, "autojoin");
        assert_eq!(complete("lis", 0).as_deref(), Some("autojoin"));
        assert!(CATALOG.iter().all(|entry| entry.name != "listen"));
        let on = Resolved::Internal(Internal::Listen(Some(true)));
        assert_eq!(resolve("join --listen", 0), on);
        // Anything else after `join` is still a target, and there is only ever one.
        assert_eq!(notice_of("join --listen now"), "Usage: /join <target>");
        // A habitual `/l` still opens the log.
        assert_eq!(resolve("l", 0), Resolved::Internal(Internal::Log));
    }

    #[test]
    fn a_partly_typed_detach_still_starts_background_hosting_and_never_moves_a_session() {
        for input in ["det", "/det", "deta", "detac", "DET"] {
            assert_eq!(matches(input)[0].name, "host detach", "{input}");
            assert_eq!(run_of(input).argv, ["host", "--detach"], "{input}");
            assert_eq!(complete(input, 0).as_deref(), Some("host detach"));
        }
    }

    #[test]
    fn internal_commands_and_themes_resolve() {
        let cases = [
            ("refresh", Internal::Refresh),
            ("devices", Internal::ShowPairings),
            ("doctor", Internal::ShowDoctor),
            ("help", Internal::Help),
            ("log", Internal::Log),
            ("quit", Internal::Quit),
            ("theme Day", Internal::Theme(ThemeKind::Day)),
        ];
        for (input, internal) in cases {
            assert_eq!(resolve(input, 0), Resolved::Internal(internal), "{input}");
        }
    }

    #[test]
    fn a_partial_name_runs_the_highlighted_row_and_an_exact_name_beats_the_highlight() {
        assert_eq!(resolve("ref", 0), Resolved::Internal(Internal::Refresh));
        let second = matches("host d")[1];
        assert_eq!(
            resolve("host d", 1),
            resolve(second.name, 0),
            "highlighted row {}",
            second.name
        );
        assert_eq!(run_of("host daemon").argv, ["host", "--daemon"]);
        assert_eq!(run_of("host down").label, "host down");
    }

    /// Takes the place of a required argument: a host's name, and also the shape of a guest
    /// link's ID.
    const SYNTHETIC_ARGUMENT: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    /// Takes the place of a device's ID: the start of one, as `/auth revoke` takes it.
    const SYNTHETIC_DEVICE_ID: &str = "0a1b2c3d";

    #[test]
    fn every_cli_command_in_the_catalog_parses_to_an_action_the_palette_offers() {
        for entry in CATALOG {
            if let Kind::Cli(prefix, _, _) = entry.kind {
                let arg = entry
                    .arg
                    .filter(|arg| !is_optional(arg))
                    .map(|_| match prefix {
                        ["auth", "revoke"] => SYNTHETIC_DEVICE_ID,
                        _ => SYNTHETIC_ARGUMENT,
                    });
                let words = prefix
                    .iter()
                    .copied()
                    .chain(arg)
                    .map(String::from)
                    .collect::<Vec<_>>();
                let action = crate::parse(&words).unwrap_or_else(|e| panic!("{}: {e}", entry.name));
                assert!(is_offered(&action), "{}", entry.name);
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn the_host_code_command_exists_where_a_host_can_be_asked_and_takes_no_arguments() {
        assert!(matches!(
            resolve("host code", 0),
            Resolved::Internal(Internal::HostCode)
        ));
        assert!(matches!(resolve("host code now", 0), Resolved::Notice(_)));
    }

    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    #[test]
    fn a_build_that_cannot_host_offers_no_code_or_firewall_rule_and_says_why_it_cannot_host() {
        let hidden = ["host code", "host up", "host allow-firewall"];
        assert!(CATALOG.iter().all(|entry| !hidden.contains(&entry.name)));
        assert_eq!(notice_of("host up"), crate::HOST_CATALOG_MISSING);
        assert_eq!(notice_of("host up --detach"), crate::HOST_CATALOG_MISSING);
        assert_eq!(notice_of("host up --no-lan"), crate::HOST_CATALOG_MISSING);
        // Its card would promise an administrator prompt that this build never raises.
        assert!(notice_of("host allow-firewall").starts_with("Unknown command"));
    }

    /// A build without a host catalog turns every start away, whichever order the flags are
    /// typed in. A build that can host takes the sound and media flags and `--qr` as a macOS
    /// one does, and a background start has commands of its own. Nothing is saved for any
    /// start that is turned away.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_start_from_here_takes_the_setting_flags_once_nothing_turns_them_away() {
        let setting_flags = [
            ("host up --audio", None, None, Some(true), false),
            (
                "host up --no-audio --lan",
                Some(true),
                None,
                Some(false),
                false,
            ),
            (
                "host up --lan --no-audio",
                Some(true),
                None,
                Some(false),
                false,
            ),
            (
                "host up --media-inside-tailscale",
                None,
                Some(true),
                None,
                false,
            ),
            (
                "host up --audio --no-media-inside-tailscale",
                None,
                Some(false),
                Some(true),
                false,
            ),
            ("host up --qr", None, None, None, true),
            (
                "host up --qr --no-audio --lan",
                Some(true),
                None,
                Some(false),
                true,
            ),
            (
                "host up --no-audio --media-inside-tailscale --qr",
                None,
                Some(true),
                Some(false),
                true,
            ),
        ];
        for (input, lan, media, audio, qr) in setting_flags {
            #[cfg(feature = "windows-host-catalog")]
            {
                let flags = Flags {
                    lan,
                    media,
                    audio,
                    mic: None,
                };
                let expected = Internal::HostUp { flags, qr };
                assert_eq!(resolve(input, 0), Resolved::Internal(expected), "{input}");
            }
            #[cfg(not(feature = "windows-host-catalog"))]
            {
                let _ = (lan, media, audio, qr);
                assert_eq!(notice_of(input), crate::HOST_CATALOG_MISSING, "{input}");
            }
        }
        #[cfg(feature = "windows-host-catalog")]
        for (input, said) in [
            ("host up --audio --detach", BACKGROUND_START_NOTICE),
            (
                "host up --media-inside-tailscale --detach",
                BACKGROUND_START_NOTICE,
            ),
        ] {
            assert_eq!(notice_of(input), said, "{input}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn host_up_takes_the_flags_of_the_cli_and_sends_background_starts_to_their_commands() {
        let host_up = |lan, media, audio, qr| {
            let flags = Flags {
                lan,
                media,
                audio,
                mic: None,
            };
            Resolved::Internal(Internal::HostUp { flags, qr })
        };
        for (input, expected) in [
            ("host up", host_up(None, None, None, false)),
            ("host u", host_up(None, None, None, false)),
            ("host up --qr", host_up(None, None, None, true)),
            ("host up --no-lan", host_up(Some(false), None, None, false)),
            ("host up --lan --qr", host_up(Some(true), None, None, true)),
            // The sound flag saves what `rdx host up --audio` saves, in any order.
            ("host up --audio", host_up(None, None, Some(true), false)),
            (
                "host up --no-audio",
                host_up(None, None, Some(false), false),
            ),
            (
                "host up --no-lan --audio",
                host_up(Some(false), None, Some(true), false),
            ),
            (
                "host up --qr --no-audio --lan",
                host_up(Some(true), None, Some(false), true),
            ),
            // So does the media flag, beside the others as without them.
            (
                "host up --media-inside-tailscale",
                host_up(None, Some(true), None, false),
            ),
            (
                "host up --no-media-inside-tailscale",
                host_up(None, Some(false), None, false),
            ),
            (
                "host up --audio --media-inside-tailscale",
                host_up(None, Some(true), Some(true), false),
            ),
            (
                "host up --no-media-inside-tailscale --no-audio --lan --qr",
                host_up(Some(true), Some(false), Some(false), true),
            ),
        ] {
            assert_eq!(resolve(input, 0), expected, "{input}");
        }
        assert_eq!(notice_of("host up --detach"), BACKGROUND_START_NOTICE);
        assert_eq!(notice_of("host up --daemon"), BACKGROUND_START_NOTICE);
        // A background start with the sound flag is still a background start.
        assert_eq!(
            notice_of("host up --no-audio --detach"),
            BACKGROUND_START_NOTICE
        );
        // A background start with the media flag is still a background start.
        assert_eq!(
            notice_of("host up --media-inside-tailscale --detach"),
            BACKGROUND_START_NOTICE
        );
        assert_eq!(
            notice_of("host up --media-inside-tailscale --no-media-inside-tailscale"),
            "Use either --media-inside-tailscale or --no-media-inside-tailscale once."
        );
        // The CLI's parser words what it turns down.
        assert_eq!(
            notice_of("host up --lan --no-lan"),
            "Use either --lan or --no-lan once."
        );
        assert_eq!(
            notice_of("host up --audio --no-audio"),
            "Use either --audio or --no-audio once."
        );
        assert!(notice_of("host up now").contains("Invalid arguments"));
    }

    #[test]
    fn a_background_start_may_set_lan_hosting_and_its_qr_flag_points_at_the_code_card() {
        assert_eq!(run_of("host detach").argv, ["host", "--detach"]);
        assert_eq!(
            run_of("host detach --no-lan").argv,
            ["host", "--detach", "--no-lan"]
        );
        assert_eq!(
            run_of("host daemon --lan").argv,
            ["host", "--daemon", "--lan"]
        );
        // A background host's code, and its QR code, are shown in a card wherever there is
        // `c`; a Windows build without a host catalog has none, so it runs no background
        // start with one.
        // The sound flag nests the start under another wrapper, which does not hide it.
        for input in [
            "host detach --qr",
            "host daemon --no-lan --qr",
            "host daemon --audio --no-lan --qr",
            "host detach --qr --no-audio",
        ] {
            let notice = notice_of(input);
            let points_at_card = notice == QR_IN_CARD_NOTICE;
            assert_eq!(points_at_card, SHOWS_CODE_CARD, "{input}: {notice}");
        }
        // No other word reaches the parser: it would take these, and start hosting at
        // sign-in under the name of `host detach`.
        for (input, name) in [
            ("host detach --daemon", "host detach"),
            ("host detach --install", "host detach"),
            ("host detach --daemon-remove", "host detach"),
            ("host detach --detach", "host detach"),
            ("host detach --lan now", "host detach"),
            ("host daemon --detach", "host daemon"),
        ] {
            let is_windows_daemon = cfg!(target_os = "windows") && name == "host daemon";
            let takes = if is_windows_daemon {
                DAEMON_TAKES_ONLY
            } else {
                TAKES_ONLY
            };
            let expected = format!("/{name} takes only {takes}.");
            assert_eq!(notice_of(input), expected, "{input}");
        }
        assert_eq!(
            notice_of("host detach --lan --no-lan"),
            "Use either --lan or --no-lan once."
        );
        assert!(matches!(resolve("host down --lan", 0), Resolved::Notice(_)));
    }

    /// `/host daemon` chooses administrator rights on Windows as `rdx host --daemon
    /// --elevated` does. No other start takes the flags, and no other platform offers them.
    #[test]
    fn only_the_sign_in_start_takes_the_elevation_flags_and_only_on_windows() {
        let detach = format!("/host detach takes only {TAKES_ONLY}.");
        assert_eq!(notice_of("host detach --elevated"), detach);
        if cfg!(target_os = "windows") {
            assert_eq!(
                run_of("host daemon --elevated").argv,
                ["host", "--daemon", "--elevated"]
            );
            assert_eq!(
                run_of("host daemon --no-lan --no-elevated").argv,
                ["host", "--daemon", "--no-lan", "--no-elevated"]
            );
            assert_eq!(
                notice_of("host daemon --elevated --no-elevated"),
                rdx_words::host::ELEVATED_ONCE
            );
        } else {
            let daemon = format!("/host daemon takes only {TAKES_ONLY}.");
            assert_eq!(notice_of("host daemon --elevated"), daemon);
        }
    }

    /// The sound flag is saved before a background start, as `rdx host --detach --audio`
    /// saves it, and the words that reach the CLI's parser are exactly the ones typed.
    #[test]
    fn a_background_start_takes_the_sound_flag() {
        for (input, argv) in [
            (
                "host detach --no-audio",
                &["host", "--detach", "--no-audio"][..],
            ),
            (
                "host daemon --audio --no-lan",
                &["host", "--daemon", "--audio", "--no-lan"],
            ),
        ] {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            assert!(run.confirm.is_none(), "{input}");
        }
        assert_eq!(
            notice_of("host detach --audio --no-audio"),
            "Use either --audio or --no-audio once."
        );
    }

    /// A Windows build that cannot host does not decide what that means for a start in the
    /// palette: the words go to the CLI as typed, which turns the start away before it saves
    /// anything.
    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    #[test]
    fn a_background_start_with_the_sound_flag_goes_to_the_cli_which_turns_it_away() {
        let (detach, daemon) = (crate::HOST_CATALOG_MISSING, crate::STARTUP_CATALOG_MISSING);
        for (input, argv, expected) in [
            (
                "host detach --no-audio",
                &["host", "--detach", "--no-audio"][..],
                detach,
            ),
            (
                "host daemon --audio --no-lan",
                &["host", "--daemon", "--audio", "--no-lan"],
                daemon,
            ),
        ] {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            let action = crate::parse(&run.argv).unwrap();
            let refused = crate::run(action, &mut Vec::new(), None).unwrap_err();
            assert_eq!(refused, expected, "{input}");
        }
    }

    /// `/host audio` alone shows the Host tab, and only `on` or `off` saves the setting;
    /// the CLI's parser judges the words, and any other is answered with the usage.
    /// `/host web` runs `rdx host web` with the same words, and refuses any other.
    #[test]
    fn host_web_runs_the_command_with_its_words() {
        for words in [&[][..], &["on"], &["off"]] {
            let Resolved::Run(run) = host_web(words) else {
                panic!("{words:?}");
            };
            let expected: Vec<String> = ["host", "web"]
                .iter()
                .chain(words)
                .map(ToString::to_string)
                .collect();
            assert_eq!(run.argv, expected);
            assert_eq!(run.label, expected.join(" "));
            assert!(run.confirm.is_none());
        }
        assert!(matches!(host_web(&["maybe"]), Resolved::Notice(_)));
    }

    /// `/host web password` has its own `Kind` and precedes `host web` in `CATALOG`, so exact
    /// typing, dropdown/fuzzy selection, and prefix typing all open the password card or run its
    /// subcommands instead of silently running `rdx host web`.
    #[test]
    fn host_web_password_resolves_from_exact_dropdown_fuzzy_and_prefix_typing() {
        assert_eq!(
            resolve("host web password", 0),
            Resolved::Internal(Internal::WebPassword)
        );
        assert_eq!(
            run_of("host web password clear").argv,
            ["host", "web", "password", "clear"]
        );
        assert_eq!(
            run_of("host web password reset-attempts").argv,
            ["host", "web", "password", "reset-attempts"]
        );
        assert_eq!(
            notice_of("host web password maybe"),
            "Usage: /host web password [clear|reset-attempts]"
        );
        #[cfg(not(target_os = "linux"))]
        {
            for input in ["hwp", "web pass", "host web p", "host web pass"] {
                assert_eq!(
                    resolve(input, 0),
                    Resolved::Internal(Internal::WebPassword),
                    "{input}"
                );
            }
            assert_eq!(
                run_of("host web pass clear").argv,
                ["host", "web", "password", "clear"]
            );
            let web_matches = matches("host web");
            let password_index = web_matches
                .iter()
                .position(|entry| entry.name == "host web password")
                .expect("host web password listed");
            assert_eq!(
                resolve("host web", password_index),
                Resolved::Internal(Internal::WebPassword)
            );
            assert_eq!(run_of("host web").argv, ["host", "web"]);
            assert_eq!(run_of("host web on").argv, ["host", "web", "on"]);
            assert_eq!(run_of("host web off").argv, ["host", "web", "off"]);
        }
    }

    /// Sign-out confirmation reflects that agent control is free and stays working, while
    /// Web Connect, guest links and app streaming stop until sign-in.
    #[test]
    fn auth_logout_confirm_card_names_account_features_and_not_agent_control() {
        let logout = run_of("auth logout");
        let body = logout.confirm.expect("logout asks first").body;
        assert!(body.contains("Web Connect"), "{body}");
        assert!(body.contains("guest links"), "{body}");
        assert!(body.contains("app streaming"), "{body}");
        assert!(!body.to_lowercase().contains("agent control"), "{body}");
    }

    #[test]
    fn host_audio_takes_on_or_off_and_alone_shows_the_host_tab() {
        for (input, expected) in [
            ("host audio", Internal::ShowHostAudio),
            ("host audio on", Internal::SoundSharing(true)),
            ("host audio off", Internal::SoundSharing(false)),
            ("HOST  Audio  off", Internal::SoundSharing(false)),
        ] {
            assert_eq!(resolve(input, 0), Resolved::Internal(expected), "{input}");
        }
        for input in [
            "host audio maybe",
            "host audio on off",
            "host audio --no-audio",
        ] {
            assert_eq!(notice_of(input), "Usage: /host audio [on|off]", "{input}");
        }
        assert_eq!(matches("host aud")[0].name, "host audio");
    }

    /// `/host p2p` takes `on`, `off`, or nothing; on macOS and Windows it resolves to the
    /// internal P2P actions, and on Linux it answers with the CLI's platform refusal.
    #[test]
    fn host_p2p_takes_on_or_off_and_alone_shows_the_host_tab() {
        for input in ["host p2p maybe", "host p2p on off", "host p2p On"] {
            assert_eq!(notice_of(input), "Usage: /host p2p [on|off]", "{input}");
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            for (input, expected) in [
                ("host p2p", Internal::ShowHostP2p),
                ("host p2p on", Internal::HostP2p(true)),
                ("host p2p off", Internal::HostP2p(false)),
                ("HOST  P2p  on", Internal::HostP2p(true)),
            ] {
                assert_eq!(resolve(input, 0), Resolved::Internal(expected), "{input}");
            }
            assert_eq!(matches("host p2")[0].name, "host p2p");
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            for input in ["host p2p", "host p2p on", "host p2p off"] {
                assert_eq!(
                    notice_of(input),
                    rdx_words::guest::host_p2p::NO_SETTING,
                    "{input}"
                );
            }
        }
    }

    /// `/host media` alone shows the setting, and only its full words save it. A start from
    /// here takes the media flags as `rdx host up`, `--detach` and `--daemon` do: a foreground
    /// start hands the setting to the interface's own start, and a background start runs the
    /// CLI with the words as typed, which saves it first.
    #[test]
    fn host_media_takes_its_two_switches_and_every_start_takes_the_media_flags() {
        for (input, expected) in [
            ("host media", Internal::ShowHostMedia),
            (
                "host media inside-tailscale on",
                Internal::MediaInsideTailscale(true),
            ),
            (
                "host media inside-tailscale off",
                Internal::MediaInsideTailscale(false),
            ),
        ] {
            assert_eq!(resolve(input, 0), Resolved::Internal(expected), "{input}");
        }
        for input in [
            "host media on",
            "host media inside-tailscale",
            "host media inside-tailscale maybe",
        ] {
            let usage = "Usage: /host media [inside-tailscale on|off]";
            assert_eq!(notice_of(input), usage, "{input}");
        }
        for (input, argv) in [
            (
                "host detach --media-inside-tailscale",
                &["host", "--detach", "--media-inside-tailscale"][..],
            ),
            (
                "host daemon --no-media-inside-tailscale",
                &["host", "--daemon", "--no-media-inside-tailscale"],
            ),
            (
                "host detach --no-lan --media-inside-tailscale --audio",
                &[
                    "host",
                    "--detach",
                    "--no-lan",
                    "--media-inside-tailscale",
                    "--audio",
                ],
            ),
        ] {
            let run = run_of(input);
            assert_eq!(run.argv, argv, "{input}");
            assert!(run.confirm.is_none(), "{input}");
        }
        assert_eq!(
            notice_of("host detach --media-inside-tailscale --no-media-inside-tailscale"),
            "Use either --media-inside-tailscale or --no-media-inside-tailscale once."
        );
    }

    /// `/host lan` alone shows the Host tab, and `reset-attempts` runs `rdx host lan
    /// reset-attempts`. Any other word but `on` or `off` is answered with the usage, the
    /// words of the removed LAN access command among them.
    #[test]
    fn host_lan_takes_on_off_or_reset_attempts_and_alone_shows_the_host_tab() {
        for (input, expected) in [
            ("host lan", Internal::ShowHost),
            ("host lan on", Internal::LanHosting(true)),
            ("host lan off", Internal::LanHosting(false)),
        ] {
            assert_eq!(resolve(input, 0), Resolved::Internal(expected), "{input}");
        }
        let reset = run_of("host lan reset-attempts");
        assert_eq!(reset.argv, ["host", "lan", "reset-attempts"]);
        assert!(reset.confirm.is_none());
        for input in [
            "host lan maybe",
            "host lan on off",
            "host lan reset-attempts now",
            "host lan access all --yes",
        ] {
            assert_eq!(notice_of(input), LAN_USAGE, "{input}");
        }
    }

    /// `/host guest` is the CLI command: one parser judges both, and a refusal is said in the
    /// CLI's sentence, with the interface's own usage. Without flags it is the CLI's one-step
    /// link too: this build's services and a plan asked of the signed-in account, or the CLI's
    /// refusal in a build that names no services (a release build without a relay).
    #[test]
    fn host_guest_uses_the_cli_parser() {
        let Resolved::Internal(Internal::HostGuest(command)) = resolve(
            "host guest --page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin --input --audio",
            0,
        ) else {
            panic!("the palette did not keep the command");
        };
        assert_eq!(command.splice, "ws://127.0.0.1:9");
        assert!(command.input && command.audio);
        match crate::host_guest::parse(&[]) {
            Ok(cli) => {
                let Resolved::Internal(Internal::HostGuest(plain)) = resolve("host guest", 0)
                else {
                    panic!("the palette did not keep the command without flags");
                };
                assert_eq!(plain, cli);
            }
            Err(refusal) => assert_eq!(notice_of("host guest"), refusal),
        }
        assert_eq!(notice_of("host guest --page"), rdx_words::guest::TUI_USAGE);
        assert_eq!(
            notice_of("host guest --page http://192.0.2.1 --splice ws://127.0.0.1:9 --plan p"),
            rdx_words::guest::PAGE_ADDRESS
        );
    }

    /// `/host guest list` and `/host guest revoke <id>` run the CLI commands, which judge their
    /// words: a revoke asks first and a word that is no link ID is turned away before it asks,
    /// while the flags of a link to mint still resolve as they did.
    #[test]
    fn host_guest_list_and_revoke_run_the_cli_and_a_revoke_asks_first() {
        let list = run_of("host guest list");
        assert_eq!(list.argv, ["host", "guest", "list"]);
        assert!(list.confirm.is_none());
        let id = "abcdefghijklmnopqrstuvwxyz";
        let revoke = run_of(&format!("host guest revoke {id}"));
        assert_eq!(revoke.argv, ["host", "guest", "revoke", id]);
        assert_eq!(revoke.confirm, Some(REVOKE_GUEST_LINK));
        assert_eq!(
            notice_of("host guest revoke not-an-id"),
            rdx_words::guest::REVOKE_BAD_ID
        );
        assert_eq!(
            notice_of("host guest revoke"),
            "Usage: /host guest revoke <id>"
        );
        assert!(matches!(
            resolve(
                "host guest --page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin --seconds 60",
                0
            ),
            Resolved::Internal(Internal::HostGuest(_))
        ));
    }

    /// `/auth devices` and the two revokes run the CLI commands, each revoke after its own
    /// card; a word that is no device ID is turned away before anything is asked.
    #[test]
    fn auth_devices_and_revoke_run_the_cli_and_a_revoke_asks_first() {
        let list = run_of("auth devices");
        assert_eq!(list.argv, ["auth", "devices"]);
        assert!(list.confirm.is_none());
        let one = run_of("auth revoke 0A1B2C3D");
        assert_eq!(one.argv, ["auth", "revoke", "0A1B2C3D"]);
        assert_eq!(one.confirm, Some(REVOKE_DEVICE));
        let others = run_of("auth revoke --others");
        assert_eq!(others.argv, ["auth", "revoke", "--others"]);
        assert_eq!(others.confirm, Some(REVOKE_OTHER_DEVICES));
        let bad_id = notice_of("auth revoke laptop");
        assert_eq!(bad_id, rdx_words::account::devices::BAD_ID);
        assert!(
            !bad_id.contains("rdx auth"),
            "names a terminal's command: {bad_id}"
        );
        assert_eq!(notice_of("auth revoke"), "Usage: /auth revoke <id>");
        assert_eq!(
            notice_of("auth revoke --others 0a1b2c3d"),
            "/auth revoke --others takes no arguments."
        );
    }

    /// Linux hosts from the interface as `rdx host up` does there, QR code, the LAN hosting,
    /// media route and sound settings included. A background start has a command of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hosts_from_the_interface_with_every_setting_the_cli_takes() {
        let host_up = |lan, media, audio, qr| {
            let flags = Flags {
                lan,
                media,
                audio,
                mic: None,
            };
            Resolved::Internal(Internal::HostUp { flags, qr })
        };
        assert_eq!(resolve("host up", 0), host_up(None, None, None, false));
        assert_eq!(resolve("host u", 0), host_up(None, None, None, false));
        assert_eq!(resolve("host up --qr", 0), host_up(None, None, None, true));
        assert_eq!(
            resolve("host up --lan", 0),
            host_up(Some(true), None, None, false)
        );
        assert_eq!(
            resolve("host up --no-lan --qr", 0),
            host_up(Some(false), None, None, true)
        );
        assert_eq!(
            resolve("host up --media-inside-tailscale", 0),
            host_up(None, Some(true), None, false)
        );
        assert_eq!(
            resolve("host up --lan --no-media-inside-tailscale", 0),
            host_up(Some(true), Some(false), None, false)
        );
        assert_eq!(
            resolve("host up --audio", 0),
            host_up(None, None, Some(true), false)
        );
        assert_eq!(
            resolve("host up --lan --media-inside-tailscale --no-audio", 0),
            host_up(Some(true), Some(true), Some(false), false)
        );
        for (input, expected) in [
            ("host up --detach", BACKGROUND_START_NOTICE),
            ("host up --daemon", BACKGROUND_START_NOTICE),
            (
                "host up --lan --no-lan",
                "Use either --lan or --no-lan once.",
            ),
        ] {
            assert_eq!(notice_of(input), expected, "{input}");
        }
        assert!(notice_of("host up now").contains("Invalid arguments"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_leaves_the_commands_it_turns_away_out_of_the_list_and_tab() {
        let listed: Vec<&str> = matches("").iter().map(|entry| entry.name).collect();
        for name in UNLISTED {
            assert!(!listed.contains(name), "{name}");
            assert!(
                matches(name).iter().all(|entry| entry.name != *name),
                "{name}"
            );
            let completed = complete(name, 0);
            assert_ne!(
                completed.as_deref().map(str::trim_end),
                Some(*name),
                "{name}"
            );
        }
        // Typed in full they still resolve, to the CLI's answer.
        // A partly typed `det` never finds `/detach`, which moves a session.
        for input in ["det", "deta", "detac"] {
            assert!(
                matches(input).iter().all(|entry| entry.name != "detach"),
                "{input}"
            );
        }
        assert_eq!(
            notice_of("stream Synthetic-Host"),
            rdx_words::stream::MACOS_OR_WINDOWS_ONLY
        );
        // The app's settings commands are offered exactly where this build has the app:
        // always a development build, and a release build compiled with the app's catalog.
        let has_app = rdx::component::has_app();
        for name in ["viewer", "quality"] {
            assert_eq!(listed.contains(&name), has_app, "{name}");
            assert_eq!(
                matches(name).iter().any(|entry| entry.name == name),
                has_app,
                "{name}"
            );
        }
        // The sound setting has a Linux host, so the palette offers it too.
        assert!(listed.contains(&"host audio"));
        for (input, argv) in [
            ("host detach", &["host", "--detach"][..]),
            ("viewer", &["viewer"][..]),
            ("quality", &["quality"][..]),
        ] {
            match resolve(input, 0) {
                Resolved::Run(run) => assert_eq!(run.argv, argv, "{input}"),
                other => panic!("{input:?} resolved to {other:?}"),
            }
        }
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn host_up_hosts_from_the_interface_and_sends_background_starts_away() {
        let host_up = |lan| {
            Resolved::Internal(Internal::HostUp {
                flags: Flags {
                    lan,
                    ..Flags::default()
                },
                qr: false,
            })
        };
        for (input, expected) in [
            ("host up", host_up(None)),
            ("host u", host_up(None)),
            ("host up --no-lan", host_up(Some(false))),
            ("host up --lan", host_up(Some(true))),
        ] {
            assert_eq!(resolve(input, 0), expected, "{input}");
        }
        assert_eq!(notice_of("host up --detach"), BACKGROUND_START_NOTICE);
        assert_eq!(notice_of("host up --daemon --lan"), BACKGROUND_START_NOTICE);
        // The CLI's parser words what it turns down.
        assert_eq!(
            notice_of("host up --lan --no-lan"),
            "Use either --lan or --no-lan once."
        );
        assert!(notice_of("host up now").contains("Invalid arguments"));
    }

    /// Protects `/host mic [status|on|off|install|uninstall]`, `/host guest --mic`, and start
    /// `--mic`/`--no-mic` parity with the CLI parser: a regression that drops a subcommand,
    /// allows `--mic` without `--input`, or loses `Action::MicForwarding` under `peel` fails here.
    #[test]
    fn host_mic_and_guest_mic_commands_use_cli_parsers() {
        for bad in ["host mic maybe", "host mic on off", "host mic --mic"] {
            assert_eq!(notice_of(bad), rdx_words::mic::cli::TUI_USAGE, "{bad}");
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            for (input, expected) in [
                ("host mic", Internal::ShowHostMic),
                ("host mic status", Internal::ShowHostMic),
                ("HOST MIC", Internal::ShowHostMic),
                ("host mic on", Internal::HostMic(true)),
                ("host mic off", Internal::HostMic(false)),
            ] {
                assert_eq!(resolve(input, 0), Resolved::Internal(expected), "{input}");
            }
            for (input, label, argv) in [
                (
                    "host mic install",
                    "host mic install",
                    ["host", "mic", "install"],
                ),
                (
                    "host mic uninstall",
                    "host mic uninstall",
                    ["host", "mic", "uninstall"],
                ),
            ] {
                let run = run_of(input);
                assert_eq!(run.label, label, "{input}");
                assert_eq!(run.argv, argv, "{input}");
                assert!(run.confirm.is_none(), "{input}");
                assert_eq!(run.reload, Reload::Host, "{input}");
            }
            assert_eq!(matches("host mi")[0].name, "host mic");
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            for input in [
                "host mic",
                "host mic status",
                "HOST MIC",
                "host mic on",
                "host mic off",
                "host mic install",
                "host mic uninstall",
            ] {
                assert_eq!(notice_of(input), rdx_words::mic::cli::NO_SETTING, "{input}");
            }
            assert!(matches("host mi")
                .iter()
                .all(|entry| entry.name != "host mic"));
        }

        let Resolved::Internal(Internal::HostGuest(cmd)) = resolve(
            "host guest --page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin --input --mic",
            0,
        ) else {
            panic!("expected /host guest --input --mic to parse");
        };
        assert!(cmd.input && cmd.mic);
        assert_eq!(
            notice_of(
                "host guest --page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin --mic"
            ),
            rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT
        );

        let wrapped = Action::MicForwarding {
            enabled: false,
            then: Box::new(Action::HostDetach),
        };
        let (flags, inner) = peel(&wrapped);
        assert_eq!(flags.mic, Some(false));
        assert!(matches!(inner, Action::HostDetach));
        assert!(is_offered(&wrapped));

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            assert_eq!(
                resolve("host up --mic", 0),
                Resolved::Internal(Internal::HostUp {
                    flags: Flags {
                        mic: Some(true),
                        ..Flags::default()
                    },
                    qr: false,
                })
            );
            assert_eq!(
                resolve("host up --no-mic", 0),
                Resolved::Internal(Internal::HostUp {
                    flags: Flags {
                        mic: Some(false),
                        ..Flags::default()
                    },
                    qr: false,
                })
            );
        }
        assert_eq!(
            run_of("host detach --no-mic").argv,
            ["host", "--detach", "--no-mic"]
        );
    }
}
