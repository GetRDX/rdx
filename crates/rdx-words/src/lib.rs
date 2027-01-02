//! The sentences that more than one surface says, in one place: `rdx`, `rdx tui`, the viewer
//! core and the app's two shells. A surface that words one of these itself can drift from
//! the others; a surface that takes it from here cannot.
//!
//! The crate has no dependencies and no platform code. A sentence names no device, no
//! address and no key; where one has a name in it, the caller puts the name in.
//!
//! The CLI re-exports its shared sentences from here. Status labels and their short forms
//! share one [`Label`]; route words describe a loaded route without judging access. The
//! app's two shells take their own words from [`app`], and the phone app's RDX screens from
//! [`phone`].

pub mod account;
pub mod agent;
pub mod app;
pub mod app_bridge;
pub mod app_shell;
pub mod audio;
pub mod guest;
pub mod host;
/// What the GPUI interface says that no other surface does.
pub mod interface;
pub mod join;
pub mod mac_settings;
pub mod mic;
pub mod peer;
pub mod phone;
pub mod quality;
pub mod stream;
pub mod update;
pub mod viewing;

/// One thing said two ways: in full, as `rdx` and the app say it, and in the short form the
/// interface's narrow columns take. Both stand in one row so that neither front can word a
/// state alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Label {
    pub full: &'static str,
    pub short: &'static str,
}

/// What the app's card, `rdx join`, `rdx join --listen` and the interface say when a host
/// answered that it offers no Direct session, which is all the RDX app can view: what gives a
/// host Direct sessions. `machine` names the host as
/// `rdx update` takes it, or stands in for its name.
pub fn direct_unavailable(machine: &str) -> String {
    format!(
        "This host does not offer Direct sessions. A host offers them when RDX on it is up to \
         date (rdx update {machine}) and it has an H.264 encoder; a Linux host built from source \
         also needs the linux-direct-session feature."
    )
}

/// What the RDX app's session card (macOS, Windows, Linux, iOS) says when a host answered that
/// it offers no Direct session: GUI-safe, naming no CLI command or Cargo feature.
pub fn direct_unavailable_for_app(machine: Option<&str>) -> String {
    match machine {
        Some(machine) => format!(
            "This host doesn't offer Direct sessions. Update RDX on {machine} to the latest \
             version and make sure it has an H.264 encoder."
        ),
        None => "This host doesn't offer Direct sessions. Update RDX on that computer to the \
                 latest version and make sure it has an H.264 encoder."
            .to_owned(),
    }
}

/// What `rdx join` and `/open` in the interface say to a `--viewer`: every join opens the RDX
/// app, so there is no viewer to choose.
pub const NO_VIEWER_CHOICE: &str = "rdx join has no --viewer option: every join opens the RDX app.";

/// What `rdx join --listen` says when the RDX app it watched on closed: there is nothing left
/// to watch on.
pub const APP_CLOSED_LISTENER_STOPPED: &str = "RDX closed; listener stopped.";

/// What `rdx join` and the interface say when the RDX app they launched ended before it
/// answered the launch, which is how a crash as it starts shows to them.
pub const APP_ENDED_BEFORE_ANSWERING: &str = "RDX quit before it answered this launch. If it \
    crashed, Console lists its report under Crash Reports.";

/// What the app's home window says in the Local group's place when macOS denied it Local
/// Network access.
pub const LOCAL_NETWORK_DENIED: &str = "RDX cannot look for computers on this network. Allow \
    it in System Settings > Privacy & Security > Local Network.";

/// What the app's home window says in the Local group's place when its own check found that
/// macOS has not been answered whether it may use the local network: its question may still
/// be up, or went unanswered, and nothing is found until it is.
pub const LOCAL_NETWORK_UNANSWERED: &str = "RDX cannot look for computers on this network \
    until macOS is told it may. Answer its question, or allow RDX in System Settings > \
    Privacy & Security > Local Network.";

/// The title of the alert the app shows when macOS denied it Local Network access or has not
/// been answered; the alert's text is the Local group's sentence for that state.
pub const LOCAL_NETWORK_ALERT_TITLE: &str = "Local Network access";

/// The one action of that alert: it opens System Settings at the Local Network list and
/// changes nothing.
pub const OPEN_LOCAL_NETWORK_SETTINGS: &str = "Open Local Network Settings";

/// Where that action goes: System Settings > Privacy & Security > Local Network.
pub const LOCAL_NETWORK_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork";

pub const OPEN_WINDOWS_NETWORK_SETTINGS: &str = "Open Network Settings";

pub const WINDOWS_NETWORK_SETTINGS_URL: &str = "ms-settings:network-status";

pub const FIREWALL_PUBLIC_NETWORK: &str = "Windows has this network set to Public, so Windows \
    Defender Firewall blocks local connections. Switch this network to Private in Windows Network \
    Settings.";

pub const FIREWALL_PUBLIC_NETWORK_UDP: &str = "Windows has this network set to Public, so Windows \
    Defender Firewall blocks UDP video traffic for local connections. Switch this network to \
    Private in Windows Network Settings.";

pub const FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW: &str = "Private network firewall rules are in \
    place, but Windows still has this network set to Public. Switch this network to Private in \
    Windows Network Settings.";

/// What an empty Local group says once this network was searched to the end.
pub const NONE_ON_THIS_NETWORK: &str = "None found on this network.";

/// What an empty Tailscale group says while the local Tailscale answers.
pub const NONE_ONLINE: &str = "None online.";

/// What an empty Tailscale group says while every machine online there has an RDX host that
/// did not answer, so that each is listed under Not responding instead.
pub const NONE_ANSWERING: &str = "None answering.";

/// What stands in the Tailscale group's place where the local Tailscale says it is stopped,
/// with the next step. Every platform shows it, so the step names no control of one
/// platform's Tailscale app.
pub const TAILSCALE_NOT_RUNNING: &str = "Tailscale is not running. Start Tailscale and try again.";

/// What stands there where the local Tailscale was asked and gave nothing to list by.
pub const TAILSCALE_UNREAD: &str = "Tailscale could not be read.";

/// What a pairing that the host turned down ends with, for `rdx join`, the interface and
/// the app's pairing sheet. It does not say which of the code's ways to fail it was.
pub const PAIRING_FAILED: &str = "Pairing failed. Check the host code and try again.";

/// What a join or a pairing ends with when the connection to the host failed and nothing
/// more is known of why. Where more is said after the reason, [`CONNECTION_FAILED_REASON`]
/// leads, so that this general next step never comes before the specific ones. `rdx join`
/// says it also of a host that is on but no longer accepts this computer's saved pairing,
/// since the owner's wire has no code of its own for that, so the step mends that too.
pub const CONNECTION_FAILED: &str =
    "The host connection failed. Check that the host is on and reachable, \
    then try again. If it still fails, forget the host and pair again with a new code.";

/// Plain user-facing sentences for unexpected viewer session failures (never raw internal codes).
pub const SESSION_INTERNAL_ERROR: &str =
    "The session ran into an unexpected error. Try connecting again.";
pub const SESSION_SETUP_ERROR: &str =
    "The host and this viewer could not agree on the session setup. Try connecting again.";
pub const SESSION_SECURITY_BINDING_ERROR: &str =
    "The connection could not secure this session. Try connecting again.";

/// The reason of [`CONNECTION_FAILED`] alone, for a join that goes on to say what it found
/// (which of the host's ways in answered, or what is wrong with the local Tailscale).
pub const CONNECTION_FAILED_REASON: &str = "The host connection failed.";

/// What a pairing ends with when the host did not answer in time, for the app's pairing sheet
/// and the phone's (`rdx join` has no code for it). Like the three sentences below it, it is
/// a failed connection in the viewer core, which a phone that scanned an invitation goes on
/// from to the invitation's Tailscale route.
pub const PAIRING_TIMED_OUT: &str =
    "The host did not answer in time. Check that it is on and on this network, then try again.";

pub const PAIRING_CONNECT_TIMED_OUT: &str = "Could not reach the host on this network. Check \
    the host's firewall and network settings (on Windows, make sure the network profile is set \
    to Private), then try again.";

/// What a pairing ends with when the exchange answered that it is busy; it is said where
/// [`PAIRING_TIMED_OUT`] is. That answer comes from this device's own limit on pairing work
/// at once (two exchanges) and from a lock that a failed thread left unusable, which nothing
/// tells apart, so it names neither cause (no other pairing need be under way) nor the host.
pub const PAIRING_BUSY: &str = "Pairing could not start just now. Wait a moment, then try again.";

/// What a pairing from a scanned invitation ends with when the host that answered is not the
/// run of the host that the invitation names (the host started again since it showed the
/// code, or another host answers at that address); it is said where [`PAIRING_TIMED_OUT`]
/// is. The code is not sent to it.
pub const PAIRING_WRONG_HOST: &str =
    "The host that answered is not the one that code is for. Get a new code on the host and pair again.";

/// What a pairing ends with when this device could not set up its side of the secure
/// exchange; it is said where [`PAIRING_TIMED_OUT`] is.
pub const PAIRING_NOT_SECURE: &str = "A secure connection could not be set up. Try pairing again.";

/// What a join or a pairing ends with when the viewer or the saved pairings could not be used.
pub const STORE_UNAVAILABLE: &str = "The viewer or saved pairing store is unavailable.";

pub const AVAILABLE: Label = Label {
    full: "Available",
    short: "available",
};

pub const IN_USE: Label = Label {
    full: "In use",
    short: "in use",
};

pub const NEEDS_PERMISSION: Label = Label {
    full: "Needs permission",
    short: "needs perm",
};

pub const OFFLINE: Label = Label {
    full: "Offline",
    short: "offline",
};

pub const NOT_RESPONDING: Label = Label {
    full: "RDX not responding",
    short: "no reply",
};

pub const NOT_AUTHORIZED: Label = Label {
    full: "Not authorized",
    short: "no access",
};

pub const UNKNOWN: Label = Label {
    full: "Unknown",
    short: "unknown",
};

/// Said wherever RDX has no `tailscale` to ask: by `rdx doctor`, under the list of
/// `rdx list`, by `rdx host access` and in the interface's access card. One rule finds the
/// program for a host and for all of them, so one sentence is true in every place. It
/// speaks of a host that starts now, and not of the host that runs: a Mac's host runs the
/// file that a link in those places led to when it began to listen on Tailscale, and goes
/// on asking that file after the link is gone. A host of any version that starts now finds
/// no program either, since each has looked in those places and in no other.
pub const NO_PROGRAM: &str = "RDX finds no Tailscale program where it looks for one, so it lists and joins no Tailscale devices, and a host that starts now lets nobody in over Tailscale.";

/// Said in its place where a program is installed where RDX looks and is not asked. The
/// host's own line follows, which names the program and what is wrong with it. This one
/// speaks of a host of this version that starts now, and not of the host that runs: a host
/// from before the ownership rule still asks that very program, and by it one from before
/// the access rule lets in every device of its owner, and a host of this version goes on
/// asking the program it found when it began to listen. Only `rdx host access` asks which
/// host runs, and says what is known of it above its table.
pub const REFUSED_PROGRAM: &str = "RDX found a Tailscale program where it looks for one and does not ask it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";

/// Said in their place where the local Tailscale's own endpoint, the socket or pipe its
/// daemon listens on, is there and fails RDX's check. No program was found and refused
/// then: none was looked for, because the command would talk to that same endpoint without
/// checking it. The lookup's own line follows, which says what is wrong with the endpoint
/// and names no path. It speaks of a host of this version that starts now, as the sentence
/// above does and for its reasons: an earlier host asks the command, and a host of this
/// version goes on asking what it found when it began to listen.
pub const REFUSED_ENDPOINT: &str = "RDX found the local Tailscale's own endpoint and does not use it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";

/// Said of this computer's running host where its own report says that its lookup found no
/// Tailscale program to ask: by `rdx doctor`, `rdx host access`, `rdx list` and the
/// interface's access card. It speaks of that host and not of the command that says it, which
/// can judge otherwise: an elevated Windows host never asks a Scoop install that a command
/// without elevation asks. A host says the word only while it does not listen on Tailscale.
pub const HOST_NO_PROGRAM: &str = "This computer's running host finds no Tailscale program where it looks for one, so it lets nobody in over Tailscale.";

/// Said in its place where that host's report says it found one and does not ask it. The
/// host's own line follows, which names the program and what is wrong with it.
pub const HOST_REFUSED_PROGRAM: &str = "This computer's running host finds a Tailscale program where it looks for one and does not ask it, so it lets nobody in over Tailscale:";

/// What a Windows host says once in its own output when it could listen on Tailscale again
/// and does not, because its report may still say that it lets nobody in there: the save
/// that takes that back failed, or had not ended within the time the host waits for it.
pub const HOST_LOOKUP_NOT_TAKEN_BACK: &str = "RDX does not listen on Tailscale yet: its host report may still say that it lets nobody in over Tailscale, and the report has not been saved without that. It tries again at its next attempt to listen.";

/// The Host tab's short words for the same, in its narrowest value column.
pub const HOST_NO_PROGRAM_SHORT: &str = "nobody: host has no Tailscale to ask";

pub const WAS_RDX_HOST: &str = "Was an RDX host";

pub const NOT_ALLOWED: &str = "This device is not authorized to connect to that host. Its owner can authorize it in the Tailscale admin console; rdx host access on that host prints the lines to add.";

pub const OLDER_HOST: &str = "The host running now is an older RDX and admits every device on your Tailscale account until it restarts with this version.";

pub const UNCHECKED_HOST: &str = "This computer's running host could not be checked.";

/// Who a host of this build lets in over Tailscale.
pub const GRANTED_ONLY: &str = "only devices granted RDX access in the Tailscale admin console.";

/// Where access is given. It is said of this version, whatever host runs: an older host
/// lets in more, and still not by any setting.
pub const ONLY_PLACE: &str = "This version of RDX has no setting that lets a device in over Tailscale without the grant: the Tailscale admin console is the only place access is given.";

/// A host without the grant in place refuses the very device that would be used to put it
/// right, so the other ways to the computer are named.
pub const LOCKOUT: &str = "If RDX over Tailscale is your only way to reach this computer, put the grant in place first: without it a host of this version refuses your device, and you then reach this computer only through a saved LAN pairing or at the computer itself.";

/// What is said after the rule, of this version and so whatever is known of the host that
/// runs: where access is given, and what a missing grant means for the owner. The command
/// prints both under the rule, and the interface's card lists them under the devices.
pub const OF_THIS_VERSION: [&str; 2] = [ONLY_PLACE, LOCKOUT];

pub const UNCHECKED_HOST_BANNER: &str =
    "This computer's running host could not be checked. Run rdx host access.";
pub const GRANTED_ONLY_BANNER: &str = "Only devices granted RDX access in the Tailscale admin console can join over Tailscale. Run rdx host access.";

pub fn path_direct() -> String {
    "Connected directly over Tailscale".to_owned()
}

pub fn path_relayed(region: Option<&str>) -> String {
    match region {
        Some(region) => format!("Relayed through Tailscale ({region}): expect higher latency"),
        None => "Relayed through Tailscale: expect higher latency".to_owned(),
    }
}

pub fn path_peer_relay() -> String {
    "Relayed through another of your devices".to_owned()
}

pub fn handshake(seconds: u64) -> String {
    format!("Last handshake: {}", ago(seconds))
}

/// How long ago, in the largest unit that fits.
pub fn ago(seconds: u64) -> String {
    match seconds {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{} min ago", seconds / 60),
        3600..=86_399 => format!("{} h ago", seconds / 3600),
        86_400..=172_799 => "1 day ago".to_owned(),
        _ => format!("{} days ago", seconds / 86_400),
    }
}

/// What a hidden group of the device list says in its place.
pub fn hidden_devices(count: usize) -> String {
    match count {
        0 => "Hidden".to_owned(),
        1 => "1 device hidden".to_owned(),
        count => format!("{count} devices hidden"),
    }
}

pub fn also_local(name: &str) -> String {
    format!("Also reachable on this network as {name}")
}

pub fn also_tailscale(name: &str) -> String {
    format!("Also on Tailscale as {name}")
}

/// The full NoProgram sentences can be cut to their opposite in a narrow interface row.
/// These rows put the fact first and name the command whose card says the rest in full.
pub const TUI_NOT_FOUND_ROW: &str = "No Tailscale program found: /host access says more.";
pub const TUI_NOT_ASKED_ROW: &str = "Tailscale program not asked: /host access says why.";
/// No program was looked for when the local Tailscale's own endpoint was refused.
pub const TUI_ENDPOINT_ROW: &str = "Tailscale endpoint not used: /host access says why.";
/// The Devices tab's row where the running host's report says its lookup found no Tailscale
/// program to ask ([`HOST_NO_PROGRAM`], [`HOST_REFUSED_PROGRAM`]), which `rdx list` says in a
/// warning.
pub const TUI_HOST_NO_PROGRAM_ROW: &str =
    "Running host has no Tailscale to ask: /host access says why.";

pub const TAILSCALE_ACLS_URL: &str = "https://login.tailscale.com/admin/acls";

pub const TAILSCALE_NOT_PERMITTED_HINT: &str = "This device is not permitted to connect over Tailscale. Add the getrdx.io/cap/rdx grant in the Tailscale admin console, or run rdx host access on that host.";

pub const TAILSCALE_REFUSED_HINT: &str = "RDX found a Tailscale installation on this computer and refused to use it for security reasons. Run rdx doctor for details.";

pub const PATH_DIRECT_UDP: &str = "Direct UDP";
pub const PATH_PEER_RELAY_UDP: &str = "Peer Relay UDP";
pub const PATH_DERP_TCP: &str = "DERP TCP";

pub fn path_derp_region(region: Option<&str>) -> String {
    match region {
        Some(region) => format!("{PATH_DERP_TCP} ({region})"),
        None => PATH_DERP_TCP.to_owned(),
    }
}

pub const TAILSCALE_SHIELDS_UP: &str = "Incoming Tailscale connections are blocked by Shields Up.";
pub const TAILSCALE_EXIT_NODE: &str =
    "Tailscale is routing traffic through an exit node, which can add latency or affect direct connections.";
pub const TAILSCALE_ROUTE_ALL: &str =
    "Tailscale is accepting advertised subnet routes, which can affect local network routing.";

pub const DELEGATED_STATUS_ON: &str = "Delegated Tailscale access is saved as on. Tagged or cross-user peers with a getrdx.io/cap/rdx grant setting \"delegated\": true may connect.";
pub const DELEGATED_STATUS_OFF: &str = "Delegated Tailscale access is saved as off. Only your own untagged Tailscale devices with a getrdx.io/cap/rdx grant may connect.";
pub const DELEGATED_STATUS_UNREADABLE: &str =
    "The saved delegated Tailscale access setting cannot be read, which a host takes for off.";
pub const DELEGATED_SAVED_ON: &str = "Saved: this host allows delegated Tailscale access for tagged or cross-user peers whose getrdx.io/cap/rdx grant sets \"delegated\": true.";
pub const DELEGATED_SAVED_OFF: &str = "Saved: this host allows only your own untagged Tailscale devices with a getrdx.io/cap/rdx grant.";
pub const DELEGATED_SCOPE: &str = "Tailscale policy still controls access: every peer must hold an explicit getrdx.io/cap/rdx grant in the Tailscale admin console.";
pub const DELEGATED_ISOLATED: &str = "Delegated Tailscale access is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";
pub const DELEGATED_ISOLATED_VIEW: &str =
    "Delegated Tailscale access is not read while RDX_STATE_DIR is set.";
pub const DELEGATED_SAVE_FAILED: &str = "Could not save the delegated Tailscale access setting.";

#[cfg(test)]
mod tests {
    use super::*;

    /// `rdx join` ends with these words also where the host turned this computer's saved
    /// pairing down, since the owner's wire has no code of its own for that. So the next step
    /// after the reason has to mend that as well as a host that is off or out of reach.
    #[test]
    fn a_failed_connection_says_how_to_mend_a_pairing_the_host_no_longer_accepts() {
        let next_step = CONNECTION_FAILED
            .strip_prefix(CONNECTION_FAILED_REASON)
            .expect("the reason leads");
        assert!(next_step.contains("on and reachable"), "{next_step}");
        assert!(next_step.contains("forget the host"), "{next_step}");
        assert!(
            next_step.contains("pair again with a new code"),
            "{next_step}"
        );
    }
}
