//! The words of the RDX app's main window, which the macOS, Windows and Linux shells share: its
//! sidebar, the page that hosts this computer, guest links, the RDX account, and the welcome
//! that walks a person through what the computer needs. The lines a command-line tool says
//! for a state reach these pages through `rdx app-bridge` in that tool's own words; these are
//! the labels around them.
//!
//! Where the two shells differ only by the platform, a function takes it ([`this_computer`]).

use crate::mac_settings::ControlPane;

/// The platform a shell runs on, for the few words that name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Windows,
    Linux,
}

// The sidebar.

pub const GUEST_LINKS: &str = "Guest Links";
pub const ACCOUNT: &str = "Account";
pub const SETTINGS: &str = "Settings";
/// The label of the Settings page's choice of who draws the pointer.
pub const POINTER: &str = "Pointer";
pub const WELCOME: &str = "Welcome";

/// The page that hosts this computer.
pub const fn this_computer(platform: Platform) -> &'static str {
    match platform {
        Platform::Mac => "This Mac",
        Platform::Windows => "This PC",
        Platform::Linux => "This Computer",
    }
}

// The Desk look's page leads and computer states (the owner's choice, 2026-10-31): each page
// opens with one plain sentence of what is true now.

/// The tab that lists the person's computers.
pub const COMPUTERS: &str = "Computers";

/// The one name of the placeholder rows, for a screen reader. The bars are not named.
pub const LOADING_COMPUTERS: &str = "Loading computers";

/// Said in place of the skeleton once a list with nothing cached has been loading for 10s.
pub const STILL_LOADING: &str = "Still loading…";

/// The button beside [`STILL_LOADING`] and [`LIST_FAILED`].
pub const RETRY: &str = "Retry";

/// Said in place of the skeleton when the list's read failed before any pass read it, with
/// Retry under it.
pub const LIST_FAILED: &str = "Couldn't load your computers";

/// Said with a failure that still shows the last answer.
pub const LAST_UPDATED: &str = "Last updated";

/// `LAST_UPDATED` and the time that answer was read, in UTC to the minute.
pub fn last_updated(seconds: u64) -> String {
    format!("{LAST_UPDATED} {}", crate::update::utc(seconds))
}

/// The name of this computer's block while its host has not been read ("Checking This PC…").
pub fn checking_host(platform: Platform) -> String {
    format!("Checking {}…", this_computer(platform))
}
pub const DISCONNECT: &str = "Disconnect";
/// The device in a session with this computer where the host reported no name for it, by
/// how it joined: the subject of [`host_lead_viewing`], so each starts a sentence.
pub const VIEWER_OVER_TAILSCALE: &str = "A Tailscale device";
pub const VIEWER_ON_THIS_NETWORK: &str = "A device on this network";

/// The title when a pass found no computer.
pub const NO_COMPUTERS_TITLE: &str = "No computers yet";

/// How a computer gets onto that list.
pub const NO_COMPUTERS_LINE: &str = "Pair one on this network with the code its host shows. A device you granted in Tailscale shows up on its own.";

/// How many computers the list holds, beside Your computers, when Show is hiding none.
pub fn device_count(count: usize) -> String {
    match count {
        1 => "1 device".to_owned(),
        n => format!("{n} devices"),
    }
}

pub fn computers_found(count: usize) -> String {
    match count {
        1 => "1 computer".to_owned(),
        n => format!("{n} computers"),
    }
}

/// This computer as a sentence names it after a verb ("is looking at this Mac").
fn this_computer_in_a_sentence(platform: Platform) -> &'static str {
    match platform {
        Platform::Mac => "this Mac",
        Platform::Windows => "this PC",
        Platform::Linux => "this computer",
    }
}

/// The lead of this computer's page while a device is in a session with it. `viewer` is the
/// name the host reported for the session's device, said as it is.
pub fn host_lead_viewing(viewer: &str, platform: Platform) -> String {
    format!(
        "{viewer} is looking at {}",
        this_computer_in_a_sentence(platform)
    )
}

/// The lead while the host runs and no device is in a session with it.
pub fn host_lead_ready(platform: Platform) -> String {
    format!("{} is ready for your devices", this_computer(platform))
}

/// The signed-in email as the account's button shows it: its own name, and of the domain
/// only the last label, so the address cannot be read off a screenshot ("dana@•••.com").
/// Anything that is not an address shows as the Account page's title.
pub fn masked_email(email: &str) -> String {
    let Some((name, domain)) = email.trim().rsplit_once('@') else {
        return ACCOUNT.to_owned();
    };
    if name.is_empty() || domain.is_empty() {
        return ACCOUNT.to_owned();
    }
    match domain.rsplit_once('.') {
        Some((_, last)) if !last.is_empty() => format!("{name}@\u{2022}\u{2022}\u{2022}.{last}"),
        _ => format!("{name}@\u{2022}\u{2022}\u{2022}"),
    }
}

/// The lead while no host runs on this computer.
pub fn host_lead_not_hosting(platform: Platform) -> String {
    format!("{} is not hosting", this_computer(platform))
}

// Shared.

pub const REFRESH: &str = "Refresh";
pub const WORKING: &str = "Working…";
pub const COPY: &str = "Copy";
pub const COPIED: &str = "Copied";
pub const CONTINUE_LABEL: &str = "Continue";
pub const BACK: &str = "Back";
pub const SKIP: &str = "Skip";
/// What moves a first-run step on when it was left undone (the owner's word, 2026-10-29).
pub const NEXT: &str = "Next";
pub const DONE: &str = "Done";
pub const CHECK_AGAIN: &str = "Check Again";
// Hosting this computer.

pub const HOSTING: &str = "Hosting";
pub const NOT_HOSTING: &str = "Not hosting";
pub const STOPPING: &str = "Stopping";
pub const HOST_UNREADABLE: &str = "Can't read the host";
pub const HOST_ISOLATED: &str = "Not read here";
pub const IN_THE_BACKGROUND: &str = "Runs in the background";
pub const IN_A_TERMINAL: &str = "Runs in a terminal";
pub const START_HOSTING: &str = "Start Hosting";
pub const STOP_HOSTING: &str = "Stop Hosting";
pub const HOSTING_BLURB: &str =
    "Let your other devices see and control this computer. Only devices you paired on this network, and your own devices granted RDX access in Tailscale, can join.";
pub const START_AT_SIGN_IN: &str = "Start hosting when you sign in";
pub const START_AT_SIGN_IN_NOTE: &str =
    "RDX hosts in the background from every sign-in, with no window open.";
pub const SECTION_PERMISSIONS: &str = "Permissions";
pub const SECTION_PAIRING: &str = "Pair a new device";
pub const SECTION_SAVED_PAIRINGS: &str = "Paired devices";
pub const SECTION_TAILSCALE_ACCESS: &str = "Tailscale access";
pub const SECTION_STATUS: &str = "What the host says";
pub const LAN_HOSTING: &str = "Devices on this network";
pub const LAN_HOSTING_NOTE: &str =
    "Paired devices on this network can join, and a new one can pair with a code.";
pub const SHARE_SOUND: &str = "Share sound";
pub const SHARE_SOUND_NOTE: &str = "Devices that join hear what this computer plays.";
/// The host page's card for Web Connect, as the site names it.
pub const SECTION_WEB_CONNECT: &str = "Web Connect";
pub const WEB_CONNECT_BLURB: &str =
    "Open this computer in a browser from your account page at getrdx.io. Nothing else can reach it this way.";
/// The switch that lets the account's page open this computer (`rdx host web on|off`).
pub const RDX_HOSTED: &str = "Allow Web Connect";
pub const RDX_HOSTED_NOTE: &str =
    "Turn this off and nobody can open this computer from a browser, even while it is signed in.";
/// Under the switch while this computer is not signed in to an RDX account.
pub const WEB_CONNECT_NEEDS_ACCOUNT: &str =
    "Web Connect works once this computer is signed in to your RDX account.";
pub const CONNECTION_PASSWORD: &str = "Web Connect password";
pub const CONNECTION_PASSWORD_NOTE: &str =
    "A browser asks for it before it opens this computer. Five wrong passwords in a row pause Web Connect for 15 minutes, then longer each time.";
/// Where the Web Connect password stands, as the app says it beside its buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebPasswordLine {
    NotSet,
    Unreadable,
    Set,
    /// Wrong passwords paused Web Connect for about this many more minutes.
    Paused {
        minutes: u64,
    },
    /// A password is set, but its count of wrong tries cannot be read.
    TriesUnreadable,
}

impl WebPasswordLine {
    pub fn sentence(self) -> String {
        match self {
            Self::NotSet => "No password is set. Anyone signed in to your RDX account can open this computer from a browser.".to_owned(),
            Self::Unreadable => "The saved password can't be read, so Web Connect lets nobody in. Set it again, or remove it.".to_owned(),
            Self::Set => "A password is set.".to_owned(),
            Self::Paused { minutes } => format!(
                "A password is set. Wrong passwords paused Web Connect for about {minutes} more minute{}. Reset Wrong Tries ends the pause.",
                if minutes == 1 { "" } else { "s" }
            ),
            Self::TriesUnreadable => "A password is set, but its count of wrong tries can't be read, so Web Connect lets nobody in. Reset Wrong Tries fixes this.".to_owned(),
        }
    }
}

pub const PASSWORD_FIELD: &str = "Password";
pub const PASSWORD_AGAIN_FIELD: &str = "Type it again";
pub const SET_PASSWORD: &str = "Set Password";
pub const CHANGE_PASSWORD: &str = "Change Password";
pub const REMOVE_PASSWORD: &str = "Remove Password";
pub const RESET_PASSWORD_TRIES: &str = "Reset Wrong Tries";
/// Said when the two typed passwords differ, by the app and by `rdx host web password`.
pub const PASSWORD_MISMATCH: &str = "The two passwords were not the same. Nothing was saved.";
pub const MEDIA_INSIDE_TAILSCALE: &str = "Keep Tailscale sessions inside Tailscale";
pub const MEDIA_INSIDE_TAILSCALE_NOTE: &str =
    "A device that joined over Tailscale receives video and sound only over Tailscale, never over this network.";
/// The host page's switch for bilateral direct peer-to-peer upgrades (`rdx host p2p on|off`).
pub const DIRECT_P2P: &str = crate::guest::DIRECT_P2P_HOST_SETTING_LABEL;
pub const DIRECT_P2P_NOTE: &str = crate::guest::DIRECT_P2P_HOST_SETTING_NOTE;
pub const SCREEN_RECORDING: &str = "Screen Recording";
pub const SCREEN_RECORDING_NOTE: &str = "Shows this screen to the devices that join.";
pub const ACCESSIBILITY_NOTE: &str = "Lets them use the pointer and the keyboard.";
pub const GRANTED: &str = "Allowed";
pub const NOT_GRANTED: &str = "Not allowed";
pub const GRANT_UNKNOWN: &str = "Not known yet";
pub const PERMISSIONS_BELONG_TO_HOST: &str =
    "These permissions belong to RDX Host, the part of RDX that shares this screen, not to this window. Allow opens RDX Host's own permission window: macOS asks there, and then lists RDX Host in System Settings.";
/// Beside a permission the running host reports as not allowed: the host shows its own
/// permission window (`rdx host permissions`).
pub const ALLOW_IN_HOST: &str = "Allow";
/// Restarts a background host, so that it reads a permission switched on since it started.
pub const RESTART_HOSTING: &str = "Restart Hosting";
pub const RESTART_HOSTING_NOTE: &str =
    "macOS lets RDX Host use a permission you switched on only once it restarts.";
pub const PERMISSIONS_NEED_HOST: &str =
    "Start hosting to see whether RDX Host has these permissions.";
/// Beside a permission whose state the running host does not know: System Settings at that
/// permission's list, where the person can look. It changes nothing there.
pub const OPEN_SCREEN_RECORDING_SETTINGS: &str = "Open Screen Recording Settings";

/// The same for the pane that lets RDX Host control the computer, by the name `pane` has on
/// the person's Mac ([`ControlPane`]). Where the version is not known it says Accessibility,
/// the short name, since a button holds no aside; the pane it opens is the same either way.
pub const fn open_control_settings(pane: ControlPane) -> &'static str {
    match pane {
        ControlPane::Accessibility | ControlPane::Either => "Open Accessibility Settings",
        ControlPane::DeviceControl => "Open Device Control and Data Access Settings",
    }
}
/// Where those go: System Settings > Privacy & Security > Screen Recording, and >
/// Accessibility (the macOS app's `HostPermissionLinks`).
pub const SCREEN_RECORDING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
pub const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

// The Settings page's Hosting section: Restart Hosting, asked twice before it acts, since it
// disconnects whoever is connected. Cancel is `crate::app::CANCEL`.

pub const SECTION_HOSTING: &str = "Hosting";
/// Under the section's heading.
pub const RESTART_HOSTING_ABOUT: &str =
    "Restart Hosting stops hosting on this computer and starts it again the way it was started. Anyone connected is disconnected.";
/// The first press: a confirmation follows.
pub const RESTART_HOSTING_ARM: &str = "Restart Hosting…";
/// The armed block's question and the line under it.
pub const RESTART_CONFIRM_TITLE: &str = "Restart hosting now?";
pub const RESTART_CONFIRM_BODY: &str =
    "Anyone connected to this computer is disconnected. They can join again once hosting is back.";
pub const RESTART_NOW: &str = "Restart Now";
/// Said as the armed block goes when nobody pressed Restart Now in time, and what a restart
/// whose stop failed opens with.
pub const HOSTING_NOT_RESTARTED: &str = "Hosting was not restarted.";
/// Offered after a restart whose start failed, while no host runs.
pub const START_HOSTING_AGAIN: &str = "Start Hosting Again";

/// How long the armed block waits for Restart Now.
pub fn restart_countdown(seconds: u64) -> String {
    format!("Confirm within {}", seconds_words(seconds))
}

fn seconds_words(seconds: u64) -> String {
    match seconds {
        1 => "1 second".to_owned(),
        n => format!("{n} seconds"),
    }
}

/// Why Restart Hosting cannot be used now.
pub const RESTART_NO_HOST: &str = "Hosting is off, so there is nothing to restart.";
pub const RESTART_IN_A_TERMINAL: &str =
    "Hosting runs in a terminal on this computer. Stop and start it there.";
pub const RESTART_HOST_SETTLING: &str =
    "The host is stopping, or has not said how it was started. Try again in a moment.";
pub const RESTART_HOST_NOT_READ: &str =
    "The host can't be read from here, so it can't be restarted from this window.";

/// Where a restart stands while it runs, and once the host came back.
pub const RESTART_STOPPING: &str = "Stopping hosting…";
pub const RESTART_STARTING: &str = "Starting hosting again…";
pub const RESTART_WAITING: &str = "Waiting for the host to come back…";
pub const RESTART_DONE: &str = "Hosting restarted";

/// The step of a restart that did not go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartStep {
    /// The stop failed: hosting runs as it did.
    Stop,
    /// The stop went through and the start failed: no host runs now.
    Start,
    /// The start went through and the host did not report running in time.
    NotBack,
}

/// Said after a restart's failed start once the host's own status says no host runs.
pub const RESTART_NOT_HOSTING_NOW: &str = "This computer is not hosting now.";

/// What a restart that did not go through says: which step failed, then why, where a reason
/// was given. After a failed start, `is_not_hosting` (the host's own status says no host runs)
/// adds [`RESTART_NOT_HOSTING_NOW`]; a start's answer alone never says it.
pub fn restart_failed(step: RestartStep, reason: Option<&str>, is_not_hosting: bool) -> String {
    let lead = match step {
        RestartStep::Stop => HOSTING_NOT_RESTARTED,
        RestartStep::Start => "Hosting stopped but couldn't start again.",
        RestartStep::NotBack => "Hosting started again, but the host hasn't reported back yet.",
    };
    let mut said = lead.to_owned();
    if let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        said.push(' ');
        said.push_str(reason);
    }
    if is_not_hosting && step == RestartStep::Start {
        said.push(' ');
        said.push_str(RESTART_NOT_HOSTING_NOW);
    }
    said
}

pub const SHOW_PAIRING_CODE: &str = "Show Pairing Code";
pub const NEW_CODE: &str = "New Code";
pub const PAIRING_CODE_NOTE: &str =
    "Type this code on the device that pairs, or scan it with RDX on a phone. It works once.";
pub const RESET_ATTEMPTS: &str = "Reset Pairing Attempts";
pub const SHOW_ACCESS: &str = "Show Who Has Access";
pub const ACCESS_SNIPPET: &str = "Copy Grant for Every Device";
pub const FORGET: &str = "Forget";
pub const RENAME: &str = "Rename";
/// Over the name field of a saved pairing on This PC.
pub const PAIRING_NAME_NOTE: &str =
    "The name shows on this computer only. Leave it empty to use the name the device gave.";
/// The device list's filter menu: what its header says, and its name for a screen reader.
pub const SHOW_GROUPS: &str = "Show";
pub const SHOW_GROUPS_NAME: &str = "Show groups";
/// The page button that opens the filter as a sheet, and the sheet's title (the GPUI
/// interface; the other shells keep a menu).
pub const SHOW_GROUPS_BUTTON: &str = "Show Groups…";
pub const SHOW_GROUPS_TITLE: &str = "Show Groups";

/// The button on a hidden group's line, named by the group it shows.
pub fn show_group_named(title: &str) -> String {
    format!("{SHOW_GROUPS} {title}")
}

// What kind of address a device's address is, in the Addresses sheet.

pub const ADDRESS_TAILSCALE_V4: &str = "Tailscale IPv4";
pub const ADDRESS_TAILSCALE_V6: &str = "Tailscale IPv6";
pub const ADDRESS_LOCAL_V4: &str = "Local network IPv4";
pub const ADDRESS_LOCAL_V6: &str = "Local network IPv6";
pub const ADDRESS_OTHER_V4: &str = "IPv4";
pub const ADDRESS_OTHER_V6: &str = "IPv6";
/// Text that is no IP address.
pub const ADDRESS_TEXT: &str = "Address";
pub const NO_PAIRINGS: &str = "No devices are paired with this computer yet.";
pub const PAIRED_HOST: &str = "This computer joins it";
pub const PAIRED_VIEWER: &str = "It can control this computer";
/// A pairing whose exchange did not finish.
pub const PAIRING_PENDING: &str = "Pairing not finished";
pub const FIREWALL: &str = "Let RDX through Windows Defender Firewall";
pub const FIREWALL_NOTE: &str =
    "Other computers on your network can't reach this PC until RDX's firewall rules are added. Windows will ask for permission.";
/// The Welcome's network step on Linux, where nothing asks and RDX changes no firewall.
pub const STEP_NETWORK_LINUX: &str =
    "RDX finds your computers on this network by itself. If this computer runs a firewall, it has to let RDX through.";

/// What the Welcome's network step says on `platform`: Windows' firewall asks, macOS asks
/// whether RDX may look, and Linux asks nothing.
pub fn network_note(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => FIREWALL_NOTE,
        Platform::Mac => STEP_NETWORK_BODY,
        Platform::Linux => STEP_NETWORK_LINUX,
    }
}
pub const FIREWALL_IN_PLACE: &str = "Firewall rules are in place.";
pub const FIREWALL_PUBLIC_NETWORK_TITLE: &str = "This network is set to Public";
pub const FIREWALL_PUBLIC_NETWORK_STATE: &str = "Public network";
pub const FIREWALL_PAIRING_PUBLIC_NOTE: &str =
    "Windows blocks local pairing on Public networks. Switch this network to Private in Windows Network Settings before pairing.";
pub const ELEVATED: &str = "Host with administrator rights";
pub const ELEVATED_NOTE: &str =
    "Lets RDX control windows that run as administrator. Applies the next time you start hosting, and hosting then also starts at sign-in. Windows asks for permission each time a new build is installed.";
pub const ELEVATED_RUNNING_WITHOUT: &str =
    "Hosting is running without administrator rights. Stop and start hosting to use them.";
pub const ELEVATED_RUNNING_WITH: &str =
    "Hosting is running with administrator rights. Stop and start hosting to drop them.";
/// When the pairing code ends.
pub fn code_expires_in(seconds: u64) -> String {
    if seconds <= 1 {
        "Expires now".to_owned()
    } else {
        format!("Expires in {seconds} seconds")
    }
}

// Guest links.

pub const GUEST_TITLE: &str = "Share this screen with a link";
pub const GUEST_BLURB: &str =
    "Anyone with the link can see this screen in a browser or the RDX app, one guest at a time, until the link ends or you turn it off.";
pub const GUEST_DURATION: &str = "Link lasts";
pub const GUEST_CONTROL: &str = "Let the guest use the pointer and the keyboard";
pub const GUEST_CONTROL_ELEVATED_NOTE: &str = "Unavailable while hosting runs with administrator rights. Turn Host with administrator rights off in This PC and restart hosting to allow control.";
pub const GUEST_SOUND: &str = "Let the guest hear this computer";
pub const CREATE_LINK: &str = "Create Link";
pub const COPY_LINK: &str = "Copy Link";
pub const TURN_OFF_LINK: &str = "Turn Off Link";
pub const LINK_LIVE: &str = "Link is live";
pub const LINK_PREPARING: &str = "Preparing the link…";
pub const LINK_ENDED: &str = "Link ended";
pub const YOUR_LINKS: &str = "Your links";
pub const NO_LINKS: &str = "No links yet. A link you create appears here.";
pub const REVOKE: &str = "Revoke";
pub const GUEST_NEEDS_ACCOUNT: &str = "Sign in to your RDX account to create guest links.";
pub const GUEST_NEEDS_HOSTING: &str =
    "Guest links share this screen through RDX Host. Start hosting first.";
pub const GUEST_NEEDS_SCREEN_RECORDING: &str = "Guest links need Screen Recording permission for RDX Host. Allow it in System Settings > Privacy & Security, then restart hosting.";
pub const GUEST_ADDRESS_NOTE: &str =
    "The link is the key: anyone who has it can open it while it lasts. Send it only to the person you mean.";

/// A duration a link can be asked to last, in seconds.
pub const GUEST_DURATIONS: [u64; 5] = [15 * 60, 60 * 60, 4 * 60 * 60, 8 * 60 * 60, 24 * 60 * 60];

/// How a link duration is named in the picker.
pub fn guest_duration(seconds: u64) -> String {
    let minutes = seconds / 60;
    match (minutes / 60, minutes % 60) {
        (0, 1) => "1 minute".to_owned(),
        (0, m) => format!("{m} minutes"),
        (24, 0) => "1 day".to_owned(),
        (1, 0) => "1 hour".to_owned(),
        (h, 0) => format!("{h} hours"),
        (h, m) => format!("{h} h {m} min"),
    }
}

// Guest links asked twice: creating a link opens this screen to whoever holds it, and turning
// one off or revoking it disconnects whoever uses it. Cancel is `crate::app::CANCEL`, and the
// countdown under each question is `restart_countdown`.

/// The first presses: a confirmation follows each.
pub const CREATE_LINK_ARM: &str = "Create Link…";
pub const TURN_OFF_LINK_ARM: &str = "Turn Off Link…";
pub const REVOKE_ARM: &str = "Revoke…";
/// The second presses.
pub const CREATE_NOW: &str = "Create Link";
pub const TURN_OFF_NOW: &str = "Turn Off Now";
pub const REVOKE_NOW: &str = "Revoke Now";
/// The questions of the armed blocks.
pub const CREATE_LINK_QUESTION: &str = "Create a guest link?";
pub const TURN_OFF_LINK_QUESTION: &str = "Turn off this link?";
/// Said as an armed block goes when nobody pressed its second press in time; a revoke's is
/// [`link_not_revoked`].
pub const LINK_NOT_CREATED: &str = "The guest link was not created.";
pub const LINK_NOT_TURNED_OFF: &str = "The link was not turned off.";
/// Turning a link off closes it on the host at once; it is never served again.
pub const TURN_OFF_LINK_EFFECT: &str =
    "A guest using it is disconnected now, and the link stops working for good.";
/// Revoking is account-wide and goes through the account service: nobody can open the link
/// from then on, and the host that serves it stops at its next check.
pub const REVOKE_LINK_EFFECT: &str =
    "Nobody can open it again, and a guest using it is disconnected within about a minute.";
/// The live block's words while the link is being turned off.
pub const LINK_STOPPING: &str = "Turning off the link…";
/// The live block's words once turning the link off has taken long: the link's own thread
/// ends it when its bridge ends, so there is nothing to retry.
pub const LINK_STILL_STOPPING: &str = "Still turning off the link…";

/// The question of a revoke, naming the computer whose link it is: a revoke reaches a link of
/// any computer of the account, not only this one.
pub fn revoke_link_question(computer: &str) -> String {
    format!("Revoke the link to {computer}?")
}

/// The spoken name of a listed link's Revoke…: which link it revokes, since each row's button
/// says the same on screen.
pub fn revoke_link_for(computer: &str) -> String {
    format!("Revoke the link to {computer}")
}

// The spoken names of a saved pairing's buttons on This Computer (issue 713): which device
// each acts on, since every device's buttons say the same on screen. A first press that asks
// twice has the same name as the one-press act.

/// Rename's spoken name.
pub fn rename_device(device: &str) -> String {
    format!("Rename {device}")
}

/// Forget's (and Forget…'s) spoken name.
pub fn forget_device(device: &str) -> String {
    format!("Forget {device}")
}

/// [`CHECK_THAT_COMPUTER`]'s spoken name.
pub fn check_rdx_of(device: &str) -> String {
    format!("Check the RDX version of {device}")
}

/// [`UPDATE_THAT_COMPUTER`]'s spoken name.
pub fn update_rdx_on(device: &str) -> String {
    format!("Update RDX on {device}")
}

/// [`RESET_QUALITY`]'s (and [`RESET_QUALITY_ARM`]'s) spoken name.
pub fn reset_quality_for(device: &str) -> String {
    format!("Reset quality settings for {device}")
}

/// What a revoke that went through says, in place of the lines `rdx` printed. `computer` is the
/// listed link's, where the list still held it.
pub fn link_revoked(computer: Option<&str>) -> String {
    match computer {
        Some(computer) => format!("The link to {computer} is revoked."),
        None => "The link is revoked.".to_owned(),
    }
}

/// What a revoke that did not go through opens with; the reason follows on the next line.
pub fn link_not_revoked(computer: Option<&str>) -> String {
    match computer {
        Some(computer) => format!("The link to {computer} was not revoked."),
        None => "The link was not revoked.".to_owned(),
    }
}

/// What a link about to be created grants, for how long: a link made with input lets its guest use
/// the pointer and the keyboard, one without lets them use neither. Each sentence holds on every
/// host: the link lasts at most its duration, since it ends sooner at its plan's end, a link
/// made with sound carries it only from a host that shares its sound with guests (not Linux's guest
/// host, a host built without sound, or one whose capture failed), and microphone forwarding is
/// available only when input is allowed and the host permits it. The input clause states what the
/// link allows, not what the host applies: a host may still apply no input (a Mac host without
/// Accessibility, for example).
pub fn guest_grant(seconds: u64, input: bool, audio: bool, mic: bool) -> String {
    let input_clause = if input {
        "The link lets them use the pointer and the keyboard"
    } else {
        "They can't use the pointer or the keyboard"
    };
    let sound = if audio {
        "they can hear this computer if it shares its sound with guests"
    } else {
        "they can't hear this computer"
    };
    let base = format!(
        "Anyone with the link can see this screen for up to {}. {input_clause}, and {sound}.",
        guest_duration(seconds)
    );
    if input && mic {
        format!("{base} The link lets them use their microphone if this computer allows it.")
    } else {
        base
    }
}

/// What a screen reader says as any confirmation card appears: the act, its effect, and the
/// confirm button label. Cancel takes keyboard focus as the card opens.
pub fn armed_announcement(question: &str, effect: &str, confirm: &str) -> String {
    let act = question.strip_suffix('?').unwrap_or(question);
    format!("{act}. {effect} Press {confirm} to confirm.")
}

pub const ENTER_EMAIL: &str = "Enter your email address first.";
pub const ENTER_SIGN_IN_CODE: &str = "Enter the sign-in code from your email.";

// This computer's page asked twice, in the interface's hub: stopping hosting, forgetting a
// pairing, resetting or updating a paired host, and setting or removing the connection
// password each take a first press that arms and a second that acts. Cancel is
// `crate::app::CANCEL`, the countdown `restart_countdown`, the announcement
// `armed_announcement`, and Update Its RDX's question `crate::update`'s.

/// The first presses: a confirmation follows each. Update Its RDX's is
/// [`UPDATE_THAT_COMPUTER`].
pub const STOP_HOSTING_ARM: &str = "Stop Hosting…";
pub const FORGET_ARM: &str = "Forget…";
pub const RESET_QUALITY_ARM: &str = "Reset Quality Settings…";
pub const REMOVE_PASSWORD_ARM: &str = "Remove Password…";
pub const SET_PASSWORD_ARM: &str = "Set Password…";
/// The second presses. Setting the password is [`SET_PASSWORD`] or [`CHANGE_PASSWORD`], and
/// resetting a host's quality is [`RESET_NOW`], as Reset All's second press is.
pub const STOP_NOW: &str = "Stop Now";
pub const FORGET_NOW: &str = "Forget Now";
pub const UPDATE_NOW: &str = "Update Now";
pub const REMOVE_NOW: &str = "Remove Now";

pub const STOP_HOSTING_QUESTION: &str = "Stop hosting?";
/// What each act of this page says as its armed block goes when nobody pressed its second
/// press in time, by the name its question showed: that the act was not done, never why.
pub const HOSTING_NOT_STOPPED: &str = "Hosting was not stopped.";

pub fn not_forgotten(name: &str) -> String {
    format!("{name} was not forgotten.")
}

pub fn quality_not_reset(name: &str) -> String {
    format!("The quality settings for {name} were not reset.")
}

pub fn rdx_not_updated(name: &str) -> String {
    format!("RDX on {name} was not updated.")
}

pub const PASSWORD_NOT_REMOVED: &str = "The connection password was not removed.";
pub const PASSWORD_NOT_SET: &str = "The connection password was not set.";
pub const PASSWORD_NOT_CHANGED: &str = "The connection password was not changed.";

/// A host that stops ends every session it has open. A guest link runs through the host on
/// macOS and Windows, so its guest is disconnected too; on Linux the guest-link host is the
/// command's own process beside the host, which stopping hosting does not end
/// (`docs/cli.md`, `rdx host guest`).
pub const fn stop_hosting_effect(platform: Platform) -> &'static str {
    match platform {
        Platform::Mac | Platform::Windows => {
            "Anyone connected to this computer is disconnected now, a guest included, and nobody can join it until hosting starts again."
        }
        Platform::Linux => {
            "Anyone connected to this computer is disconnected now, except a guest who joined through a guest link: stopping hosting does not end that session. Nobody else can join it until hosting starts again."
        }
    }
}

pub fn forget_question(name: &str) -> String {
    format!("Forget {name}?")
}

/// Forgetting a device that joins this computer revokes its pairing; only a pairing made again
/// with a new one-time code lets it back in (`docs/lan-pairing.md`). While this computer's host
/// runs, the host forgets it, which also ends a session from it (`docs/cli.md`, `rdx devices
/// forget`).
pub fn forget_viewer_effect(name: &str) -> String {
    format!(
        "{name} can no longer join this computer on your local network until you pair it again with a new code. If it is connected now, its session ends."
    )
}

/// Forgetting a host this computer joins removes this computer's pairing with it.
pub fn forget_host_effect(name: &str) -> String {
    format!(
        "This computer can no longer join {name} on your local network until you pair it again with a new code."
    )
}

/// Asking a paired host to update RDX, which is what `rdx update <machine>` does, said
/// without the command (`docs/cli.md`,
/// `docs/superpowers/specs/2026-10-19-remote-update-design.md`).
pub fn update_host_question(name: &str) -> String {
    format!("Update RDX on {name}?")
}

pub const UPDATE_HOST_EFFECT: &str = "Its host downloads the newest RDX of its channel and restarts with it. A session open there ends while it restarts. If the new RDX does not start, the one before starts again.";

pub fn reset_quality_question(name: &str) -> String {
    format!("Reset the quality settings for {name}?")
}

/// What `rdx quality reset <device>` forgets: the device's saved entry, its notice choice
/// included; the default stays.
pub const RESET_QUALITY_EFFECT: &str =
    "Its saved quality and its notice choice are cleared. It starts again from the default quality.";

pub const REMOVE_PASSWORD_QUESTION: &str = "Remove the connection password?";
/// Without a password, the account's signed grant alone opens a host with Web Connect on.
pub const REMOVE_PASSWORD_EFFECT: &str =
    "While Web Connect is on, anyone signed in to your RDX account can then open this computer from a browser without a password.";

/// Setting a password where none is set, and changing the one that is.
pub const SET_PASSWORD_QUESTION: &str = "Set the connection password?";
pub const SET_PASSWORD_EFFECT: &str =
    "A browser can then open this computer through Web Connect only with this password.";
pub const CHANGE_PASSWORD_QUESTION: &str = "Change the connection password?";
pub const CHANGE_PASSWORD_EFFECT: &str =
    "The old password stops working. A browser can then open this computer through Web Connect only with the new one.";

// The RDX account.

pub const ACCOUNT_BLURB: &str =
    "Your RDX account holds your plan and your guest links. Sign in with your email: RDX sends a one-time code, and never asks for a password.";
pub const EMAIL: &str = "Email";
pub const SEND_CODE: &str = "Send Code";
pub const SIGN_IN_CODE: &str = "Code";
pub const SIGN_IN: &str = "Sign In";
pub const SIGN_OUT: &str = "Sign Out";
pub const OTHER_EMAIL: &str = "Use Another Email";
pub const SIGNED_IN_DEVICES: &str = "Signed-in devices";
pub const NOT_SIGNED_IN: &str = "Not signed in";
/// Signs out every device of the account but this computer (`rdx auth revoke --others`).
pub const SIGN_OUT_OTHERS: &str = "Sign Out All Others…";
pub const SIGN_OUT_OTHERS_TITLE: &str = "Sign out every other device?";
pub const SIGN_OUT_OTHERS_BODY: &str =
    "Each of them will need to sign in again. This computer stays signed in.";
/// Marks this computer in the list of signed-in devices.
pub const SIGNED_IN_HERE: &str = "This computer";

/// Under a signed-in device's name: when it signed in, when it was last active and from where,
/// in the words of `rdx auth devices`.
pub fn account_device_detail(
    signed_in: &str,
    last_active: Option<&str>,
    ip: Option<&str>,
) -> String {
    let mut parts = vec![format!("Signed in {signed_in}")];
    if let Some(last_active) = last_active {
        parts.push(format!("last active {last_active}"));
    }
    if let Some(ip) = ip {
        parts.push(ip.to_owned());
    }
    parts.join(" · ")
}

pub fn signed_in_as(email: &str) -> String {
    format!("Signed in as {email}")
}

pub fn code_sent_to(email: &str) -> String {
    format!("RDX emailed a code to {email}. Type it here.")
}

// The Go menu and the command palette over the main window.

pub const GO_MENU: &str = "Go";
/// The Edit menu's item that shows the Computers page with the keyboard in its search.
pub const MENU_FIND: &str = "Find";
pub const PALETTE_SEARCH: &str = "Search computers, sessions and actions";
pub const PALETTE_NO_MATCHES: &str = "No matches";
// The palette names an action by what it does, where the sidebar and the Go menu name a page by
// what it is.

pub const REFRESH_COMPUTERS: &str = "Refresh Computers";

// The palette's rows for the open session windows, which share a name with the computer they
// are open to.

pub const PALETTE_SESSION_CONNECTING: &str = "Connecting…";
// What a screen reader is told where the window shows no words of its own.

/// The guest link's address, which is a bearer link and is not read out.
pub const GUEST_LINK_ADDRESS: &str = "Guest link address";
/// The hint of a session control that opens a list of options.
pub const SHOWS_OPTIONS: &str = "Shows options";

/// How far a pairing code being typed has come: a count, never a character of the code.
pub fn code_entry_progress(entered: usize, is_complete: bool) -> String {
    match (is_complete, entered) {
        (true, _) => "Code complete".to_owned(),
        (false, 1) => "1 character entered".to_owned(),
        (false, n) => format!("{n} characters entered"),
    }
}

// The welcome.

/// The button on the Account page that opens the welcome's steps again.
pub const SHOW_WELCOME: &str = "Show Welcome";
pub const STEP_NETWORK_TITLE: &str = "Find computers nearby";
pub const STEP_NETWORK_BODY: &str =
    "RDX looks for your computers on this network. macOS asks once whether it may; choose Allow.";
pub const STEP_NETWORK_ALLOWED: &str = "RDX can look for computers on this network.";
pub const STEP_NETWORK_WAITING: &str = "Waiting for macOS to ask, or for your answer.";
pub const STEP_TAILSCALE_TITLE: &str = "Reach them from anywhere";
pub const STEP_TAILSCALE_BODY: &str =
    "With Tailscale, RDX reaches the computers of your tailnet wherever they are. A host lets in only your own devices that you granted RDX access in the Tailscale admin console.";
pub const STEP_TAILSCALE_READY: &str = "Tailscale runs on this computer.";
pub const GET_TAILSCALE: &str = "Get Tailscale";
pub const TAILSCALE_DOWNLOAD: &str = "https://tailscale.com/download";
pub const STEP_HOST_TITLE: &str = "Share this computer";
/// The hosting step where no permissions are shown under it (Windows and Linux).
pub const STEP_HOST_BODY_PLAIN: &str =
    "To be used from your other devices, this computer hosts. It can start again at every sign-in if you choose.";
pub const STEP_ACCOUNT_TITLE: &str = "Sign in to RDX";
pub const STEP_ACCOUNT_BODY: &str =
    "RDX emails you a one-time code, so there is no password to remember. You can skip this and sign in later from Account.";
/// Over the list of what an account adds, on the Welcome's sign-in step.
pub const ACCOUNT_GAINS_TITLE: &str = "With an account";
/// What an account adds: a name and one line each. Hosting and joining need no account.
pub const ACCOUNT_GAINS: [(&str, &str); 4] = [
    (
        "Web Connect",
        "Open your computers in any browser from your account page.",
    ),
    (
        "Guest links",
        "Show this screen to someone without RDX, for as long as you choose. Needs a plan or a guest pass.",
    ),
    (
        "App streaming",
        "Stream a single app window from a computer. Comes with RDX Standard and Unlimited.",
    ),
    (
        "Your devices in one place",
        "See where your account is signed in, and sign any device out.",
    ),
];
/// Under the list: what works without an account.
pub const ACCOUNT_GAINS_FREE: &str =
    "Hosting and joining your own computers works without an account.";
pub const STEP_DONE_TITLE: &str = "You're ready";
pub const STEP_DONE_BODY: &str =
    "Pick a computer to connect to, or come back here whenever you want to share this one.";

// The account's plan, on the Account page.
pub const PLAN_TITLE: &str = "Your plan";
pub const PLAN_FREE: &str = "Free";
pub const PLAN_STANDARD: &str = "Standard";
pub const PLAN_UNLIMITED: &str = "Unlimited";
pub const PLAN_UNKNOWN: &str = "Unknown";
pub const PLAN_INCLUDED: &str = "Included";
pub const GUEST_USAGE_TITLE: &str = "Guest link data this period";
pub const FEATURE_APP_STREAMING: &str = "App streaming";
pub const FEATURE_GUEST_LINKS: &str = "Guest links";
/// Beside a feature the plan does not unlock.
pub const PREMIUM_ONLY: &str = "Premium only";
/// The hint over a feature, or a control, the plan does not unlock.
pub const PREMIUM_ONLY_HINT: &str =
    "Comes with RDX Standard and Unlimited. You can pick a plan on the pricing page.";
/// The button beside a feature the plan does not unlock: opens the pricing page.
pub const SEE_PLANS: &str = "See Plans";
pub const PRICING_URL: &str = "https://getrdx.io/pricing";
/// The hint over guest links on a plan that does not unlock them.
pub const GUEST_LINKS_LOCKED_HINT: &str =
    "Guest links come with RDX Standard and Unlimited, or with a guest pass. You can get either on the pricing page.";

/// Bytes in decimal units, as the plans count them: "12.4 GB".
pub fn data_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} bytes"),
        _ if size >= 100.0 => format!("{size:.0} {}", UNITS[unit]),
        _ => format!("{:.1} {}", size, UNITS[unit]).replace(".0 ", " "),
    }
}

/// A period's guest link data against its cap: "12.4 GB of 50 GB", "1.2 TB used of 1 TB
/// (fair use)", or "3.1 GB used" without a cap.
pub fn guest_usage(used: u64, cap: Option<u64>, fair_use: bool) -> String {
    match (cap, fair_use) {
        (Some(cap), false) => format!("{} of {}", data_size(used), data_size(cap)),
        (Some(cap), true) => format!("{} of {} (fair use)", data_size(used), data_size(cap)),
        (None, _) => format!("{} used", data_size(used)),
    }
}

/// When the period's count starts again, as a UTC date: "Resets 10 Nov 2026".
pub fn usage_resets(at_unix: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day) = civil(at_unix.div_euclid(86_400));
    format!("Resets {day} {} {year}", MONTHS[(month - 1) as usize])
}

/// Guest passes left: "1 guest pass left", "3 guest passes left".
pub fn passes_left(passes: i64) -> String {
    match passes {
        1 => "1 guest pass left".to_owned(),
        passes => format!("{} guest passes left", passes.max(0)),
    }
}

/// The proleptic Gregorian date of a day counted from 1970-01-01.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

// The app browser: a Tailscale host's apps, to stream one.
/// The footer's button that joins the selected computer.
pub const CONNECT: &str = "Connect";
pub const APPS_BUTTON: &str = "Apps…";
/// Under a computer whose apps the plan does not let this account stream.
pub const APPS_LOCKED_NOTE: &str =
    "Streaming a single app comes with RDX Standard and Unlimited. Apps opens your account, where you can sign in or pick a plan.";
pub const APPS_SEARCH: &str = "Search apps";
pub const APPS_RUNNING: &str = "Running";
pub const APPS_INSTALLED: &str = "Installed";
pub const APPS_STREAM: &str = "Stream";
pub const APPS_ASKING: &str = "Loading apps…";

/// The app browser's title.
pub fn apps_on(name: &str) -> String {
    format!("Apps on {name}")
}

// Giving a Tailscale machine a name on this computer.
pub const RENAME_DEVICE: &str = "Rename…";
pub const RESET_NAME: &str = "Reset Name";
// Updating another computer's RDX (`rdx update <machine>`); the question is `update`'s. A
// window names the product, never the command.
pub const UPDATE_THAT_COMPUTER: &str = "Update RDX…";
pub const CHECK_THAT_COMPUTER: &str = "Check for RDX Updates";
pub const UPDATE: &str = "Update";
// Forgetting the quality settings the app remembers (`rdx quality reset`).
pub const RESET_QUALITY: &str = "Reset Quality Settings";
pub const RESET_ALL_QUALITY: &str = "Reset Quality for Every Device…";
pub const RESET_ALL_QUALITY_TITLE: &str = "Reset every device's quality settings?";
pub const RESET_ALL_QUALITY_BODY: &str =
    "Every device starts again from the default quality, and every notice choice is cleared. The default is kept.";
/// Said as the armed block goes when nobody pressed Reset Now in time.
pub const RESET_ALL_QUALITY_NOT_DONE: &str = "The quality settings were not reset.";
pub const RESET: &str = "Reset";
// Where Settings asks twice before it resets every device's quality: the first press is
// `RESET_ALL_QUALITY`, the armed block's question and the line under it are the title and body
// above, its countdown is `restart_countdown`, and Cancel is `crate::app::CANCEL`.
pub const RESET_NOW: &str = "Reset Now";
pub const RESETTING_ALL_QUALITY: &str = "Resetting quality for every device…";
/// Where the reset of every device's quality went through and `rdx` said nothing more.
pub const RESET_ALL_QUALITY_DONE: &str = "Quality settings were reset for every device.";
/// The button under a selected computer on Windows that opens the rest of its actions.
pub const MORE_ACTIONS: &str = "More…";
/// The close button of a toast, read out.
pub const DISMISS: &str = "Dismiss";
// The app's updater (`docs/superpowers/specs/2026-10-28-app-updater-design.md`).
pub const CHECK_FOR_UPDATES: &str = "Check for Updates…";
pub const CHECKING_FOR_UPDATES: &str = "Checking for updates…";
pub const INSTALL_AND_RELAUNCH: &str = "Install and Relaunch";
pub const LATER: &str = "Later";
pub const UPDATING: &str = "Updating…";
pub const AUTO_UPDATE_CHECK: &str = "Check for updates automatically";
pub const AUTO_UPDATE_CHECK_NOTE: &str =
    "RDX looks for a newer build of its channel when it opens and every six hours. It installs one only when you ask.";

/// The offer of a newer build, by the version lines `rdx` gives ("rdx 0.2.0", or
/// "rdx 0.1.0 (development 1a2b3c4)"), each named as RDX: a development build keeps its
/// revision, since the channel's versions alike tell no build from another.
pub fn update_available(published: &str, current: &str) -> String {
    format!(
        "{} is available. This computer has {}.",
        as_rdx(published),
        as_rdx(current)
    )
}

/// A version line of `rdx`, named as the product.
fn as_rdx(line: &str) -> String {
    match line.strip_prefix("rdx ") {
        Some(version) => format!("RDX {version}"),
        None => line.to_owned(),
    }
}

pub const RENAME_NOTE: &str =
    "This name shows on this computer only. The device and Tailscale keep their own name.";

// A hosting change that takes a while: a card stands where it was asked while it runs, and
// says how it ended in a short title. What `rdx` printed waits behind Show Details. A
// setting's switch ([`Change::is_quick`]) says how it ended in a toast of its title alone.

/// The hosting changes the main window says the end of in its own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    StartHosting,
    StopHosting,
    SignInStartupOn,
    SignInStartupOff,
    ElevatedOn,
    ElevatedOff,
    AllowFirewall,
    InstallVirtualMic,
    UninstallVirtualMic,
    LanOn,
    LanOff,
    AudioOn,
    AudioOff,
    MicOn,
    MicOff,
    MediaInsideOn,
    MediaInsideOff,
    WebOn,
    WebOff,
    DirectP2pOn,
    DirectP2pOff,
}

impl Change {
    /// A setting's switch, which ends in a moment: no card follows it, only a toast of how
    /// it ended.
    pub fn is_quick(self) -> bool {
        matches!(
            self,
            Change::LanOn
                | Change::LanOff
                | Change::AudioOn
                | Change::AudioOff
                | Change::MicOn
                | Change::MicOff
                | Change::MediaInsideOn
                | Change::MediaInsideOff
                | Change::WebOn
                | Change::WebOff
                | Change::DirectP2pOn
                | Change::DirectP2pOff
                | Change::ElevatedOn
                | Change::ElevatedOff
        )
    }
}

/// A change's card: its title while it runs, once `rdx` says it went well, and once it did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeWords {
    pub working: &'static str,
    pub done: &'static str,
    pub failed: &'static str,
}

pub fn change_words(change: Change) -> ChangeWords {
    let (working, done, failed) = match change {
        Change::StartHosting => (
            "Starting hosting…",
            "Hosting started",
            "Couldn't start hosting",
        ),
        Change::StopHosting => (
            "Stopping hosting…",
            "Hosting stopped",
            "Couldn't stop hosting",
        ),
        Change::SignInStartupOn => (
            "Setting up hosting at sign-in…",
            "Hosting starts at every sign-in",
            "Couldn't set up hosting at sign-in",
        ),
        Change::SignInStartupOff => (
            "Turning off hosting at sign-in…",
            "Hosting no longer starts at sign-in",
            "Couldn't turn off hosting at sign-in",
        ),
        Change::ElevatedOn => (
            "Saving administrator rights…",
            "This PC will host with administrator rights",
            "Couldn't save administrator rights",
        ),
        Change::ElevatedOff => (
            "Saving without administrator rights…",
            "This PC will host without administrator rights",
            "Couldn't save administrator rights",
        ),
        Change::AllowFirewall => (
            "Updating Windows Defender Firewall…",
            "Firewall rules are in place",
            "Couldn't update the firewall",
        ),
        Change::InstallVirtualMic => (
            crate::mic::HOST_MIC_INSTALLING,
            crate::mic::HOST_MIC_INSTALLED,
            crate::mic::HOST_MIC_INSTALL_FAILED_TITLE,
        ),
        Change::UninstallVirtualMic => (
            crate::mic::HOST_MIC_UNINSTALLING,
            crate::mic::HOST_MIC_UNINSTALLED,
            crate::mic::HOST_MIC_UNINSTALL_FAILED_TITLE,
        ),
        Change::LanOn => (
            "Letting devices on this network join…",
            "Devices on this network can join",
            "Couldn't let devices on this network join",
        ),
        Change::LanOff => (
            "Closing joining from this network…",
            "Devices on this network can no longer join",
            "Couldn't close joining from this network",
        ),
        Change::AudioOn => (
            "Turning on sound sharing…",
            "Sound is shared",
            "Couldn't turn on sound sharing",
        ),
        Change::AudioOff => (
            "Turning off sound sharing…",
            "Sound is no longer shared",
            "Couldn't turn off sound sharing",
        ),
        Change::MicOn => (
            crate::mic::HOST_MIC_TURNING_ON,
            crate::mic::HOST_MIC_ON_DONE,
            crate::mic::HOST_MIC_TURN_ON_FAILED,
        ),
        Change::MicOff => (
            crate::mic::HOST_MIC_TURNING_OFF,
            crate::mic::HOST_MIC_OFF_DONE,
            crate::mic::HOST_MIC_TURN_OFF_FAILED,
        ),
        Change::MediaInsideOn => (
            "Keeping Tailscale sessions inside Tailscale…",
            "Tailscale sessions stay inside Tailscale",
            "Couldn't keep Tailscale sessions inside Tailscale",
        ),
        Change::MediaInsideOff => (
            "Letting Tailscale sessions use this network…",
            "Tailscale sessions may use this network",
            "Couldn't let Tailscale sessions use this network",
        ),
        Change::WebOn => (
            "Allowing Web Connect…",
            "Web Connect is allowed",
            "Couldn't allow Web Connect",
        ),
        Change::WebOff => (
            "Turning off Web Connect…",
            "Web Connect is off",
            "Couldn't turn off Web Connect",
        ),
        Change::DirectP2pOn => (
            "Allowing direct peer-to-peer…",
            "Direct peer-to-peer is allowed",
            "Couldn't allow direct peer-to-peer",
        ),
        Change::DirectP2pOff => (
            "Turning off direct peer-to-peer…",
            "Direct peer-to-peer is off",
            "Couldn't turn off direct peer-to-peer",
        ),
    };
    ChangeWords {
        working,
        done,
        failed,
    }
}

/// Under a change's title while it runs: what may come up meanwhile, so that a wait never
/// looks like a hang.
pub fn change_note(change: Change, platform: Platform) -> &'static str {
    match (platform, change) {
        (_, change) if change.is_quick() => CHANGE_A_MOMENT,
        (Platform::Windows, Change::StopHosting | Change::SignInStartupOff) => CHANGE_A_MOMENT,
        (Platform::Windows, _) => {
            "Windows may ask for your approval. If no prompt shows, look for it on the taskbar."
        }
        (Platform::Mac, Change::SignInStartupOn) => {
            "macOS may ask you to allow RDX in Login Items. This can take a few seconds."
        }
        (Platform::Mac, Change::InstallVirtualMic | Change::UninstallVirtualMic) => {
            crate::mic::HOST_MIC_ADMIN_NOTE_MAC
        }
        (Platform::Mac, _) => CHANGE_A_MOMENT,
        // A Linux host starts as a user service of the desktop session: nothing asks.
        (Platform::Linux, _) => CHANGE_A_MOMENT,
    }
}

const CHANGE_A_MOMENT: &str = "This can take a few seconds.";

/// The toast that says how a change ended where its card is not shown: its title, with any
/// follow-up note on success or the reason under a failure.
pub fn change_told(change: Change, ok: bool, reason: Option<&str>) -> String {
    let said = change_words(change);
    match (ok, reason.filter(|text| !text.trim().is_empty())) {
        (true, Some(note)) => format!("{}. {note}", said.done.trim_end_matches('.')),
        (true, None) => said.done.to_owned(),
        (false, Some(reason)) => format!("{}\n{reason}", said.failed),
        (false, None) => said.failed.to_owned(),
    }
}

/// What the running host did about a setting that was saved, as the bridge reads it from
/// the host's own report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostTook {
    /// No host runs: the next one reads the setting as it starts.
    NoHost,
    /// The host's own report shows the new setting in effect.
    Confirmed,
    /// The host follows the setting, and its report did not show the change in time.
    NotConfirmed,
    /// The host keeps the setting it started with: it is of a build that does not go by it.
    NotFollowed,
    /// The host could not be asked, or its report could not be read.
    Unchecked,
}

/// What is known of this computer's running host and who it lets in over Tailscale, as the
/// bridge's access list says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessRule {
    /// No host runs: the next one lets in only devices allowed in the admin console.
    NoHost,
    /// The running host is confirmed to let in only devices allowed in the admin console.
    GrantedOnly,
    /// The running host is confirmed and finds no Tailscale it can use: it lets nobody in.
    Nobody,
    /// A host from before the access rule, which lets in every device of the account.
    Older,
    /// A host runs and could not be checked.
    Unchecked,
    /// This `rdx` keeps a state of its own and reads neither the host nor who it refused.
    Isolated,
}

/// Why the bridge could not read the local Tailscale for the access list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailscaleUnread {
    /// No Tailscale is found where RDX looks for one.
    NotFound,
    /// One is found that RDX does not use.
    Refused,
    /// Tailscale was asked and gave no list.
    NoAnswer,
}

/// The heading over the access list that Show Who Has Access asks for.
pub const WHO_HAS_ACCESS: &str = "Who has access";

/// What is told once the list a press of Show Who Has Access asked for lands (issue 708):
/// how many devices it lists.
pub fn who_has_access_told(count: usize) -> String {
    format!("{WHO_HAS_ACCESS}: {}", device_count(count))
}
/// A device in the access list that has no name of its own.
pub const UNNAMED_DEVICE: &str = "Unnamed device";
/// Under a device whose grant this build cannot read.
pub const ACCESS_NOT_UNDERSTOOD: &str =
    "Allowed in a way this version of RDX can't read, so it can't connect.";
pub const ACCESS_REFUSED_UNREADABLE: &str = "RDX couldn't read which devices were turned away.";
/// The first line of a failed ask, over the fault's own sentence. No other failure on the page
/// begins with it.
pub const ACCESS_FAILED: &str = "RDX couldn't read who has access.";

/// What the list's grants come to, by what is known of the running host. Only a host that is
/// confirmed, or none, has the rule said as its own.
pub fn access_rule_lead(rule: AccessRule) -> &'static str {
    match rule {
        AccessRule::NoHost => "When this computer hosts, it lets in over Tailscale only your own devices that you allow in the Tailscale admin console.",
        AccessRule::GrantedOnly => "This computer lets in over Tailscale only your own devices that you allow in the Tailscale admin console.",
        AccessRule::Nobody => "This computer's host finds no Tailscale it can use, so it lets nobody in over Tailscale.",
        AccessRule::Older => "This computer's host is an older RDX that lets in every device on your Tailscale account. Once it restarts with this version, it lets in only the devices allowed below.",
        AccessRule::Unchecked => "RDX couldn't check this computer's host. A host of this version lets in only the devices allowed below.",
        AccessRule::Isolated => "RDX isn't reading this computer's host right now, so this shows only what Tailscale says.",
    }
}

/// Said where Tailscale was read and lists no other device of the owner's. A host that may
/// let in more than the grants (an older one, or one not checked), or one that was not read,
/// is never said to let no one else in.
pub fn access_no_devices(rule: AccessRule) -> &'static str {
    match rule {
        AccessRule::Older | AccessRule::Unchecked | AccessRule::Isolated => {
            "No other device of yours is on Tailscale."
        }
        AccessRule::NoHost | AccessRule::GrantedOnly | AccessRule::Nobody => {
            "No other device of yours is on Tailscale, so no one else has access over Tailscale."
        }
    }
}

/// Said where Tailscale lists devices and every one of them is known not to be allowed. A host
/// that may let in more than the grants (an older one, or one not checked), or one that was
/// not read, is never said to let no one else in.
pub fn access_none_allowed(rule: AccessRule) -> &'static str {
    match rule {
        AccessRule::Older | AccessRule::Unchecked | AccessRule::Isolated => {
            "None of your other devices is allowed in the Tailscale admin console."
        }
        AccessRule::NoHost | AccessRule::GrantedOnly | AccessRule::Nobody => {
            "No one else has access over Tailscale: none of your other devices is allowed in the Tailscale admin console."
        }
    }
}

/// Why the list holds no device of Tailscale's.
pub fn access_unread(unread: TailscaleUnread) -> &'static str {
    match unread {
        TailscaleUnread::NotFound => {
            "RDX can't find Tailscale on this computer, so it can't show your devices."
        }
        TailscaleUnread::Refused => {
            "RDX doesn't use the Tailscale it found on this computer, so it can't show your devices."
        }
        TailscaleUnread::NoAnswer => {
            "Tailscale didn't answer, so RDX can't show your devices. Make sure Tailscale is running and signed in."
        }
    }
}

/// Under a device the host refused, `seconds` ago.
pub fn access_refused(seconds: u64) -> String {
    format!(
        "Tried to connect {} and was turned away",
        crate::ago(seconds)
    )
}

/// Why a setting was not changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotChanged {
    /// The setting could not be saved on this computer.
    NotSaved,
    /// This `rdx` runs with a state directory of its own and leaves the installed setting
    /// alone.
    Isolated,
}

/// The toast of a setting's switch: its title, and under it what the running host did where
/// that is not plainly the title. Only the host's own report says a change is in effect.
pub fn setting_told(change: Change, took: Result<HostTook, NotChanged>) -> String {
    let said = change_words(change);
    match took {
        Ok(HostTook::NoHost | HostTook::Confirmed) => said.done.to_owned(),
        Ok(HostTook::NotFollowed) if matches!(change, Change::ElevatedOn | Change::ElevatedOff) => {
            let note = if matches!(change, Change::ElevatedOn) {
                ELEVATED_RUNNING_WITHOUT
            } else {
                ELEVATED_RUNNING_WITH
            };
            format!("{SETTING_SAVED}\n{note}")
        }
        Ok(took) => format!("{SETTING_SAVED}\n{}", host_took(took).unwrap_or_default()),
        Err(reason) => format!("{}\n{}", said.failed, not_changed(reason)),
    }
}

/// What the running host did about a saved setting, where it is worth a line.
pub fn host_took(took: HostTook) -> Option<&'static str> {
    match took {
        HostTook::NoHost | HostTook::Confirmed => None,
        HostTook::NotConfirmed => Some("The running host hasn't confirmed it yet."),
        HostTook::NotFollowed => {
            Some("The running host doesn't go by this setting. Stop and start hosting to apply it.")
        }
        HostTook::Unchecked => Some("RDX couldn't check whether the running host took it."),
    }
}

pub fn not_changed(reason: NotChanged) -> &'static str {
    match reason {
        NotChanged::NotSaved => "The setting couldn't be saved on this computer. Try again.",
        NotChanged::Isolated => {
            "This copy of RDX keeps its own settings, so it leaves this one alone."
        }
    }
}

/// The title of a setting that was saved where the running host has not shown it in effect.
pub const SETTING_SAVED: &str = "Setting saved";

/// Under a host switch whose saved file could not be read.
pub const SETTING_UNREADABLE: &str =
    "This setting could not be read on this computer. Toggle it to save a new choice.";

// Outcomes of GUI actions asked through the app bridge, worded for a window with no terminal.

pub const SIGNED_IN: &str = "Signed in to your RDX account.";
pub const SIGN_IN_FAILED: &str = "Couldn't sign in. Check the code and try again.";
pub const SIGNED_OUT: &str = "Signed out of your RDX account.";
pub const SIGN_OUT_FAILED: &str = "Couldn't sign out right now. Try again.";

pub fn device_signed_out(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("Signed out {name}."),
        None => "Signed out that device.".to_owned(),
    }
}

pub const DEVICE_SIGN_OUT_FAILED: &str = "Couldn't sign out that device. Try again.";
pub const OTHER_DEVICES_SIGNED_OUT: &str = "Signed out every other device.";
pub const OTHER_DEVICES_SIGN_OUT_FAILED: &str = "Couldn't sign out your other devices. Try again.";

pub fn pairing_forgotten(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("Forgot {name}."),
        None => "Pairing forgotten.".to_owned(),
    }
}

pub fn pairing_not_forgotten(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("Couldn't forget {name}. Try again."),
        None => "Couldn't forget that pairing. Try again.".to_owned(),
    }
}

pub const PAIRING_RENAMED: &str = "Saved the pairing's name.";
pub const PAIRING_NAME_CLEARED: &str = "Cleared the pairing's name.";
pub const PAIRING_NOT_RENAMED: &str = "Couldn't save the pairing's name. Try again.";
pub const ATTEMPTS_RESET: &str = "Pairing attempts were reset.";
pub const ATTEMPTS_NOT_RESET: &str = "Couldn't reset pairing attempts. Try again.";
pub const QUALITY_RESET_DONE: &str = "Quality settings were reset.";
pub const QUALITY_RESET_FAILED: &str = "Couldn't reset quality settings. Try again.";
pub const RESET_ALL_QUALITY_FAILED: &str =
    "Couldn't reset quality settings for every device. Try again.";
pub const WEB_PASSWORD_SET: &str = "Connection password saved.";
pub const WEB_PASSWORD_LENGTH: &str =
    "A connection password has 8 to 256 characters. Nothing was saved.";
pub const WEB_PASSWORD_NOT_SET: &str = "Couldn't save the connection password. Try again.";
pub const WEB_PASSWORD_CLEARED: &str = "Connection password removed.";
pub const WEB_PASSWORD_NOT_CLEARED: &str = "Couldn't remove the connection password. Try again.";
pub const WEB_PASSWORD_ATTEMPTS_RESET: &str = "Connection password attempts were reset.";
pub const WEB_PASSWORD_ATTEMPTS_NOT_RESET: &str =
    "Couldn't reset connection password attempts. Try again.";
pub const REMOTE_CHECK_UP_TO_DATE: &str = "RDX on that computer is up to date.";
pub const REMOTE_CHECK_AVAILABLE: &str = "A newer version of RDX is available for that computer.";
pub const REMOTE_CHECK_UNCOMPARABLE: &str = "Couldn't tell whether that computer is up to date.";
pub const REMOTE_CHECK_FAILED: &str = "Couldn't check RDX on that computer. Try again.";
pub const REMOTE_UPDATE_DONE: &str = "RDX on that computer was updated.";
pub const REMOTE_UPDATE_FAILED: &str = "Couldn't update RDX on that computer. Try again.";
pub const ALLOW_FIREWALL_FAILED: &str =
    "Couldn't allow RDX through Windows Defender Firewall. Try again.";
pub const ACCESS_SNIPPET_FAILED: &str = "Couldn't prepare the Tailscale grant snippet. Try again.";
pub const LINK_REVOKE_FAILED_DETAIL: &str = "Check your connection and try again.";

// The system alert a shell shows where its launch of the RDX window (the interface) showed
// nothing: it was missing, the system did not start it, or it ended before its window opened
// (issue #722; Design's ruling of 2026-11-15). One sentence, no code and no log path; the detail
// is in the launch record and `rdx doctor`. Repair is only ever offered, and Quit is always there.

/// The alert's one sentence.
pub const LAUNCH_FAILED: &str = "RDX couldn't open its window.";
/// The alert's button that reinstalls the app the bundled `rdx` pins.
pub const REPAIR: &str = "Repair";
/// The alert's button that ends the app.
pub const QUIT: &str = "Quit";
/// The progress line while a repair runs. Awaiting Design: new wording it has not seen.
pub const REPAIRING: &str = "Repairing RDX…";

#[cfg(test)]
mod tests {

    /// The button that opens the control pane names it as the person's Mac shows it, and stays
    /// a short label where the version is not known.
    #[test]
    fn the_control_settings_button_names_the_pane_the_mac_shows() {
        assert_eq!(
            open_control_settings(ControlPane::Accessibility),
            "Open Accessibility Settings"
        );
        assert_eq!(
            open_control_settings(ControlPane::DeviceControl),
            "Open Device Control and Data Access Settings"
        );
        assert_eq!(
            open_control_settings(ControlPane::Either),
            "Open Accessibility Settings"
        );
    }

    /// Each page lead is one headline sentence without a full stop (Grid's headlines end bare), names this computer as
    /// the platform calls it, keeps the viewer's name as the host reported it, and names no
    /// command.
    #[test]
    fn the_page_leads_are_plain_sentences_naming_this_computer() {
        assert_eq!(
            host_lead_viewing("desk-pc", Platform::Mac),
            "desk-pc is looking at this Mac"
        );
        assert_eq!(
            host_lead_viewing("studio", Platform::Windows),
            "studio is looking at this PC"
        );
        assert_eq!(
            host_lead_viewing(VIEWER_ON_THIS_NETWORK, Platform::Mac),
            "A device on this network is looking at this Mac"
        );
        assert_eq!(
            host_lead_viewing(VIEWER_OVER_TAILSCALE, Platform::Windows),
            "A Tailscale device is looking at this PC"
        );
        assert_eq!(
            host_lead_ready(Platform::Windows),
            "This PC is ready for your devices"
        );
        assert_eq!(
            host_lead_not_hosting(Platform::Mac),
            "This Mac is not hosting"
        );
        for platform in [Platform::Mac, Platform::Windows, Platform::Linux] {
            for lead in [
                host_lead_viewing("a", platform),
                host_lead_ready(platform),
                host_lead_not_hosting(platform),
            ] {
                assert!(!lead.ends_with('.'), "{lead}");
                assert!(!lead.contains("rdx "), "{lead}");
            }
        }
    }

    /// The account's button shows the email's own name and hides where it is held: the
    /// domain's last label alone stays, so the address cannot be read off a screenshot.
    #[test]
    fn a_shown_email_hides_its_domain() {
        assert_eq!(
            masked_email("dana@example.com"),
            "dana@\u{2022}\u{2022}\u{2022}.com"
        );
        assert_eq!(
            masked_email("a.b@mail.example.org"),
            "a.b@\u{2022}\u{2022}\u{2022}.org"
        );
        assert_eq!(
            masked_email("dana@localhost"),
            "dana@\u{2022}\u{2022}\u{2022}"
        );
        assert_eq!(
            masked_email("  dana@example.org "),
            "dana@\u{2022}\u{2022}\u{2022}.org"
        );
        for odd in ["", "no-at-sign", "@example.com"] {
            let shown = masked_email(odd);
            assert!(!shown.contains("example"), "{shown}");
            assert_eq!(shown, ACCOUNT, "{odd:?}");
        }
    }

    /// The list's size counts its devices in the singular for one.
    #[test]
    fn the_device_count_says_one_device() {
        assert_eq!(device_count(0), "0 devices");
        assert_eq!(device_count(1), "1 device");
        assert_eq!(device_count(4), "4 devices");
    }

    /// A pairing code being typed is spoken as a count, in the singular for one, and a code
    /// typed in full says so without a count: nothing of the code itself.
    #[test]
    fn a_typed_code_is_spoken_as_a_count() {
        assert_eq!(code_entry_progress(0, false), "0 characters entered");
        assert_eq!(code_entry_progress(1, false), "1 character entered");
        assert_eq!(code_entry_progress(7, false), "7 characters entered");
        assert_eq!(code_entry_progress(8, true), "Code complete");
    }

    #[test]
    fn a_stale_read_says_when_it_was_read() {
        assert_eq!(
            last_updated(1_000_000_000),
            "Last updated 2001-09-09 01:46 UTC"
        );
    }

    #[test]
    fn the_list_announces_how_many_computers_arrived() {
        assert_eq!(computers_found(0), "0 computers");
        assert_eq!(computers_found(1), "1 computer");
        assert_eq!(computers_found(3), "3 computers");
    }

    /// A long first load says it is still loading and offers Retry, and one that failed says
    /// so. A cached list says it is updating, which is the same sentence the updater already
    /// uses.
    #[test]
    fn a_long_load_says_it_is_still_loading() {
        assert_eq!(STILL_LOADING, "Still loading…");
        assert_eq!(LIST_FAILED, "Couldn't load your computers");
        assert_eq!(RETRY, "Retry");
        assert_eq!(UPDATING, "Updating…");
    }

    /// Words a window shows name the product, RDX, never the command-line tool's command:
    /// a person who never opens a terminal reads them (a hardware run of the
    /// Electron interface, since removed, found "Check Its rdx Version", the rename note's "rdx list and rdx tui" and
    /// the bridge's "run rdx update").
    #[test]
    fn a_rows_menu_the_rename_note_and_the_apps_failures_name_no_command() {
        let offer = update_available("rdx 0.2.0", "rdx 0.1.0 (development 1a2b3c4)");
        let (check_spoken, update_spoken) = (check_rdx_of("Studio"), update_rdx_on("Studio"));
        for sentence in [
            RENAME_NOTE,
            CHECK_THAT_COMPUTER,
            UPDATE_THAT_COMPUTER,
            check_spoken.as_str(),
            update_spoken.as_str(),
            crate::app_bridge::CLI_FAILED,
            crate::app_bridge::UPDATE_CHECK_FAILED,
            crate::app_bridge::UNREADABLE_REQUEST,
            crate::app_bridge::UNREADABLE_NAME,
            SETTING_UNREADABLE,
            SIGNED_IN,
            SIGN_IN_FAILED,
            SIGNED_OUT,
            SIGN_OUT_FAILED,
            DEVICE_SIGN_OUT_FAILED,
            OTHER_DEVICES_SIGNED_OUT,
            OTHER_DEVICES_SIGN_OUT_FAILED,
            PAIRING_RENAMED,
            PAIRING_NAME_CLEARED,
            PAIRING_NOT_RENAMED,
            ATTEMPTS_RESET,
            ATTEMPTS_NOT_RESET,
            QUALITY_RESET_DONE,
            QUALITY_RESET_FAILED,
            RESET_ALL_QUALITY_FAILED,
            WEB_PASSWORD_SET,
            WEB_PASSWORD_LENGTH,
            WEB_PASSWORD_NOT_SET,
            WEB_PASSWORD_CLEARED,
            WEB_PASSWORD_NOT_CLEARED,
            WEB_PASSWORD_ATTEMPTS_RESET,
            WEB_PASSWORD_ATTEMPTS_NOT_RESET,
            REMOTE_CHECK_UP_TO_DATE,
            REMOTE_CHECK_AVAILABLE,
            REMOTE_CHECK_UNCOMPARABLE,
            REMOTE_CHECK_FAILED,
            REMOTE_UPDATE_DONE,
            REMOTE_UPDATE_FAILED,
            ALLOW_FIREWALL_FAILED,
            FIREWALL_PUBLIC_NETWORK_TITLE,
            FIREWALL_PUBLIC_NETWORK_STATE,
            FIREWALL_PAIRING_PUBLIC_NOTE,
            crate::OPEN_WINDOWS_NETWORK_SETTINGS,
            crate::FIREWALL_PUBLIC_NETWORK,
            crate::FIREWALL_PUBLIC_NETWORK_UDP,
            crate::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW,
            crate::PAIRING_CONNECT_TIMED_OUT,
            ACCESS_SNIPPET_FAILED,
            LINK_REVOKE_FAILED_DETAIL,
            offer.as_str(),
        ] {
            let words = sentence.split(|c: char| !c.is_alphanumeric() && c != '-');
            assert!(!words.into_iter().any(|word| word == "rdx"), "{sentence}");
        }
    }

    /// The update offer names the builds by the product's name: the version, and on the
    /// development channel the build's revision too, since its versions alike tell no build
    /// from another.
    #[test]
    fn the_update_offer_names_the_builds_as_rdx() {
        assert_eq!(
            update_available("rdx 0.2.0", "rdx 0.1.0"),
            "RDX 0.2.0 is available. This computer has RDX 0.1.0."
        );
        assert_eq!(
            update_available(
                "rdx 0.1.0 (development 5d6e7f8)",
                "rdx 0.1.0 (development 1a2b3c4)"
            ),
            "RDX 0.1.0 (development 5d6e7f8) is available. This computer has RDX 0.1.0 (development 1a2b3c4)."
        );
    }

    /// The app says where the Web Connect password stands by its own buttons, never by a
    /// command a person would type in a terminal.
    #[test]
    fn the_web_connect_password_lines_name_no_command() {
        for line in [
            WebPasswordLine::NotSet,
            WebPasswordLine::Unreadable,
            WebPasswordLine::Set,
            WebPasswordLine::Paused { minutes: 1 },
            WebPasswordLine::Paused { minutes: 14 },
            WebPasswordLine::TriesUnreadable,
        ] {
            let sentence = line.sentence();
            assert!(!sentence.contains("rdx "), "{sentence}");
        }
        assert!(WebPasswordLine::Paused { minutes: 1 }
            .sentence()
            .contains("about 1 more minute."));
        assert!(WebPasswordLine::TriesUnreadable
            .sentence()
            .contains(RESET_PASSWORD_TRIES));
    }

    /// Who has access is said in the app's words (issue #618): one plain sentence each, with
    /// no command and no file. What is said of whom the host lets in is the hub's to test
    /// (`hub/tests/access.rs`), where it is drawn.
    #[test]
    fn who_has_access_is_said_in_plain_sentences() {
        const RULES: [AccessRule; 6] = [
            AccessRule::NoHost,
            AccessRule::GrantedOnly,
            AccessRule::Nobody,
            AccessRule::Older,
            AccessRule::Unchecked,
            AccessRule::Isolated,
        ];
        let unread = [
            TailscaleUnread::NotFound,
            TailscaleUnread::Refused,
            TailscaleUnread::NoAnswer,
        ];
        let mut sentences = vec![
            ACCESS_NOT_UNDERSTOOD,
            ACCESS_REFUSED_UNREADABLE,
            ACCESS_FAILED,
        ];
        sentences.extend(RULES.map(access_rule_lead));
        sentences.extend(RULES.map(access_none_allowed));
        sentences.extend(RULES.map(access_no_devices));
        sentences.extend(unread.map(access_unread));
        for sentence in sentences {
            assert!(sentence.ends_with('.'), "{sentence}");
            assert!(!sentence.contains("rdx "), "{sentence}");
            assert!(!sentence.contains(".json"), "{sentence}");
        }
        assert_eq!(
            access_refused(300),
            "Tried to connect 5 min ago and was turned away"
        );
    }

    /// What an account adds names each thing an account unlocks, and says hosting needs none.
    /// Agent control is free (owner decision 2026-10-29), so it is not listed as a paid gain.
    #[test]
    fn the_account_gains_name_web_connect_and_guest_links() {
        let titles: Vec<&str> = ACCOUNT_GAINS.iter().map(|(title, _)| *title).collect();
        assert!(titles.contains(&SECTION_WEB_CONNECT));
        assert!(titles.contains(&FEATURE_GUEST_LINKS));
        assert!(titles.contains(&FEATURE_APP_STREAMING));
        assert!(ACCOUNT_GAINS.iter().all(|(_, line)| line.ends_with('.')));
        assert!(!ACCOUNT_GAINS.iter().any(|(title, line)| {
            title.to_lowercase().contains("agent") || line.to_lowercase().contains("agent")
        }));
    }

    use super::*;

    #[test]
    fn a_signed_in_device_says_only_what_the_service_sent() {
        assert_eq!(
            account_device_detail("2 days ago", Some("2 min ago"), Some("203.0.113.9")),
            "Signed in 2 days ago · last active 2 min ago · 203.0.113.9"
        );
        assert_eq!(
            account_device_detail("5 min ago", None, None),
            "Signed in 5 min ago"
        );
    }

    #[test]
    fn every_offered_duration_is_named_plainly() {
        let named: Vec<String> = GUEST_DURATIONS.iter().map(|s| guest_duration(*s)).collect();
        assert_eq!(
            named,
            ["15 minutes", "1 hour", "4 hours", "8 hours", "1 day"]
        );
        assert_eq!(guest_duration(90 * 60), "1 h 30 min");
        assert!(GUEST_DURATIONS.iter().all(|s| *s <= 24 * 60 * 60));
    }

    /// What a link grants follows its switches exactly: the input (the pointer and the keyboard
    /// together), the sound, and microphone (only when input is allowed), each said as allowed or
    /// not, and says no more than every host gives: the link lasts at most its duration (its plan
    /// may end it sooner), sound reaches a guest only from a host that shares it, and microphone
    /// works only when the host permits it.
    #[test]
    fn a_links_grant_says_each_switch_as_it_is_set() {
        assert_eq!(
            guest_grant(60 * 60, false, false, false),
            "Anyone with the link can see this screen for up to 1 hour. They can't use the pointer or the keyboard, and they can't hear this computer."
        );
        assert_eq!(
            guest_grant(15 * 60, true, false, false),
            "Anyone with the link can see this screen for up to 15 minutes. The link lets them use the pointer and the keyboard, and they can't hear this computer."
        );
        assert_eq!(
            guest_grant(24 * 60 * 60, false, true, false),
            "Anyone with the link can see this screen for up to 1 day. They can't use the pointer or the keyboard, and they can hear this computer if it shares its sound with guests."
        );
        assert_eq!(
            guest_grant(4 * 60 * 60, true, true, false),
            "Anyone with the link can see this screen for up to 4 hours. The link lets them use the pointer and the keyboard, and they can hear this computer if it shares its sound with guests."
        );
        assert_eq!(
            guest_grant(4 * 60 * 60, true, false, true),
            "Anyone with the link can see this screen for up to 4 hours. The link lets them use the pointer and the keyboard, and they can't hear this computer. The link lets them use their microphone if this computer allows it."
        );
        assert_eq!(
            guest_grant(60 * 60, false, false, true),
            guest_grant(60 * 60, false, false, false),
            "view-only links never claim microphone access"
        );
    }

    #[test]
    fn usage_reads_in_decimal_units_against_its_cap() {
        let gb = 1_000_000_000;
        assert_eq!(
            guest_usage(12_400_000_000, Some(50 * gb), false),
            "12.4 GB of 50 GB"
        );
        assert_eq!(
            guest_usage(1_230_000_000_000, Some(1000 * gb), true),
            "1.2 TB of 1 TB (fair use)"
        );
        assert_eq!(guest_usage(3_100_000_000, None, false), "3.1 GB used");
        assert_eq!(data_size(0), "0 bytes");
        assert_eq!(data_size(999), "999 bytes");
        assert_eq!(data_size(250_000_000), "250 MB");
        assert_eq!(usage_resets(1_794_297_600), "Resets 10 Nov 2026");
        assert_eq!(usage_resets(1_709_164_800), "Resets 29 Feb 2024");
        assert_eq!(passes_left(1), "1 guest pass left");
        assert_eq!(passes_left(-2), "0 guest passes left");
    }

    #[test]
    fn a_change_tells_its_reason_under_a_failure() {
        assert_eq!(
            change_told(Change::LanOn, true, None),
            "Devices on this network can join"
        );
        assert_eq!(
            change_told(Change::LanOn, true, Some("   ")),
            "Devices on this network can join"
        );
        assert_eq!(
            change_told(
                Change::InstallVirtualMic,
                true,
                Some(crate::mic::HOST_MIC_RESTART_NEEDED),
            ),
            "RDX Microphone installed. Restart this computer to finish setting up RDX Microphone."
        );
        assert_eq!(
            change_told(
                Change::UninstallVirtualMic,
                true,
                Some(crate::mic::HOST_MIC_UNINSTALL_RESTART_NEEDED),
            ),
            "RDX Microphone was removed. Restart this computer to finish removing RDX Microphone."
        );
        assert_eq!(
            change_told(Change::AudioOff, false, Some("Refused.")),
            "Couldn't turn off sound sharing\nRefused."
        );
        assert_eq!(
            change_told(Change::AudioOff, false, None),
            "Couldn't turn off sound sharing"
        );
        assert!(Change::LanOff.is_quick() && Change::ElevatedOn.is_quick());
        assert!(Change::MicOn.is_quick() && Change::MicOff.is_quick());
        assert!(!Change::InstallVirtualMic.is_quick() && !Change::UninstallVirtualMic.is_quick());
        assert!(Change::DirectP2pOn.is_quick() && Change::DirectP2pOff.is_quick());
        for sentence in [
            DIRECT_P2P,
            DIRECT_P2P_NOTE,
            change_words(Change::DirectP2pOn).working,
            change_words(Change::DirectP2pOn).done,
            change_words(Change::DirectP2pOn).failed,
            change_words(Change::DirectP2pOff).working,
            change_words(Change::DirectP2pOff).done,
            change_words(Change::DirectP2pOff).failed,
            change_words(Change::MicOn).working,
            change_words(Change::MicOn).done,
            change_words(Change::MicOn).failed,
            change_words(Change::MicOff).working,
            change_words(Change::MicOff).done,
            change_words(Change::MicOff).failed,
            change_words(Change::InstallVirtualMic).working,
            change_words(Change::InstallVirtualMic).done,
            change_words(Change::InstallVirtualMic).failed,
            change_words(Change::UninstallVirtualMic).working,
            change_words(Change::UninstallVirtualMic).done,
            change_words(Change::UninstallVirtualMic).failed,
            change_note(Change::InstallVirtualMic, Platform::Mac),
            change_note(Change::InstallVirtualMic, Platform::Windows),
            change_note(Change::UninstallVirtualMic, Platform::Mac),
        ] {
            let words = sentence.split(|c: char| !c.is_alphanumeric() && c != '-');
            assert!(!words.into_iter().any(|word| word == "rdx"), "{sentence}");
        }
        assert!(
            DIRECT_P2P_NOTE.contains("also agrees") && DIRECT_P2P_NOTE.contains("IP addresses"),
            "{DIRECT_P2P_NOTE}"
        );
    }

    /// What This Computer's armed blocks say is for someone who never opens a terminal: no
    /// sentence names a command, each question names the device it is about, and forgetting
    /// says which of the two computers can no longer join the other.
    #[test]
    fn this_computers_armed_acts_say_their_device_and_name_no_command() {
        let name = "Studio";
        let sentences = [
            STOP_HOSTING_QUESTION.to_owned(),
            stop_hosting_effect(Platform::Mac).to_owned(),
            stop_hosting_effect(Platform::Windows).to_owned(),
            stop_hosting_effect(Platform::Linux).to_owned(),
            forget_question(name),
            forget_viewer_effect(name),
            forget_host_effect(name),
            reset_quality_question(name),
            RESET_QUALITY_EFFECT.to_owned(),
            update_host_question(name),
            UPDATE_HOST_EFFECT.to_owned(),
            REMOVE_PASSWORD_QUESTION.to_owned(),
            REMOVE_PASSWORD_EFFECT.to_owned(),
            SET_PASSWORD_QUESTION.to_owned(),
            SET_PASSWORD_EFFECT.to_owned(),
            CHANGE_PASSWORD_QUESTION.to_owned(),
            CHANGE_PASSWORD_EFFECT.to_owned(),
        ];
        for sentence in &sentences {
            let words = sentence.split(|c: char| !c.is_alphanumeric() && c != '-');
            assert!(!words.into_iter().any(|word| word == "rdx"), "{sentence}");
        }
        for question in [
            forget_question(name),
            reset_quality_question(name),
            update_host_question(name),
        ] {
            assert!(question.contains(name), "{question}");
        }
        assert!(forget_viewer_effect(name).starts_with("Studio can no longer join this computer"));
        assert!(forget_host_effect(name).starts_with("This computer can no longer join Studio"));
        // A host forgets a device that controls this computer and ends its session
        // (`rdx devices forget`); a host this computer joins has no session to end here.
        assert!(forget_viewer_effect(name).ends_with("If it is connected now, its session ends."));
        assert!(!forget_host_effect(name).contains("session"));
    }

    /// Stopping hosting ends a guest's session on a Mac and a Windows PC, where guest links
    /// run through the host, and does not on Linux, where the guest-link host is a process of
    /// its own (`docs/cli.md`, `rdx host guest`): the Linux words say the guest stays.
    #[test]
    fn stopping_hosting_says_whether_a_guests_session_ends() {
        for platform in [Platform::Mac, Platform::Windows] {
            assert!(stop_hosting_effect(platform).contains("a guest included"));
        }
        let linux = stop_hosting_effect(Platform::Linux);
        assert!(!linux.contains("a guest included"));
        assert!(linux.contains("does not end that session"));
    }

    /// Every armed block's announcement leads with the act and the time it waits, so a screen
    /// reader at speech speed says what to press before the consequence, which comes last
    /// (issue 695). The act is the block's question without its question mark.
    #[test]
    fn an_armed_announcement_leads_with_the_act_and_the_bound() {
        let name = "Example";
        let cases = [
            (
                STOP_HOSTING_QUESTION.to_owned(),
                stop_hosting_effect(Platform::Mac).to_owned(),
                STOP_NOW,
            ),
            (
                RESTART_CONFIRM_TITLE.to_owned(),
                RESTART_CONFIRM_BODY.to_owned(),
                RESTART_NOW,
            ),
            (
                RESET_ALL_QUALITY_TITLE.to_owned(),
                RESET_ALL_QUALITY_BODY.to_owned(),
                RESET_NOW,
            ),
            (
                CREATE_LINK_QUESTION.to_owned(),
                "Anyone with the link can see this screen.".to_owned(),
                CREATE_NOW,
            ),
            (
                TURN_OFF_LINK_QUESTION.to_owned(),
                TURN_OFF_LINK_EFFECT.to_owned(),
                TURN_OFF_NOW,
            ),
            (
                revoke_link_question(name),
                REVOKE_LINK_EFFECT.to_owned(),
                REVOKE_NOW,
            ),
            (
                forget_question(name),
                forget_viewer_effect(name),
                FORGET_NOW,
            ),
            (
                update_host_question(name),
                UPDATE_HOST_EFFECT.to_owned(),
                UPDATE_NOW,
            ),
            (
                reset_quality_question(name),
                RESET_QUALITY_EFFECT.to_owned(),
                RESET_NOW,
            ),
            (
                REMOVE_PASSWORD_QUESTION.to_owned(),
                REMOVE_PASSWORD_EFFECT.to_owned(),
                REMOVE_NOW,
            ),
            (
                SET_PASSWORD_QUESTION.to_owned(),
                SET_PASSWORD_EFFECT.to_owned(),
                SET_PASSWORD,
            ),
            (
                CHANGE_PASSWORD_QUESTION.to_owned(),
                CHANGE_PASSWORD_EFFECT.to_owned(),
                CHANGE_PASSWORD,
            ),
        ];
        for (question, effect, confirm) in cases {
            let said = armed_announcement(&question, &effect, confirm);
            let act = question.strip_suffix('?').expect("a question");
            assert!(said.starts_with(&format!("{act}. {effect}")), "{said}");
            assert!(
                said.ends_with(&format!("Press {confirm} to confirm.")),
                "{said}"
            );
            assert!(!said.contains('?'), "{said}");
        }
        assert_eq!(
            armed_announcement(
                STOP_HOSTING_QUESTION,
                stop_hosting_effect(Platform::Mac),
                STOP_NOW,
            ),
            format!(
                "Stop hosting. {} Press Stop Now to confirm.",
                stop_hosting_effect(Platform::Mac)
            )
        );
    }

    /// Issue 710: an armed block whose window runs out says that its act was not done, in the
    /// act's own words, beside each act's question. A screen reader hears it as the block goes,
    /// so none of it is the arm's machinery: never "arm", "expired", "timed out", "window" or
    /// "confirm".
    #[test]
    fn an_act_whose_window_ran_out_says_it_was_not_done() {
        let name = "Desk";
        let cases = [
            (HOSTING_NOT_STOPPED.to_owned(), "Hosting was not stopped."),
            (
                HOSTING_NOT_RESTARTED.to_owned(),
                "Hosting was not restarted.",
            ),
            (not_forgotten(name), "Desk was not forgotten."),
            (
                quality_not_reset(name),
                "The quality settings for Desk were not reset.",
            ),
            (rdx_not_updated(name), "RDX on Desk was not updated."),
            (
                PASSWORD_NOT_REMOVED.to_owned(),
                "The connection password was not removed.",
            ),
            (
                PASSWORD_NOT_SET.to_owned(),
                "The connection password was not set.",
            ),
            (
                PASSWORD_NOT_CHANGED.to_owned(),
                "The connection password was not changed.",
            ),
            (
                LINK_NOT_CREATED.to_owned(),
                "The guest link was not created.",
            ),
            (
                LINK_NOT_TURNED_OFF.to_owned(),
                "The link was not turned off.",
            ),
            (
                link_not_revoked(Some(name)),
                "The link to Desk was not revoked.",
            ),
            (link_not_revoked(None), "The link was not revoked."),
            (
                RESET_ALL_QUALITY_NOT_DONE.to_owned(),
                "The quality settings were not reset.",
            ),
        ];
        for (said, expected) in cases {
            assert_eq!(said, expected);
            let lower = said.to_lowercase();
            for machinery in ["arm", "expire", "timed out", "window", "confirm"] {
                assert!(!lower.contains(machinery), "{said}");
            }
        }
        assert!(restart_failed(RestartStep::Stop, None, false).starts_with(HOSTING_NOT_RESTARTED));
    }

    /// Restart Hosting's countdown counts seconds, in the singular for
    /// one; a failed restart names its step before the reason, and a start that failed says
    /// that nothing hosts now only where the host's own status said so.
    #[test]
    fn a_restart_counts_seconds_and_names_the_step_that_failed() {
        assert_eq!(restart_countdown(10), "Confirm within 10 seconds");
        assert_eq!(restart_countdown(1), "Confirm within 1 second");
        let stop = restart_failed(RestartStep::Stop, Some("Why."), false);
        assert!(stop.starts_with("Hosting was not restarted.") && stop.ends_with(" Why."));
        let start =
            |is_not_hosting| restart_failed(RestartStep::Start, Some("Why."), is_not_hosting);
        assert!(!start(false).contains(RESTART_NOT_HOSTING_NOW));
        assert!(start(true).ends_with(&format!("Why. {RESTART_NOT_HOSTING_NOW}")));
        assert_eq!(
            restart_failed(RestartStep::NotBack, Some(" "), false),
            restart_failed(RestartStep::NotBack, None, false)
        );
    }
}
