mod code_entry;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod device_table;
mod host_args;
mod join_args;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod join_terminal;
#[cfg(target_os = "windows")]
#[path = "join_terminal_windows.rs"]
mod join_terminal;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod list_live;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod listener;
mod mcp_cmd;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod stream_picker;
mod tailscale_policy_cmd;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod tui;

// Operational modules live in `rdx-ops`; imported here at the crate root so CLI, TUI, and MCP
// call them directly without duplicating operational logic.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use rdx_ops::component;
#[cfg(target_os = "windows")]
use rdx_ops::doctor_components;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use rdx_ops::host_invitation;
use rdx_ops::list_text::{write_device_list_rows, write_device_table};
#[cfg(any(
    feature = "agent-mcp",
    target_os = "macos",
    target_os = "linux",
    target_os = "windows"
))]
use rdx_ops::local_settings;
#[cfg(test)]
use rdx_ops::state_file;
#[cfg(target_os = "windows")]
use rdx_ops::windows_startup;
use rdx_ops::{
    auth_cmd, device_groups_cmd, devices, discovery, host_audio, host_guest, host_lan, host_media,
    host_mic, host_p2p, host_web, host_web_password, launcher_owner, list_text, local_facts,
    owner_table, pairing_limit, pairing_names, quality_cmd, stream_args, tracked_devices, update,
    version_line, viewer_settings_cmd, OUTPUT_ERROR, SOURCE_REVISION,
};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use rdx_ops::{
    doctor_host, earlier_host, host_access, host_banner, host_qr, installed_viewer, launch_report,
    local_network, own_host, owner_client, refusal, share_name, this_computer,
};
#[cfg(target_os = "macos")]
use rdx_ops::{host_permissions, installed, installed_host};
#[cfg(target_os = "linux")]
use rdx_ops::{linux_host, linux_startup};
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
use rdx_ops::{windows_firewall, windows_host, windows_host_install};

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl installed_viewer::JoinFront for join_terminal::Terminal {
    fn check(&mut self) -> io::Result<()> {
        join_terminal::Terminal::check(self)
    }

    fn begin_code(&mut self) -> io::Result<()> {
        join_terminal::Terminal::begin_code(self)
    }

    fn poll_code(&mut self) -> io::Result<Option<rdx_control::client_owner::wire::PairingCode>> {
        join_terminal::Terminal::poll_code(self)
    }

    fn end_code(&mut self) {
        join_terminal::Terminal::end_code(self)
    }

    /// A terminal says nothing of the launch: `rdx join` prints what it always printed.
    fn launching(&mut self) -> io::Result<()> {
        Ok(())
    }
}

use discovery::Availability;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    env,
    io::{self, Write},
    process::ExitCode,
};

macro_rules! help_header {
    () => {
        "RDX {version}\nRemote desktop, from your terminal.\n\nUsage: rdx <command>\n"
    };
}
// Some Windows builds leave this section out.
#[cfg_attr(target_os = "windows", allow(unused_macros))]
macro_rules! help_connect {
    () => {
        "\nConnect to another computer:\n  join <target>     Open the RDX app for a Tailscale name, the LAN address rdx host shows, or a saved host's id from devices\n  join --display <n>  Start on the host's display n of 1 to 16, 1 being its main display\n  join --listen     Wait for newly available Tailscale and LAN hosts\n"
    };
}
macro_rules! help_devices {
    () => {
        "  list [--json]     List your Tailscale devices and paired LAN hosts (same as --list)\n  list --tracked    List only the tracked Tailscale machines, with paired LAN hosts (also with --json)\n  devices [--json]  List saved LAN pairings on this computer\n  devices forget <id>  Stop a paired LAN device from connecting\n  devices name <id> <name>  Name a saved pairing on this computer (--clear removes the name)\n  devices groups [show|hide <group>]  Show or choose the groups the device list of rdx tui and the RDX app shows\n"
    };
}
// Only builds that join a LAN host report a name: a Windows build without the app catalog
// joins nothing.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    )),
    allow(unused_macros)
)]
macro_rules! help_share_name {
    () => {
        "  devices share-name [on|off]  Show or set whether the LAN hosts this computer joins are told its name\n"
    };
}
// Where a build joins from a computer that can have the RDX app: its saved settings.
#[cfg_attr(
    not(any(
        target_os = "macos",
        all(target_os = "windows", feature = "windows-app-catalog")
    )),
    allow(unused_macros)
)]
macro_rules! help_viewer_settings {
    () => {
        "  viewer            Show the RDX app's saved settings for its next session\n  viewer swap on|off  Save whether Control and Command trade places in the RDX app's sessions\n  viewer inside-tailscale on|off  Save whether the RDX app keeps the media of Tailscale sessions inside Tailscale\n  viewer bitrate-ceiling local|remote|cellular <2-1000>|host|default  Save the bitrate ceiling, in Mbps, the RDX app's sessions on that network ask hosts for\n  viewer frame-rate max|30|60|120|144|240  Save the most frames a second the RDX app's sessions ask hosts for\n  viewer codec auto|av1|hevc|hevc444|h264  Save the codec the RDX app's sessions ask hosts for; only codecs this computer decodes in hardware\n  viewer system-shortcuts on|off  Save whether the system's own shortcuts go to the remote computer while a session is fullscreen\n  viewer cursor local|remote  Save who draws the cursor in the RDX app's sessions\n  viewer statistics on|off  Save whether the RDX app's sessions open with the statistics panel showing\n  viewer shortcut-keys standard|control-alt|control-shift|alt-shift  Save the modifiers of the session's own shortcuts\n  viewer session-window window|fullscreen  Save how a new desktop session opens\n  viewer audio-delay lowest|balanced|smoothest  Save how much sound a session holds back before it plays\n  viewer reconnect-for 30s|2m|10m|until-closed  Save how long a dropped session keeps trying to come back\n  viewer clipboard on|off  Save whether the RDX app's sessions keep both computers' clipboards in step\n  quality           Show the quality settings the RDX app remembers for each device (--json for scripts)\n  quality default auto|manual [--priority 0-4]  Save the mode and priority a device with no remembered settings starts with\n  quality reset <device>|--all  Forget one device's remembered quality settings, or every device's\n"
    };
}
macro_rules! help_tui {
    () => {
        "\nInteractive:\n  tui               Open the terminal interface for devices, pairings, hosting and diagnostics\n"
    };
}
macro_rules! help_other {
    () => {
        "\nYour RDX account (app streaming and the agent server come with Standard and Unlimited):\n  auth login [--email <address>]  Sign in with the code RDX emails you\n  auth status       Show who is signed in here, and the plan\n  auth devices      Show the computers and browsers signed in to your RDX account\n  auth revoke <id>  Sign out one of them; --others signs out all but this computer\n  auth logout       Sign this computer out of your RDX account\n\nTailscale policy:\n  tailscale policy check|diff|apply [--yes]  Check, preview, or apply getrdx.io/cap/rdx policy grants via Tailscale API v2\n\nOther:\n  doctor [--json] [--ping <device>]  Inspect local capabilities and optionally ping a Tailscale device\n  update            Install the newest rdx of this build's channel in place of this one\n  update --check    Only say whether there is a newer rdx\n  update --repair   Reinstall the RDX app this rdx uses, when its window does not open\n  update <machine>  Ask another computer's host to update itself (a saved host's id, a LAN address or a Tailscale name, as join takes)\n  update <machine> --check  Say which build that host runs and whether it is out of date\n  -h, --help        Show help\n  -V, --version     Show version\n"
    };
}
// Linux and some Windows builds leave this section out.
#[cfg_attr(not(target_os = "macos"), allow(unused_macros))]
macro_rules! help_share {
    ($computer:literal) => {
        concat!(
            "\nShare this ",
            $computer,
            ":\n",
            "  host              Host in this terminal until Ctrl+C (same as host up)\n",
            "  host --detach     Host in the background until you sign out or restart\n",
            "  host --daemon     Host now and again at every sign-in, so it survives restarts\n",
            "  host down         Stop hosting; a daemon starts again at the next sign-in\n",
            "  host --daemon-remove  Stop hosting and stop starting at sign-in\n",
        )
    };
}
// A Windows build that cannot host leaves these out, with the rest of hosting.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
macro_rules! help_access {
    () => {
        "  host access       Show who may connect over Tailscale\n  host access snippet <device>  Print the lines that grant a device in the Tailscale admin console\n  host access --wait <device>   Print them for one device, then wait until the running host lets it in\n  host access delegated [on|off|status]  Show or set whether this host accepts delegated Tailscale grants\n"
    };
}

// A Windows build that cannot host leaves this out, with the rest of hosting.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
macro_rules! help_own_status {
    () => {
        "  host status       Show whether this computer's host runs, how it was started and whether a viewer is connected\n"
    };
}

// It needs neither a host nor an app catalog, so a Windows build names it whatever it can host
// or join.
macro_rules! help_status_target {
    () => {
        "  host status <target>  Read a host's authenticated status without starting capture\n"
    };
}

// The census starts nothing, so every build names it, including one that cannot host.
macro_rules! help_host_list {
    () => {
        "  host list --all [--json] [--redact]  List every RDX host process, daemon registration, and who holds port 49379\n"
    };
}

// A Windows build that cannot host leaves these out with the rest of hosting.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
macro_rules! help_lan {
    () => {
        "  host lan          Show LAN hosting, saved and in the running host\n  host lan on|off   Turn LAN hosting on or off; a running host follows without a restart\n  host lan reset-attempts  Give the host back its 100 pairing attempts a day\n  host up --no-lan  Host on Tailscale only; kept for later starts until host up --lan\n"
    };
}

// Every platform shares its screen through a guest link, behind the account's plan. A Windows
// build that cannot host leaves it out with the rest of hosting, since a guest link is served by
// the running host.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
macro_rules! help_guest {
    () => {
        concat!(
            "  host guest        Mint a guest link and share this screen\n    ",
            rdx_words::guest_bandwidth_help!(),
            "\n  host guest list   Show your guest links and their status\n  host guest revoke <id>  Revoke a guest link, so it stops working within a few seconds\n"
        )
    };
}

// A Windows build that cannot host leaves these out with the rest of hosting.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
macro_rules! help_media {
    () => {
        "  host media        Show whether media stays inside Tailscale, saved and in the running host\n  host media inside-tailscale on|off  Keep the media of Tailscale sessions inside Tailscale, or let it use LAN addresses; it changes nobody's access\n"
    };
}

// A Windows build that cannot host leaves these out with the rest of hosting.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
macro_rules! help_audio {
    () => {
        "  host audio        Show whether this computer shares its sound, saved and in the running host\n  host audio on|off  Share this computer's sound with viewers, or not; a running host follows within about two seconds\n  host up --no-audio  Host without sharing sound; kept for later starts until host up --audio\n  host web          Show whether this computer can be opened from your RDX account in a browser (RDX Hosted)\n  host web on|off   Let your RDX account's page open this computer in a browser, or not; on unless saved\n"
    };
}

// Host microphone forwarding is macOS and Linux only for now.
#[cfg(any(target_os = "macos", target_os = "linux"))]
macro_rules! help_mic {
    () => {
        "  host mic [status]  Show whether viewer microphones are allowed and virtual microphone driver readiness\n  host mic on|off   Allow connected viewers to forward microphone audio, or not; a running host follows within about two seconds\n  host mic install|uninstall  Install or remove this channel's virtual microphone driver\n  host up --no-mic  Host with viewer microphone forwarding off; kept for later starts until host up --mic\n"
    };
}

// A Windows build that cannot host leaves this out with the rest of hosting.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(unused_macros)
)]
#[cfg(any(target_os = "macos", target_os = "windows"))]
macro_rules! help_p2p {
    () => {
        rdx_words::host_p2p_help!()
    };
}

#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-app-catalog")),
    allow(unused_macros)
)]
#[cfg(any(target_os = "macos", target_os = "windows"))]
macro_rules! help_stream {
    () => {
        "  stream <target> [app]  Show one app's window of a host in the RDX app; with no app, pick one from the host's list\n"
    };
}

#[cfg(target_os = "macos")]
const HELP: &str = concat!(
    help_header!(),
    help_share!("Mac"),
    help_access!(),
    help_lan!(),
    help_media!(),
    help_audio!(),
    help_mic!(),
    help_p2p!(),
    help_guest!(),
    "  host up --qr      Also print the pairing invitation as a QR code\n",
    "  host reset        Recover from an interrupted startup removal\n",
    "  host permissions  Show RDX Host's permission window, where macOS asks for Screen Recording and Accessibility (Device Control and Data Access on macOS 27)\n",
    help_own_status!(),
    help_status_target!(),
    help_host_list!(),
    help_connect!(),
    help_stream!(),
    help_devices!(),
    help_share_name!(),
    help_viewer_settings!(),
    help_tui!(),
    help_other!(),
    "\nHosting runs in your signed-in desktop session, because macOS allows screen capture only there; nothing hosts before someone signs in. Your own Tailscale devices connect without a code once they are granted RDX access in the Tailscale admin console, which is the only place that access is given. A computer on your network pairs once, with the code rdx host shows.\n",
);
#[cfg(target_os = "linux")]
const HELP: &str = concat!(
    help_header!(),
    "\nShare this computer:\n",
    "  host              Host in this terminal until Ctrl+C (same as host up)\n",
    "  host --detach     Host in the background until you sign out or restart\n",
    "  host --daemon     Start hosting and enable startup at user sign-in\n",
    "  host down         Stop the current host\n",
    "  host --daemon-remove  Stop hosting and remove startup registration\n",
    help_access!(),
    help_lan!(),
    help_media!(),
    help_audio!(),
    help_mic!(),
    help_guest!(),
    help_own_status!(),
    help_status_target!(),
    help_host_list!(),
    help_connect!(),
    help_devices!(),
    help_share_name!(),
    // Whether this build has the app is a run-time question on Linux, so the settings section
    // is added by write_help where `component::has_app` says it is had.
    "{viewer_settings}",
    help_tui!(),
    help_other!(),
    "\nPlanned, not implemented:\n  host --daemon --unattended  Privileged unattended hosting\n",
    "\nLinux hosting requires a verified host component and a GNOME X11 or Wayland session for background hosting and sign-in startup; on Wayland, a wlroots compositor (labwc, sway).\nLinux joining requires the RDX app (a development build with its pin, GTK 4 and a video decoder) and a working graphical session, for listening as well.\nLinux LAN discovery requires an existing Avahi service on the system bus.\nLinux LAN pairing storage requires writable Btrfs, XFS, or a mount reported as ext4.\n",
);
// The build without either catalog leaves this section out.
#[cfg(target_os = "windows")]
#[allow(unused_macros)]
macro_rules! windows_note {
    () => {
        "\nHosting needs a signed-in desktop session, not SSH. Viewers on your other devices get video, keyboard, mouse, and clipboard; host audio shows whether the running host also shares this PC's sound. A computer on your network pairs once, with the code rdx host shows. LAN discovery uses the built-in Windows DNS-SD service.\n"
    };
}
#[cfg(all(
    target_os = "windows",
    feature = "windows-app-catalog",
    feature = "windows-host-catalog"
))]
const HELP: &str = concat!(
    help_header!(),
    help_share!("PC"),
    help_access!(),
    help_lan!(),
    help_media!(),
    help_audio!(),
    help_p2p!(),
    help_guest!(),
    help_own_status!(),
    help_status_target!(),
    help_host_list!(),
    "  host --daemon --elevated  Run sign-in hosting with administrator rights, so viewers also control windows that run as administrator (asks for administrator approval; --no-elevated undoes it)\n",
    "  host allow-firewall  Allow inbound RDX connections in Windows Defender Firewall (asks for administrator approval)\n",
    help_connect!(),
    help_stream!(),
    help_devices!(),
    help_share_name!(),
    help_viewer_settings!(),
    help_tui!(),
    help_other!(),
    windows_note!(),
);
#[cfg(all(
    target_os = "windows",
    not(feature = "windows-app-catalog"),
    feature = "windows-host-catalog"
))]
const HELP: &str = concat!(
    help_header!(),
    help_share!("PC"),
    help_access!(),
    help_lan!(),
    help_media!(),
    help_audio!(),
    help_p2p!(),
    help_guest!(),
    help_own_status!(),
    help_status_target!(),
    help_host_list!(),
    "  host --daemon --elevated  Run sign-in hosting with administrator rights, so viewers also control windows that run as administrator (asks for administrator approval; --no-elevated undoes it)\n",
    "  host allow-firewall  Allow inbound RDX connections in Windows Defender Firewall (asks for administrator approval)\n",
    "\nOther computers:\n",
    help_devices!(),
    help_tui!(),
    help_other!(),
    windows_note!(),
    "Joining is unavailable because no trusted app catalog was compiled.\n",
);
#[cfg(all(
    target_os = "windows",
    feature = "windows-app-catalog",
    not(feature = "windows-host-catalog")
))]
const HELP: &str = concat!(
    help_header!(),
    "\nStop hosting on this PC:\n  host down         Stop the current host\n  host --daemon-remove  Stop hosting and stop starting at sign-in\n",
    help_connect!(),
    help_stream!(),
    help_status_target!(),
    help_host_list!(),
    help_devices!(),
    help_share_name!(),
    help_viewer_settings!(),
    help_tui!(),
    help_other!(),
    windows_note!(),
    "Starting Windows hosting is unavailable because no trusted host catalog was compiled.\n",
);
#[cfg(all(
    target_os = "windows",
    not(feature = "windows-app-catalog"),
    not(feature = "windows-host-catalog")
))]
const HELP: &str = concat!(
    help_header!(),
    "\nStop hosting on this PC:\n  host down         Stop the current host\n  host --daemon-remove  Stop hosting and stop starting at sign-in\n",
    "\nOther computers:\n",
    help_status_target!(),
    help_host_list!(),
    help_devices!(),
    help_tui!(),
    help_other!(),
    "\nStarting Windows hosting and joining are unavailable because no trusted component catalogs were compiled.\n",
);
const NOT_IMPLEMENTED: &str = "not_implemented: Privileged unattended hosting is not yet implemented. No startup changes were made.";

#[derive(Debug, PartialEq)]
enum Action {
    /// `rdx` with no arguments: a few lines on how to start.
    Summary,
    Help,
    Version,
    Doctor {
        json: bool,
        ping: Option<String>,
    },
    TailscalePolicy(Vec<String>),
    List {
        json: bool,
        /// Only the tracked Tailscale machines, when any is tracked.
        tracked: bool,
    },
    HostUp,
    /// Hosts independently of this terminal until sign-out, without sign-in startup.
    HostDetach,
    /// The terminal-less owner that `host --detach` starts on Windows. Not in help.
    #[cfg(target_os = "windows")]
    HostDetachedOwner,
    HostDown,
    HostAllowFirewall,
    /// `host access …`: who this computer's host lets in over Tailscale.
    HostAccess(host_access::Command),
    /// `host lan`: shows where LAN hosting stands. `host lan on|off`: saves the LAN hosting
    /// choice. A running host that follows the setting applies it at once.
    HostLan(host_lan::Command),
    /// `host guest`: mints one guest link and shares this screen through its splice.
    HostGuest(host_guest::Command),
    /// `host guest list` and `host guest revoke`: the guest links of the signed-in account.
    HostGuestLinks(host_guest::LinksCommand),
    /// `host media`: shows whether the media of sessions admitted over Tailscale stays
    /// inside Tailscale. `host media inside-tailscale on|off`: saves that choice.
    HostMedia(host_media::Command),
    /// `host audio`: shows whether this computer's host shares its sound. `host audio
    /// on|off`: saves that choice.
    HostAudio(host_audio::Command),
    /// `host mic`: shows saved microphone policy, running host state, and virtual microphone
    /// readiness; `on|off` saves policy; `install|uninstall` manages the virtual mic driver.
    HostMic(host_mic::Command),
    /// `host web`: shows whether this computer can be opened from its RDX account in a
    /// browser (RDX Hosted). `host web on|off`: saves that choice.
    HostWeb(host_web::Command),
    /// `host web password [--stdin]`, `host web password clear` and `host web password
    /// reset-attempts`: the connection password for opening this computer from the web.
    HostWebPassword(host_web_password::Command),
    /// `host p2p`: shows whether this computer allows direct peer-to-peer upgrades for Web
    /// Connect and guest links. `host p2p on|off`: saves that choice.
    HostP2p(host_p2p::Command),
    /// `viewer`: shows the RDX app's saved settings. `viewer swap on|off`, `viewer
    /// inside-tailscale on|off`, `viewer bitrate-ceiling local|remote|cellular <Mbps>|host|default`, `viewer frame-rate
    /// max|<fps>`, `viewer codec auto|av1|hevc|hevc444|h264` and the other settings
    /// (`viewer_settings_cmd::Command`) save one of them for the app's next session.
    Viewer(viewer_settings_cmd::Command),
    /// `quality`: shows the quality settings the RDX app remembers for each device.
    /// `quality default …` saves the default, `quality reset …` forgets devices' settings.
    Quality(quality_cmd::Command),
    /// `mcp`: serves an agent over MCP on standard input and output (builds with the
    /// `agent-mcp` feature). `mcp --headed` drives a window the RDX app has open.
    Mcp {
        headed: bool,
    },
    /// `mcp on|off|status`: saves or shows agent control, the owner's switch for `mcp`.
    McpControl(mcp_cmd::Control),
    /// `rdx auth login|status|devices|revoke|logout`.
    Auth(auth_cmd::Command),
    /// `update`: installs the newest `rdx` of this build's channel. `update --check` only
    /// says whether there is one.
    Update(update::Command),
    /// `host --daemon` (alias `--install`): host now and at every sign-in.
    HostInstall,
    /// `host --daemon --elevated` (true) or `--no-elevated` (false): the same, with sign-in
    /// startup registered to run with administrator rights or without them. Windows only.
    HostInstallElevated(bool),
    /// `host --daemon-remove` (alias `down --uninstall`).
    HostUninstall,
    #[cfg(target_os = "macos")]
    HostReset,
    /// `host permissions`: the running host shows its own permission setup window.
    #[cfg(target_os = "macos")]
    HostPermissions,
    Join {
        target: String,
        display: Option<u8>,
    },
    /// `stream <target> [app]`: one application's window, in the RDX app.
    Stream {
        target: String,
        app: Option<String>,
    },
    Listen,
    HostStatus {
        target: String,
    },
    /// `host status` alone: this computer's own host.
    HostOwnStatus,
    HostList {
        json: bool,
        redact: bool,
    },
    Planned,
    /// The full-screen terminal interface (macOS and Windows).
    Tui,
    Devices(devices::Command),
    /// Saves the LAN hosting choice, then runs the host start it wraps.
    LanHosting {
        enabled: bool,
        then: Box<Action>,
    },
    /// Saves the choice to keep media inside Tailscale, then runs the host start it wraps,
    /// which is the start itself or the one that saves the LAN hosting choice first.
    MediaInsideTailscale {
        enabled: bool,
        then: Box<Action>,
    },
    /// Saves the choice to share this computer's sound, then runs the host start it wraps,
    /// which is the start itself or one that saves the other settings first.
    SoundSharing {
        enabled: bool,
        then: Box<Action>,
    },
    /// Saves the choice to allow viewer microphone forwarding, then runs the host start it wraps.
    MicForwarding {
        enabled: bool,
        then: Box<Action>,
    },
    /// Also prints pairing invitations as QR codes, then runs the host start it wraps.
    WithQr(Box<Action>),
}

fn host_action(host: host_args::Host) -> Action {
    use host_args::{Host, Start};
    match host {
        Host::Unattended => Action::Planned,
        Host::Down { remove_daemon } => {
            if remove_daemon {
                Action::HostUninstall
            } else {
                Action::HostDown
            }
        }
        Host::Start {
            start,
            lan,
            media_inside_tailscale,
            audio,
            mic,
            qr,
            elevated,
        } => {
            let mut action = match (start, elevated) {
                (Start::Foreground, _) => Action::HostUp,
                (Start::Detach, _) => Action::HostDetach,
                (Start::Daemon, None) => Action::HostInstall,
                (Start::Daemon, Some(elevated)) => Action::HostInstallElevated(elevated),
            };
            if qr {
                action = Action::WithQr(Box::new(action));
            }
            if let Some(enabled) = lan {
                let then = Box::new(action);
                action = Action::LanHosting { enabled, then };
            }
            // Each wrapper goes outside the one before, so that a start with only the LAN
            // flags is the action it always was for everything that looks at it.
            if let Some(enabled) = media_inside_tailscale {
                action = Action::MediaInsideTailscale {
                    enabled,
                    then: Box::new(action),
                };
            }
            if let Some(enabled) = audio {
                action = Action::SoundSharing {
                    enabled,
                    then: Box::new(action),
                };
            }
            match mic {
                Some(enabled) => Action::MicForwarding {
                    enabled,
                    then: Box::new(action),
                },
                None => action,
            }
        }
    }
}

/// Whether `action` is a start of a host apart from this terminal that this build makes, and
/// so saves this CLI as the one that host hands the updates a peer asks it for to
/// (`update::note_cli`). A start under a flag that saves a setting is looked at where it is
/// run, after the flag, so a start that a flag or this build turns away saves nothing. A host
/// a terminal holds is not updated that way, since the update would end it for good.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn notes_cli(action: &Action) -> bool {
    matches!(
        action,
        Action::HostDetach | Action::HostInstall | Action::HostInstallElevated(_)
    ) && is_start_available(action)
}

/// Whether `action` starts this computer's host, where this build starts one, or stops it,
/// and so is refused while a host of an earlier build runs (`earlier_host`, transitional).
/// The start under the flags that save a setting is the one that counts, and it is looked at
/// before any of them saves anything.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn starts_or_stops_own_host(action: &Action) -> bool {
    match action {
        Action::LanHosting { then, .. }
        | Action::MediaInsideTailscale { then, .. }
        | Action::SoundSharing { then, .. }
        | Action::MicForwarding { then, .. }
        | Action::WithQr(then) => starts_or_stops_own_host(then),
        Action::HostUp
        | Action::HostDetach
        | Action::HostInstall
        | Action::HostInstallElevated(_) => is_start_available(action),
        Action::HostDown | Action::HostUninstall => true,
        _ => false,
    }
}

/// Only commands that end with their terminal keep the launcher's liveness channel.
/// A detached or daemon host must outlive the launcher.
fn keeps_launcher(action: &Action) -> bool {
    match action {
        Action::HostUp
        | Action::Listen
        | Action::Join { .. }
        | Action::Stream { .. }
        | Action::Tui => true,
        Action::LanHosting { then, .. }
        | Action::MediaInsideTailscale { then, .. }
        | Action::SoundSharing { then, .. }
        | Action::MicForwarding { then, .. }
        | Action::WithQr(then) => keeps_launcher(then),
        _ => false,
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_foreground_test {
    use rdx_control::{Bootstrap, StopOutcome, WindowsHostClient, WindowsOwnerLease};
    use rdx_session::{PublicAddress, PublicTarget, Session, PUBLIC_PORT};
    use rdx_windows_lifetime::{JobChild, LaunchMode};
    use std::{
        ffi::OsString,
        net::SocketAddr,
        path::PathBuf,
        time::{Duration, Instant},
    };

    #[test]
    #[ignore = "requires the explicitly built Windows control-only host binary"]
    fn exact_job_owned_host_lifecycle() {
        let host = PathBuf::from(std::env::var_os("RDX_WINDOWS_CONTROL_HOST_EXE").unwrap());
        assert!(host.is_absolute());
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let args = [
            OsString::from("experimental-windows-control"),
            OsString::from(&bootstrap.path),
            OsString::from(&proof),
        ];
        let child = JobChild::spawn(&host, &args, LaunchMode::ConsoleAttached).unwrap();
        let stream = bootstrap
            .accept_child(&child, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        assert_eq!(owner.snapshot().desktop, "not_attempted");
        assert_eq!(
            owner.renew(Duration::from_secs(5)).unwrap().desktop,
            "not_attempted"
        );
        let mut down = WindowsHostClient::connect().unwrap();
        let observed = down.inspect(Duration::from_secs(5)).unwrap();
        assert_eq!(observed.instance, *owner.instance());
        assert_eq!(observed.process_id, child.process_id());
        assert!(matches!(
            down.stop(&observed.instance, Duration::from_secs(15))
                .unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert_eq!(child.wait_timeout(Duration::from_secs(1)).unwrap(), Some(0));
    }

    #[test]
    #[ignore = "requires the explicitly built Windows owned-session host and interactive Tailscale user session"]
    fn exact_job_owned_video_listener_without_peer() {
        let host = PathBuf::from(std::env::var_os("RDX_WINDOWS_OWNED_HOST_EXE").unwrap());
        assert!(host.is_absolute());
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let args = [
            OsString::from("experimental-windows-owned"),
            OsString::from(&bootstrap.path),
            OsString::from(&proof),
            OsString::from("--port"),
            OsString::from("0"),
        ];
        let child = JobChild::spawn(&host, &args, LaunchMode::ConsoleAttached).unwrap();
        let stream = bootstrap
            .accept_child(&child, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut listening = false;
        for _ in 0..8 {
            let snapshot = owner.renew(Duration::from_secs(5)).unwrap();
            assert_eq!(snapshot.desktop, "not_attempted");
            assert_eq!(snapshot.accessibility, "not_granted");
            listening |= snapshot.listener == "listening";
            std::thread::sleep(Duration::from_secs(1));
        }
        assert!(listening, "owned host did not bind its Tailscale listener");
        let mut down = WindowsHostClient::connect().unwrap();
        let observed = down.inspect(Duration::from_secs(5)).unwrap();
        assert_eq!(observed.instance, *owner.instance());
        assert_eq!(observed.process_id, child.process_id());
        assert_eq!(observed.snapshot.listener, "listening");

        let duplicate_bootstrap = Bootstrap::new().unwrap();
        let duplicate_args = [
            OsString::from("experimental-windows-owned"),
            OsString::from(&duplicate_bootstrap.path),
            OsString::from(&duplicate_bootstrap.nonce),
            OsString::from("--port"),
            OsString::from("0"),
        ];
        let duplicate =
            JobChild::spawn(&host, &duplicate_args, LaunchMode::ConsoleAttached).unwrap();
        let _ = duplicate_bootstrap
            .accept_child(&duplicate, Instant::now() + Duration::from_secs(5))
            .unwrap();
        owner.renew(Duration::from_secs(5)).unwrap();
        let duplicate_exit = duplicate
            .wait_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("duplicate binder did not exit");
        assert_ne!(duplicate_exit, 0);
        assert!(child.wait_timeout(Duration::ZERO).unwrap().is_none());

        assert!(matches!(
            down.stop(&observed.instance, Duration::from_secs(45))
                .unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert_eq!(child.wait_timeout(Duration::from_secs(1)).unwrap(), Some(0));
        assert!(WindowsHostClient::connect().is_err());
    }

    /// A host lets in nothing from its own PC over Tailscale, whatever that PC holds. The
    /// status query is made from the PC the host runs on, through the real local Tailscale,
    /// and has to be refused. The host is then stopped as exactly as after any connection.
    #[test]
    #[ignore = "requires the owned Windows host and this machine's Tailscale address and node"]
    fn exact_job_owned_host_refuses_its_own_pc() {
        let host = PathBuf::from(std::env::var_os("RDX_WINDOWS_OWNED_HOST_EXE").unwrap());
        assert!(host.is_absolute());
        let address: SocketAddr = std::env::var("RDX_WINDOWS_SELF_TAILSCALE_ADDR")
            .unwrap()
            .parse()
            .expect("invalid self Tailscale socket address");
        let expected_node = std::env::var("RDX_WINDOWS_SELF_TAILSCALE_NODE").unwrap();
        let target = PublicTarget::selected(
            vec![PublicAddress::try_from(address).expect("invalid RDX Tailscale address")],
            expected_node,
        )
        .expect("invalid expected Tailscale node");
        let port_probe = std::net::TcpListener::bind(address)
            .expect("RDX public port is unavailable on the local Tailscale address");
        drop(port_probe);

        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let args = [
            OsString::from("experimental-windows-owned"),
            OsString::from(&bootstrap.path),
            OsString::from(&proof),
            OsString::from("--port"),
            OsString::from(PUBLIC_PORT.to_string()),
        ];
        let child = JobChild::spawn(&host, &args, LaunchMode::ConsoleAttached).unwrap();
        let stream = bootstrap
            .accept_child(&child, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut listening = false;
        for _ in 0..8 {
            let snapshot = owner.renew(Duration::from_secs(5)).unwrap();
            if snapshot.listener == "listening" {
                listening = true;
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        assert!(listening, "owned host did not bind its Tailscale listener");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let answer = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(8), Session::query_status(&target)).await
        });

        let mut down = WindowsHostClient::connect().unwrap();
        let observed = down.inspect(Duration::from_secs(5)).unwrap();
        assert!(
            observed.instance == *owner.instance() && observed.process_id == child.process_id(),
            "local stop target changed"
        );
        assert!(matches!(
            down.stop(&observed.instance, Duration::from_secs(45))
                .unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert_eq!(child.wait_timeout(Duration::from_secs(1)).unwrap(), Some(0));
        assert!(WindowsHostClient::connect().is_err());

        assert!(
            matches!(answer, Ok(Err(rdx_session::Error::NotPermitted))),
            "the host did not refuse the status query from its own PC"
        );
    }
}

fn parse(args: &[String]) -> Result<Action, &'static str> {
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    if let ["host", rest @ ..] = words.as_slice() {
        if let Some(parsed) = host_args::parse(rest) {
            return parsed.map(host_action);
        }
    }
    match words.as_slice() {
        [] => Ok(Action::Summary),
        ["--help" | "-h" | "help"] => Ok(Action::Help),
        ["--version" | "-V"] => Ok(Action::Version),
        ["tui"] => Ok(Action::Tui),
        ["doctor", flags @ ..] => doctor_action(flags),
        ["tailscale", "policy", rest @ ..] => Ok(Action::TailscalePolicy(
            rest.iter().map(|word| (*word).to_owned()).collect(),
        )),
        ["tailscale"] | ["tailscale", "--help" | "-h" | "help"] => {
            Ok(Action::TailscalePolicy(vec!["--help".to_owned()]))
        }
        ["--json", "--list"] => Ok(Action::List {
            json: true,
            tracked: false,
        }),
        ["--list" | "list", flags @ ..] => list_action(flags),
        ["host", "allow-firewall"] => Ok(Action::HostAllowFirewall),
        ["host", "access", rest @ ..] => host_access::parse(rest).map(Action::HostAccess),
        ["host", "lan", rest @ ..] => host_lan::parse(rest).map(Action::HostLan),
        ["host", "guest", rest @ ..] => match host_guest::parse_links(rest) {
            Some(links) => links.map(Action::HostGuestLinks),
            None => host_guest::parse(rest).map(Action::HostGuest),
        },
        ["host", "media", rest @ ..] => host_media::parse(rest).map(Action::HostMedia),
        ["host", "audio", rest @ ..] => host_audio::parse(rest).map(Action::HostAudio),
        ["host", "mic", rest @ ..] => host_mic::parse(rest).map(Action::HostMic),
        ["host", "web", "password", rest @ ..] => {
            host_web_password::parse(rest).map(Action::HostWebPassword)
        }
        ["host", "web", rest @ ..] => host_web::parse(rest).map(Action::HostWeb),
        ["host", "p2p", rest @ ..] => host_p2p::parse(rest).map(Action::HostP2p),
        ["viewer", rest @ ..] => viewer_settings_cmd::parse(rest).map(Action::Viewer),
        ["quality", rest @ ..] => quality_cmd::parse(rest).map(Action::Quality),
        ["update", rest @ ..] => update::parse(rest).map(Action::Update),
        ["mcp"] => Ok(Action::Mcp { headed: false }),
        ["mcp", "--headed"] => Ok(Action::Mcp { headed: true }),
        ["mcp", "on"] => Ok(Action::McpControl(mcp_cmd::Control::Set(true))),
        ["mcp", "off"] => Ok(Action::McpControl(mcp_cmd::Control::Set(false))),
        ["mcp", "status"] => Ok(Action::McpControl(mcp_cmd::Control::Show)),
        ["auth", rest @ ..] => auth_cmd::parse(rest).map(Action::Auth),
        #[cfg(target_os = "windows")]
        ["host", "detached-owner"] => Ok(Action::HostDetachedOwner),
        ["host", "status"] => Ok(Action::HostOwnStatus),
        ["host", "status", target] => Ok(Action::HostStatus {
            target: (*target).into(),
        }),
        ["host", "list", rest @ ..] => {
            rdx::host_list::parse(rest).map(|request| Action::HostList {
                json: request.json,
                redact: request.redact,
            })
        }
        ["join", rest @ ..] => match join_args::parse(rest) {
            Ok(join_args::Join::Listen) => Ok(Action::Listen),
            Ok(join_args::Join::Target { target, display }) => Ok(Action::Join { target, display }),
            Err(join_args::Refusal::ViewerChoice) => Err(rdx_words::NO_VIEWER_CHOICE),
            Err(join_args::Refusal::Invalid) => Err(INVALID_ARGUMENTS),
        },
        ["stream", rest @ ..] => match stream_args::parse(rest) {
            Some(stream_args::Stream { target, app }) => Ok(Action::Stream { target, app }),
            None => Err(INVALID_ARGUMENTS),
        },
        ["devices" | "pairings", rest @ ..] => devices::parse(rest).map(Action::Devices),
        #[cfg(target_os = "macos")]
        ["host", "reset"] => Ok(Action::HostReset),
        #[cfg(target_os = "macos")]
        ["host", "permissions"] => Ok(Action::HostPermissions),
        _ => Err(INVALID_ARGUMENTS),
    }
}

const INVALID_ARGUMENTS: &str = "Invalid arguments. Run rdx --help for supported commands.";

fn doctor_action(flags: &[&str]) -> Result<Action, &'static str> {
    let mut json = false;
    let mut ping: Option<String> = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i] {
            "--json" => {
                if std::mem::replace(&mut json, true) {
                    return Err(INVALID_ARGUMENTS);
                }
                i += 1;
            }
            "--ping" => {
                if ping.is_some() || i + 1 >= flags.len() {
                    return Err(INVALID_ARGUMENTS);
                }
                let device = flags[i + 1];
                if device.trim().is_empty() || device.starts_with('-') {
                    return Err(INVALID_ARGUMENTS);
                }
                ping = Some(device.to_owned());
                i += 2;
            }
            _ => return Err(INVALID_ARGUMENTS),
        }
    }
    Ok(Action::Doctor { json, ping })
}

/// `list` takes `--json` and `--tracked`, each at most once and in either order.
fn list_action(flags: &[&str]) -> Result<Action, &'static str> {
    let (mut json, mut tracked) = (false, false);
    for flag in flags {
        let seen = match *flag {
            "--json" => &mut json,
            "--tracked" => &mut tracked,
            _ => return Err(INVALID_ARGUMENTS),
        };
        if std::mem::replace(seen, true) {
            return Err(INVALID_ARGUMENTS);
        }
    }
    Ok(Action::List { json, tracked })
}

#[derive(Serialize)]
struct Platform {
    os: &'static str,
    arch: &'static str,
}
#[derive(Serialize)]
struct DoctorReport {
    schema_version: u8,
    version: &'static str,
    platform: Platform,
    integrations: BTreeMap<&'static str, Availability>,
    capabilities: BTreeMap<&'static str, Availability>,
    /// Installed components as launch validation sees them. Absent until inspected.
    #[serde(skip_serializing_if = "Option::is_none")]
    components: Option<BTreeMap<&'static str, ComponentReport>>,
    /// Tailscale daemon state. Absent until inspected.
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale: Option<TailscaleState>,
    /// Why RDX asks no Tailscale program on this computer, where it asks none: what the
    /// text report says after "Tailscale:". Absent where a program was asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale_note: Option<String>,
    /// How the local Tailscale is asked: `api` for its local API, `cli` for the program.
    /// Absent where nothing is asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale_source: Option<local_facts::AskedThrough>,
    /// What the status that was read shows as the reason RDX over Tailscale cannot work on
    /// this computer, a sentence each in the design's words. Absent where it shows none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tailscale_notes: Vec<local_facts::Cause>,
    /// How this computer reaches the owner's other devices, where the status shows a route.
    /// It names no device.
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale_routes: Option<local_facts::RoutesReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale_prefs: Option<local_facts::PrefsReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale_grants: Option<local_facts::GrantsReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tailscale_ping: Option<local_facts::PingSummary>,
    /// What is known of this computer's host. Absent where it is not read: while
    /// `RDX_STATE_DIR` is set the host that answers is the installed RDX's.
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<HostReport>,
    /// Whether macOS was last seen to refuse the viewer the local network. Absent until
    /// inspected, and on systems without that permission.
    #[serde(skip_serializing_if = "Option::is_none")]
    local_network: Option<LocalNetworkReport>,
    /// Whether this command runs in a desktop session a Linux background host captures.
    /// Absent until inspected, and on systems where no host is bound to such a session.
    #[serde(skip_serializing_if = "Option::is_none")]
    graphical_session: Option<SessionReport>,
    /// What the Linux app needs of this computer that RDX does not ship (GTK 4 and a video
    /// decoder), and what of it is missing. Absent until inspected, and where the build has no
    /// app.
    #[serde(skip_serializing_if = "Option::is_none")]
    app_runtime: Option<AppRuntime>,
    /// How the last launch of the RDX app's window went, from the record the app and its
    /// interface keep (issue #722). Absent until inspected, and where the build has no app.
    #[serde(skip_serializing_if = "Option::is_none")]
    interface_launch: Option<LaunchReport>,
    /// Read-only virtual microphone driver readiness (`rdx_words::mic::doctor::DoctorState`).
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_mic: Option<VirtualMicReport>,
    permissions: PermissionsNote,
}

#[cfg(target_os = "linux")]
use rdx::doctor_components::AppRuntime;
#[cfg(not(target_os = "linux"))]
type AppRuntime = ();

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use launch_report::LaunchReport;
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
type LaunchReport = ();

/// What doctor read of the session it runs in, for a Linux host that is part of it: the sign-in
/// unit and `rdx host --detach` start only from this account's active GNOME X11 or Wayland
/// session.
#[cfg(target_os = "linux")]
#[derive(Serialize)]
struct SessionReport {
    state: &'static str,
    note: String,
}
#[cfg(not(target_os = "linux"))]
type SessionReport = ();

#[cfg(target_os = "linux")]
impl SessionReport {
    fn read() -> Self {
        Self::of(linux_startup::background_session())
    }

    /// `checked` is what the check a background start makes came to, the cause included.
    fn of(checked: io::Result<linux_startup::DesktopSession>) -> Self {
        match checked {
            Ok(linux_startup::DesktopSession::GnomeX11) => Self {
                state: "gnome_x11",
                note: "this command runs in the account's active GNOME X11 session, which rdx host --detach and rdx host --daemon capture; rdx host --detach also needs graphical-session.target active, and it is.".into(),
            },
            Ok(linux_startup::DesktopSession::Wayland) => Self {
                state: "wayland",
                note: "this command runs in the account's active Wayland session, which rdx host --detach and rdx host --daemon capture where its compositor lets them (wlroots compositors such as labwc and sway).".into(),
            },
            Err(cause) => Self {
                state: "unavailable",
                note: format!("not available ({cause}). rdx host --detach and rdx host --daemon start only from the account's active GNOME X11 session (with graphical-session.target active) or Wayland session; neither starts over SSH."),
            },
        }
    }
}

/// What `rdx tui` last saw of the viewer's search of the local network and of its own check:
/// a refusal, macOS letting it search, macOS not answered, or none of them. Doctor reads what
/// was kept and never searches: a search is what makes macOS ask.
#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct LocalNetworkReport {
    viewer: &'static str,
    /// When what is said was seen, in seconds since 1970.
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<u64>,
    note: &'static str,
}
#[cfg(not(target_os = "macos"))]
type LocalNetworkReport = ();

#[cfg(target_os = "macos")]
const LOCAL_NETWORK_UNSEEN: &str = "rdx tui has seen no refusal of the RDX viewer, and no search of it that found a computer, so macOS may not have let it search yet. Doctor does not search the network, so it cannot tell more.";
#[cfg(target_os = "macos")]
const LOCAL_NETWORK_ALLOWED: &str = "macOS let the installed RDX viewer use the local network.";

#[cfg(target_os = "macos")]
impl LocalNetworkReport {
    /// What `dir`, the RDX state directory, keeps of the viewer app installed at `viewer`.
    /// That macOS let a viewer search is reported only of that very app, as macOS tells
    /// apps apart.
    fn read(dir: Option<&std::path::Path>, viewer: Option<&std::path::Path>) -> Self {
        use local_network::Seen;
        let viewer = viewer.and_then(local_network::Viewer::at);
        Self::of(dir.map_or(Seen::Neither, |dir| {
            local_network::seen(dir, viewer.as_ref())
        }))
    }

    fn of(seen: local_network::Seen) -> Self {
        use local_network::Seen;
        let (viewer, observed_at, note) = match seen {
            Seen::Denied(at) => ("denied", Some(at), local_network::VIEWER_DENIED),
            Seen::Allowed(at) => ("allowed_seen", Some(at), LOCAL_NETWORK_ALLOWED),
            Seen::Unanswered(at) => ("unanswered", Some(at), local_network::VIEWER_UNANSWERED),
            Seen::Neither => ("nothing_seen", None, LOCAL_NETWORK_UNSEEN),
        };
        Self {
            viewer,
            observed_at,
            note,
        }
    }

    /// The line of the text report. What was seen says where it comes from: doctor did not look.
    fn describe(&self) -> String {
        match self.observed_at {
            Some(_) => format!("{} (As rdx tui last saw it.)", self.note),
            None => self.note.to_owned(),
        }
    }
}

#[derive(Serialize)]
struct PermissionsNote {
    state: &'static str,
    note: String,
}

fn permissions_note(pane: rdx_words::mac_settings::ControlPane) -> String {
    if cfg!(target_os = "macos") {
        format!("Screen capture and {} can only be verified by the host itself. Doctor never checks or requests them. Run rdx host, or read this computer's running host with rdx host status.", pane.name())
    } else {
        "Screen capture and input readiness can only be verified by the host itself. Doctor never checks or requests them.".to_owned()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use doctor_host::HostReport;
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
type HostReport = ();
#[cfg(target_os = "windows")]
use doctor_components::{ComponentReport, ComponentState, VirtualMicReport};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use rdx::doctor_components::{self, ComponentReport, ComponentState, VirtualMicReport};
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
type ComponentReport = ();
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
type VirtualMicReport = ();
use discovery::TailscaleState;

/// What one read of the local Tailscale found. Where RDX asks no program the report says
/// why, once, in the words `rdx list` and `rdx host access` say it in: one sentence, and
/// after it the host's own line about a program that is found and not asked.
fn record_tailscale(report: &mut DoctorReport, tailscale: discovery::TailscaleReport) {
    report.integrations.insert(
        "tailscale",
        match tailscale.state {
            TailscaleState::Running => Availability::Available,
            TailscaleState::NotRunning
            | TailscaleState::NotFound
            | TailscaleState::Refused
            | TailscaleState::EndpointRefused => Availability::Unavailable,
            TailscaleState::Unknown => Availability::Unknown,
        },
    );
    let no_program = tailscale.no_program.as_ref();
    report.tailscale_note = no_program.map(|none| none.lines().join(" "));
    report.tailscale = Some(tailscale.state);
    report.tailscale_source = tailscale.source.map(local_facts::AskedThrough::of);
    if let Some(facts) = tailscale.facts {
        report.tailscale_notes = facts.causes;
        report.tailscale_routes = facts.routes.as_ref().map(local_facts::Routes::report);
    }
    report.tailscale_prefs = tailscale.prefs;
    report.tailscale_grants = tailscale.grants;
}

fn join_probe<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn read_host_report() -> Option<HostReport> {
    discovery::state_dir_override()
        .is_none()
        .then(HostReport::read)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn read_host_report() -> Option<HostReport> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn read_virtual_mic() -> Option<VirtualMicReport> {
    host_mic::IS_SUPPORTED.then(doctor_components::inspect_virtual_mic)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn read_virtual_mic() -> Option<VirtualMicReport> {
    None
}

/// Adds read-only observations of this computer. Never launches a component or prompts.
fn inspect(report: &mut DoctorReport) {
    #[cfg(target_os = "macos")]
    {
        use rdx::component::Component;
        let (tailscale, host_report, host_component, app_result, virtual_mic) =
            std::thread::scope(|scope| {
                let tailscale = scope.spawn(discovery::tailscale_state);
                let host_report = scope.spawn(read_host_report);
                let host_component = scope.spawn(|| doctor_components::inspect(Component::Host));
                let app_result = scope.spawn(|| {
                    let state = discovery::state_dir().ok();
                    if rdx::component::has_app() {
                        let bundle = installed::bundle_component(Component::App);
                        let app_report = match &bundle {
                            Ok(_) => doctor_components::report(Component::App, &bundle),
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                doctor_components::report(Component::App, &bundle)
                            }
                            Err(_) => doctor_components::inspect(Component::App),
                        };
                        let seen =
                            LocalNetworkReport::read(state.as_deref(), bundle.as_deref().ok());
                        (Some(app_report), seen)
                    } else {
                        (None, LocalNetworkReport::read(state.as_deref(), None))
                    }
                });
                let virtual_mic = scope.spawn(read_virtual_mic);
                (
                    join_probe(tailscale),
                    join_probe(host_report),
                    join_probe(host_component),
                    join_probe(app_result),
                    join_probe(virtual_mic),
                )
            });
        record_tailscale(report, tailscale);
        report.host = host_report;
        let (app_report, local_network) = app_result;
        let mut components = BTreeMap::from([("host", host_component)]);
        if let Some(app) = app_report {
            components.insert("app", app);
        }
        record_components(report, components);
        report.local_network = Some(local_network);
        record_launch(report);
        report.virtual_mic = virtual_mic;
    }
    #[cfg(target_os = "linux")]
    {
        use rdx::component::Component;
        let (tailscale, host_report, host_component, app_result, graphical_session, virtual_mic) =
            std::thread::scope(|scope| {
                let tailscale = scope.spawn(discovery::tailscale_state);
                let host_report = scope.spawn(read_host_report);
                let host_component = scope.spawn(|| doctor_components::inspect(Component::Host));
                let app_result = scope.spawn(|| {
                    if !rdx::component::has_app() {
                        return None;
                    }
                    let app = doctor_components::inspect(Component::App);
                    let runtime = (app.state != ComponentState::NoCatalog)
                        .then(doctor_components::app_runtime);
                    Some((app, runtime))
                });
                let graphical_session = scope.spawn(SessionReport::read);
                let virtual_mic = scope.spawn(read_virtual_mic);
                (
                    join_probe(tailscale),
                    join_probe(host_report),
                    join_probe(host_component),
                    join_probe(app_result),
                    join_probe(graphical_session),
                    join_probe(virtual_mic),
                )
            });
        record_tailscale(report, tailscale);
        report.host = host_report;
        let mut components = BTreeMap::from([("host", host_component)]);
        if let Some((app, runtime)) = app_result {
            if let Some(runtime) = runtime {
                report.app_runtime = Some(runtime);
            }
            components.insert("app", app);
        }
        record_components(report, components);
        report.graphical_session = Some(graphical_session);
        record_launch(report);
        report.virtual_mic = virtual_mic;
    }
    #[cfg(target_os = "windows")]
    {
        let (tailscale, host_report, host_component, app_component, virtual_mic) =
            std::thread::scope(|scope| {
                let tailscale = scope.spawn(discovery::tailscale_state);
                let host_report = scope.spawn(read_host_report);
                let host_component = scope.spawn(doctor_components::inspect_host);
                let app_component = scope.spawn(doctor_components::inspect_app);
                let virtual_mic = scope.spawn(read_virtual_mic);
                (
                    join_probe(tailscale),
                    join_probe(host_report),
                    join_probe(host_component),
                    join_probe(app_component),
                    join_probe(virtual_mic),
                )
            });
        record_tailscale(report, tailscale);
        report.host = host_report;
        record_components(
            report,
            BTreeMap::from([("host", host_component), ("app", app_component)]),
        );
        record_launch(report);
        report.virtual_mic = virtual_mic;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let (tailscale, _host, _virtual_mic) = std::thread::scope(|scope| {
            let tailscale = scope.spawn(discovery::tailscale_state);
            let host = scope.spawn(read_host_report);
            let virtual_mic = scope.spawn(read_virtual_mic);
            (
                join_probe(tailscale),
                join_probe(host),
                join_probe(virtual_mic),
            )
        });
        record_tailscale(report, tailscale);
        record_launch(report);
    }
}

/// Reads the launch record of the RDX window where the build offers the app (the `App:` line's
/// own rule: its component was inspected). Reads only; the record is the app's to write.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn record_launch(report: &mut DoctorReport) {
    let has_app = report
        .components
        .as_ref()
        .is_some_and(|components| components.contains_key("app"));
    if has_app {
        report.interface_launch = Some(LaunchReport::read());
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn record_launch(_report: &mut DoctorReport) {}

/// Keeps what was read of the installed components, and makes each one's capability what
/// it established: available where it matches, unavailable where it does not. A build with
/// no catalog for a component can neither install nor accept one, so it is not implemented
/// there.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn record_components(
    report: &mut DoctorReport,
    components: BTreeMap<&'static str, ComponentReport>,
) {
    for (name, component) in &components {
        match component.state {
            ComponentState::Matches => {
                report.capabilities.insert(name, Availability::Available);
            }
            ComponentState::NotInstalled | ComponentState::NotVerified => {
                report.capabilities.insert(name, Availability::Unavailable);
            }
            ComponentState::NoCatalog => {
                report
                    .capabilities
                    .insert(name, Availability::NotImplemented);
            }
        }
    }
    report.components = Some(components);
}

fn doctor() -> DoctorReport {
    let host_capability = if cfg!(any(target_os = "macos", target_os = "linux"))
        || cfg!(all(target_os = "windows", feature = "windows-host-catalog"))
    {
        Availability::Unknown
    } else {
        Availability::NotImplemented
    };
    // Joining is the RDX app's: a build that cannot have it cannot join.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let can_have_app = rdx::component::has_app();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let can_have_app = cfg!(all(target_os = "windows", feature = "windows-app-catalog"));
    let app_capability = if can_have_app {
        Availability::Unknown
    } else {
        Availability::NotImplemented
    };
    DoctorReport {
        schema_version: 1,
        version: env!("CARGO_PKG_VERSION"),
        platform: Platform {
            os: env::consts::OS,
            arch: env::consts::ARCH,
        },
        integrations: BTreeMap::from([("tailscale", Availability::Unknown)]),
        capabilities: BTreeMap::from([
            ("diagnostics", Availability::Available),
            ("device_listing", Availability::Available),
            ("host", host_capability),
            ("app", app_capability),
            ("permission_checks", Availability::NotImplemented),
            ("authenticated_readiness", Availability::Unknown),
        ]),
        components: None,
        tailscale: None,
        tailscale_note: None,
        tailscale_source: None,
        tailscale_notes: Vec::new(),
        tailscale_routes: None,
        tailscale_prefs: None,
        tailscale_grants: None,
        tailscale_ping: None,
        host: None,
        local_network: None,
        graphical_session: None,
        app_runtime: None,
        interface_launch: None,
        virtual_mic: None,
        permissions: PermissionsNote {
            state: "host_only",
            note: permissions_note(rdx_control::running_control_pane()),
        },
    }
}

fn write_json(output: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer_pretty(&mut *output, value)?;
    writeln!(output)
}

/// The state in a few words. Those for a computer where RDX asks no program are read only
/// in the interface's Doctor tab, whose row has 14 columns for them in the narrowest
/// window: they say first that none is asked, because words cut after "program found"
/// would say the opposite.
fn as_tailscale_status(state: &TailscaleState) -> &'static str {
    match state {
        TailscaleState::Running => "running",
        TailscaleState::NotRunning => "installed but not running",
        TailscaleState::NotFound => "not found",
        TailscaleState::Refused => "not asked",
        TailscaleState::EndpointRefused => "not used",
        TailscaleState::Unknown => "installed; daemon state could not be read",
    }
}

/// What the text report says after "Tailscale:". Where RDX asks no program that is the
/// reason whole, in the words `rdx list` and `rdx host access` say it in, with the host's
/// own line about a program it refuses. The few words of the state stand where a program
/// was asked.
fn tailscale_line(report: &DoctorReport) -> &str {
    let state = report.tailscale.as_ref();
    let words = as_tailscale_status(state.unwrap_or(&TailscaleState::Unknown));
    report.tailscale_note.as_deref().unwrap_or(words)
}

fn write_output(result: io::Result<()>) -> Result<(), String> {
    result.map_err(|_| OUTPUT_ERROR.into())
}

/// What the report establishes about the local Tailscale beyond its state, and about this
/// computer's host, a line each with its newline, in the order of the design (§4.8): how
/// Tailscale is asked, why it cannot work on this computer, how it reaches the other devices,
/// then the host. Nothing is said where nothing was read.
fn local_lines(report: &DoctorReport) -> String {
    let mut lines = Vec::new();
    if let Some(source) = report.tailscale_source {
        lines.push(format!("Tailscale source: {}", source.sentence()));
    }
    lines.extend(
        report
            .tailscale_notes
            .iter()
            .map(|cause| format!("Tailscale note: {}", cause.line())),
    );
    if let Some(prefs) = &report.tailscale_prefs {
        lines.extend(
            prefs
                .warnings
                .iter()
                .map(|warning| format!("Tailscale warning: {warning}")),
        );
    }
    if let Some(grants) = &report.tailscale_grants {
        lines.push(grants.note.clone());
    }
    if let Some(routes) = &report.tailscale_routes {
        lines.push(routes.note.clone());
    }
    if let Some(ping) = &report.tailscale_ping {
        lines.push(format!("Tailscale ping: {}", ping.note));
    }
    if let Some(host) = &report.host {
        lines.extend(host.lines().map(|line| format!("Running host: {line}")));
    }
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn write_help(output: &mut impl Write) -> Result<(), String> {
    // The settings these commands show are the RDX app's. Only Linux decides at run time
    // whether a build has the app: a development build and a release build compiled with its
    // app catalog do, and a release build without it does not.
    #[cfg(target_os = "linux")]
    let viewer_settings = if rdx::component::has_app() {
        help_viewer_settings!()
    } else {
        ""
    };
    #[cfg(not(target_os = "linux"))]
    let viewer_settings = "";
    write_output(write!(
        output,
        "{}",
        HELP.replace("{version}", env!("CARGO_PKG_VERSION"))
            .replace("{viewer_settings}", viewer_settings)
    ))
}

const CAN_HOST: bool = cfg!(any(target_os = "macos", target_os = "linux"))
    || cfg!(all(target_os = "windows", feature = "windows-host-catalog"));
const CAN_JOIN: bool = cfg!(any(target_os = "macos", target_os = "linux"))
    || cfg!(all(target_os = "windows", feature = "windows-app-catalog"));

fn summary() -> String {
    let mut text = format!(
        "RDX {}\nRemote desktop, from your terminal.\n\n",
        env!("CARGO_PKG_VERSION")
    );
    if CAN_HOST {
        text.push_str("  rdx host              Share this computer; Ctrl+C stops\n");
        text.push_str(
            "  rdx host --daemon     Keep sharing in the background, also after restarts\n",
        );
    }
    if CAN_JOIN {
        text.push_str(
            "  rdx join <target> [--display <n>]  Connect to a computer running rdx host\n",
        );
    }
    text.push_str("  rdx list              Show computers you can join\n");
    text.push_str("  rdx host down         Stop sharing\n");
    text.push_str("\nRun rdx --help for every command.\n");
    text
}

fn write_version(output: &mut impl Write) -> Result<(), String> {
    write_output(writeln!(
        output,
        "{}",
        version_line(env!("CARGO_PKG_VERSION"), SOURCE_REVISION)
    ))
}

fn write_doctor(output: &mut impl Write, json: bool, ping: Option<&str>) -> Result<(), String> {
    let mut report = doctor();
    inspect(&mut report);
    if let Some(device) = ping {
        report.tailscale_ping = Some(discovery::ping_device(device));
    }
    write_doctor_report(output, &report, json)
}

fn write_doctor_report(
    output: &mut impl Write,
    report: &DoctorReport,
    json: bool,
) -> Result<(), String> {
    if json {
        return write_output(write_json(output, report));
    }
    let tailscale = tailscale_line(report);
    let desktop_status = doctor_desktop_lines(report);
    write_output(writeln!(
        output,
        "RDX {} · {} {}\n\n{}\nTailscale: {}\n{}Permissions: {}\nNo permissions requested or settings changed.",
        report.version,
        report.platform.os,
        report.platform.arch,
        desktop_status,
        tailscale,
        local_lines(report),
        report.permissions.note
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn doctor_desktop_lines(report: &DoctorReport) -> String {
    let line = |label: &str, name: &str| {
        let detail = report
            .components
            .as_ref()
            .and_then(|components| components.get(name))
            .map_or_else(|| "not checked".into(), ComponentReport::describe);
        format!("{label}: {detail}")
    };
    // Only a CLI that offers the RDX app reports it: every development build, a macOS release
    // CLI whose pins name it, and a Windows build with the app's catalog or without it.
    let app = report
        .components
        .as_ref()
        .filter(|components| components.contains_key("app"))
        .map_or_else(String::new, |_| format!("{}\n", line("App", "app")));
    let app = format!(
        "{app}{}{}",
        window_launch_line(report),
        app_runtime_line(report)
    );
    let virtual_mic = report.virtual_mic.as_ref().map_or_else(String::new, |mic| {
        format!("Virtual microphone: {}\n", mic.describe())
    });
    format!(
        "{}{}\n{app}{virtual_mic}{}Local network: {}\nRemote readiness has not been checked. Use --list for authenticated status.",
        kind_line(),
        line("Host", "host"),
        session_line(report),
        local_network_line(report)
    )
}

/// Which rdx this is: the one that ships inside the RDX app, and where that app is, or
/// the standalone one, which says nothing.
fn kind_line() -> String {
    if !rdx::bundled::BUNDLED {
        return String::new();
    }
    match rdx::bundled::enclosing_app() {
        Ok(app) => format!("This rdx: bundled with the RDX app at {}\n", app.display()),
        Err(_) => format!("This rdx: {}\n", rdx::bundled::NOT_IN_APP),
    }
}

/// Only a Linux host is part of a graphical session that can be the wrong one (SSH, another
/// user's, a Wayland one): a macOS host runs in the signed-in session whatever started it, and
/// a Windows host's session is checked by the host itself.
#[cfg(target_os = "linux")]
fn session_line(report: &DoctorReport) -> String {
    let note = report
        .graphical_session
        .as_ref()
        .map_or("not checked", |session| session.note.as_str());
    format!("Graphical session: {note}\n")
}

#[cfg(not(target_os = "linux"))]
fn session_line(_report: &DoctorReport) -> String {
    String::new()
}

/// How the RDX window's last launch went, where the build offers the app and doctor read the
/// record (`launch_report` holds the words, which the Doctor tab says too).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn window_launch_line(report: &DoctorReport) -> String {
    report
        .interface_launch
        .as_ref()
        .map_or_else(String::new, |launch| {
            format!("RDX window: {}\n", launch.sentence(owner_table::now()))
        })
}

/// What the Linux app is missing of the system's libraries, where the build has the app.
#[cfg(target_os = "linux")]
fn app_runtime_line(report: &DoctorReport) -> String {
    report
        .app_runtime
        .as_ref()
        .map_or_else(String::new, |runtime| {
            format!("App libraries: {}\n", runtime.describe())
        })
}

#[cfg(not(target_os = "linux"))]
fn app_runtime_line(_report: &DoctorReport) -> String {
    String::new()
}

#[cfg(target_os = "macos")]
fn local_network_line(report: &DoctorReport) -> String {
    let local_network = report.local_network.as_ref();
    local_network.map_or_else(|| "not checked".into(), LocalNetworkReport::describe)
}

#[cfg(target_os = "windows")]
fn local_network_line(report: &DoctorReport) -> String {
    if report
        .host
        .as_ref()
        .and_then(|host| host.firewall.as_ref())
        .is_some()
    {
        "not applicable: Windows has no per-app local network permission like macOS's.".into()
    } else {
        "not applicable: Windows has no per-app local network permission like macOS's. The firewall has not been checked.".into()
    }
}

/// Linux discovers computers through an Avahi service that RDX neither installs nor starts,
/// and doctor does not look for it.
#[cfg(target_os = "linux")]
fn local_network_line(_report: &DoctorReport) -> String {
    "not checked: LAN discovery uses an existing Avahi service on the system bus, which doctor does not look for.".into()
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn doctor_desktop_lines(_report: &DoctorReport) -> String {
    "Hosting and joining are not available on this platform.\nRemote readiness has not been checked. Use --list for authenticated status.".into()
}

/// What `rdx list --tracked` says when it scanned every machine after all. Linux has no
/// terminal interface to choose them in.
const NOTHING_TRACKED: &str = if cfg!(target_os = "linux") {
    "No machines are tracked, so every machine was scanned."
} else {
    "No machines are tracked, so every machine was scanned. Choose them in rdx tui: press t on the Devices tab."
};

/// The machines `rdx list --tracked` is narrowed to by what `read` found of the tracked
/// machines, and what to say when there is none to go by: every machine is then scanned.
fn tracked_scope(
    read: Result<tracked_devices::Tracked, &'static str>,
) -> (tracked_devices::Tracked, Option<&'static str>) {
    match read {
        Ok(tracked) if tracked.is_empty() => (tracked, Some(NOTHING_TRACKED)),
        Ok(tracked) => (tracked, None),
        Err(reason) => (tracked_devices::Tracked::default(), Some(reason)),
    }
}

/// The machines a list is narrowed to, and what it says of them. Plain `rdx list` never reads
/// the tracked machines.
fn list_scope(is_tracked: bool) -> (tracked_devices::Tracked, Option<&'static str>) {
    if is_tracked {
        tracked_scope(discovery::state_dir().and_then(|dir| tracked_devices::read(&dir)))
    } else {
        (tracked_devices::Tracked::default(), None)
    }
}

/// What a list says of this computer's running host where that host's own report says its
/// lookup found no Tailscale program to ask. The list may still list and join through a
/// program this command finds, which that host does not ask: an elevated Windows host never
/// asks a Scoop install.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn host_lookup_warning() -> Option<String> {
    let lookup = host_access::rule::host_lookup_now()?;
    Some(host_access::rule::lookup_lines(&lookup).join(" "))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn host_lookup_warning() -> Option<String> {
    None
}

fn write_list(output: &mut impl Write, json: bool, is_tracked: bool) -> Result<(), String> {
    let (tracked, notice) = list_scope(is_tracked);
    let mut report = discovery::list(&discovery::InstalledInventory, &tracked, &[])?;
    report.warnings.extend(notice.map(str::to_owned));
    report.warnings.extend(host_lookup_warning());
    if json {
        return write_output(write_json(output, &report));
    }
    write_device_list_rows(output, report)
}

#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
const HOST_CATALOG_MISSING: &str = "Windows hosting is unavailable in this build because no trusted host catalog was compiled. No host state changed.";
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
const STARTUP_CATALOG_MISSING: &str = "Windows sign-in startup is unavailable in this build because no trusted host catalog was compiled. No startup changes were made.";

fn run(
    action: Action,
    output: &mut impl Write,
    launcher: Option<launcher_owner::LauncherOwner>,
) -> Result<(), String> {
    run_with(action, output, launcher, host_banner::Invitations::Request)
}

/// Whether this build starts a host for `start`, the start that a flag which saves a
/// setting came with: `--lan` or `--no-lan`, `--media-inside-tailscale` or
/// `--no-media-inside-tailscale`, `--audio` or `--no-audio`. A Windows build without a host
/// catalog starts no host at all.
fn is_start_available(start: &Action) -> bool {
    // The start under the flags that save a setting is the one that counts.
    if let Action::LanHosting { then, .. }
    | Action::MediaInsideTailscale { then, .. }
    | Action::SoundSharing { then, .. }
    | Action::MicForwarding { then, .. } = start
    {
        return is_start_available(then);
    }
    let can_host = cfg!(not(all(
        target_os = "windows",
        not(feature = "windows-host-catalog")
    )));
    // Only a Windows host has administrator rights to choose.
    let is_elevation_refused =
        cfg!(not(target_os = "windows")) && matches!(start, Action::HostInstallElevated(_));
    can_host && !is_elevation_refused
}

/// Whether this build starts a host for `start`, the start that `--lan`, `--no-lan` or another
/// setting's flag came with, so that the setting is saved for it. A Linux background host
/// captures the desktop session it is started from, and a start outside one is turned away
/// with the words that nothing changed, so no flag saves its setting first.
fn is_lan_start_available(start: &Action) -> bool {
    #[cfg(target_os = "linux")]
    {
        // The start under the flags is the one that counts.
        let mut under = start;
        while let Action::LanHosting { then, .. }
        | Action::MediaInsideTailscale { then, .. }
        | Action::SoundSharing { then, .. }
        | Action::MicForwarding { then, .. }
        | Action::WithQr(then) = under
        {
            under = then;
        }
        if matches!(under, Action::HostDetach) && linux_startup::background_session().is_err() {
            return false;
        }
    }
    is_start_available(start)
}

/// `invitations` says whether a background host start may ask for a pairing code; the
/// full-screen interface withholds, because the code would be printed where nobody sees it.
// A Windows build without the host catalog starts no background host that issues a code, so
// there the value only travels through the `--lan` and `--qr` wrappers.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(clippy::only_used_in_recursion)
)]
fn run_with(
    action: Action,
    output: &mut impl Write,
    _launcher: Option<launcher_owner::LauncherOwner>,
    invitations: host_banner::Invitations,
) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    let launcher = if keeps_launcher(&action) {
        _launcher
    } else {
        drop(_launcher);
        None
    };
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if starts_or_stops_own_host(&action) {
        earlier_host::refuse_while_running(matches!(
            action,
            Action::HostDown | Action::HostUninstall
        ))?;
    }
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if notes_cli(&action) {
        update::note_cli();
    }
    match action {
        Action::Summary => write_output(write!(output, "{}", summary())),
        Action::Help => write_help(output),
        Action::Version => write_version(output),
        Action::Planned => Err(NOT_IMPLEMENTED.into()),
        #[cfg(target_os = "macos")]
        Action::HostUp => installed_host::up(output, launcher).map_err(|error| error.to_string()),
        #[cfg(target_os = "macos")]
        Action::HostDown => installed_host::down(output).map_err(|error| error.to_string()),
        #[cfg(target_os = "linux")]
        Action::HostUp => linux_host::up(output, launcher).map_err(|error| error.to_string()),
        #[cfg(target_os = "linux")]
        Action::HostDown => linux_host::down(output).map_err(|error| error.to_string()),
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        Action::HostUp => windows_host::up(output, launcher, windows_host::LanFlag::Absent)
            .map_err(|error| error.to_string()),
        #[cfg(target_os = "windows")]
        Action::HostDown => windows_startup::down(output).map_err(|error| error.to_string()),
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        Action::HostAllowFirewall => {
            windows_firewall::allow(output).map_err(|error| error.to_string())
        }
        #[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
        Action::HostAllowFirewall => Err(
            "host allow-firewall is available only in Windows builds that can host. No firewall rules changed.".into(),
        ),
        #[cfg(target_os = "macos")]
        Action::HostInstall => {
            installed_host::install(output, invitations).map_err(|error| error.to_string())
        }
        #[cfg(target_os = "macos")]
        Action::HostUninstall => {
            installed_host::uninstall(output).map_err(|error| error.to_string())
        }
        #[cfg(target_os = "macos")]
        Action::HostReset => installed_host::reset(output).map_err(|error| error.to_string()),
        #[cfg(target_os = "macos")]
        Action::HostPermissions => host_permissions::run(output),
        #[cfg(target_os = "linux")]
        Action::HostInstall => linux_startup::install(output).map_err(|error| error.to_string()),
        #[cfg(target_os = "linux")]
        Action::HostUninstall => linux_startup::uninstall(output).map_err(|error| error.to_string()),
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        Action::HostInstall => {
            windows_startup::install(output, None, invitations).map_err(|error| error.to_string())
        }
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        Action::HostInstallElevated(elevated) => {
            windows_startup::install(output, Some(elevated), invitations)
                .map_err(|error| error.to_string())
        }
        #[cfg(not(target_os = "windows"))]
        Action::HostInstallElevated(_) => Err(rdx_words::host::ELEVATED_WINDOWS_ONLY.into()),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Action::Join { target, display } => installed_viewer::join_with_front(
            &target,
            display,
            output,
            || join_terminal::Terminal::capture(launcher),
        )
        .map_err(|error| error.to_string()),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Action::Listen => listener::listen(output, launcher).map_err(|error| error.to_string()),
        Action::HostStatus { target } => {
            installed_viewer::status(&target, output).map_err(|error| error.to_string())
        }
        Action::HostList { json, redact } => rdx::host_list::write(
            output,
            rdx::host_list::Request { json, redact },
        )
        .map_err(|_| OUTPUT_ERROR.into()),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Action::Stream { target, app } => installed_viewer::stream_with_front(
            &target,
            app.as_deref(),
            output,
            stream_picker::run,
            || join_terminal::Terminal::capture(launcher),
        )
        .map_err(|error| error.to_string()),
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        Action::Stream { .. } => Err(rdx_words::stream::MACOS_OR_WINDOWS_ONLY.into()),
        #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
        Action::HostUp => Err(
            HOST_CATALOG_MISSING.into(),
        ),
        #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
        Action::HostInstall | Action::HostInstallElevated(_) => {
            Err(STARTUP_CATALOG_MISSING.into())
        }
        #[cfg(target_os = "windows")]
        Action::HostUninstall => {
            windows_startup::uninstall(output).map_err(|error| error.to_string())
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Action::Tui => tui::run(launcher).map_err(|error| error.to_string()),
        Action::Doctor { json, ping } => write_doctor(output, json, ping.as_deref()),
        Action::TailscalePolicy(args) => {
            let code = tailscale_policy_cmd::run(&args);
            if code == 0 {
                Ok(())
            } else {
                Err(String::new())
            }
        }
        Action::List { json, tracked } => write_list(output, json, tracked),
        Action::Devices(command) => devices::run(command, output),
        Action::HostAccess(command) => host_access::run(command, output),
        Action::HostLan(command) => host_lan::run(command, output),
        Action::HostGuest(command) => host_guest::run(&command, output),
        Action::HostGuestLinks(command) => host_guest::run_links(&command, output),
        Action::HostMedia(command) => host_media::run(command, output),
        Action::HostAudio(command) => host_audio::run(command, output),
        Action::HostMic(command) => host_mic::run(command, output),
        Action::HostWeb(command) => host_web::run(command, output),
        Action::HostWebPassword(command) => host_web_password::run(command, output),
        Action::HostP2p(command) => host_p2p::run(command, output),
        Action::Viewer(command) => viewer_settings_cmd::run(command, output),
        Action::Quality(command) => quality_cmd::run(command, output),
        Action::Update(command) => update::run(command, output),
        Action::Mcp { headed } => mcp_cmd::run(output, headed),
        Action::McpControl(control) => mcp_cmd::run_control(control, output),
        Action::Auth(command) => auth_cmd::run(command, output),
        Action::HostOwnStatus => own_host::run(output),
        Action::LanHosting { enabled, then } => {
            // A start that this build turns away saves nothing first: its answer says that
            // nothing changed.
            if !is_lan_start_available(&then) {
                return run_with(*then, output, launcher, invitations);
            }
            host_lan::apply(enabled, host_lan::Occasion::Start, output)?;
            run_after_lan_flag(*then, output, launcher, invitations)
        }
        Action::MediaInsideTailscale { enabled, then } => {
            // As above: nothing is saved before a start that this build turns away, a Linux
            // background start outside a desktop session included. A LAN hosting choice under
            // it is then not saved either, by the same check.
            if !is_lan_start_available(&then) {
                return run_with(*then, output, launcher, invitations);
            }
            host_media::apply(enabled, host_media::Occasion::Start, output)?;
            run_after_lan_flag(*then, output, launcher, invitations)
        }
        Action::SoundSharing { enabled, then } => {
            // As above: nothing is saved before a start that this build turns away, a Linux
            // background start outside a desktop session included.
            if !is_lan_start_available(&then) {
                return run_with(*then, output, launcher, invitations);
            }
            host_audio::apply(enabled, host_audio::Occasion::Start, output)?;
            run_after_lan_flag(*then, output, launcher, invitations)
        }
        Action::MicForwarding { enabled, then } => {
            if !is_lan_start_available(&then) {
                return run_with(*then, output, launcher, invitations);
            }
            host_mic::apply(enabled, host_mic::Occasion::Start, output)?;
            run_after_lan_flag(*then, output, launcher, invitations)
        }
        Action::WithQr(then) => {
            host_qr::show_qr();
            run_with(*then, output, launcher, invitations)
        }
        #[cfg(target_os = "macos")]
        Action::HostDetach => {
            installed_host::detach(output, invitations).map_err(|error| error.to_string())
        }
        #[cfg(target_os = "linux")]
        Action::HostDetach => linux_host::detach(output, invitations, linux_host::LanFlag::Absent)
            .map_err(|error| error.to_string()),
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        Action::HostDetach => {
            windows_host::detach(output, invitations, windows_host::LanFlag::Absent)
                .map_err(|error| error.to_string())
        }
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        Action::HostDetachedOwner => {
            windows_host::detached_owner(output).map_err(|error| error.to_string())
        }
        #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
        Action::HostDetach | Action::HostDetachedOwner => Err(
            HOST_CATALOG_MISSING.into(),
        ),
    }
}

/// Runs the start that a flag which saves a setting came with, once that setting is saved.
#[cfg(not(any(
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
)))]
fn run_after_lan_flag(
    start: Action,
    output: &mut impl Write,
    launcher: Option<launcher_owner::LauncherOwner>,
    invitations: host_banner::Invitations,
) -> Result<(), String> {
    run_with(start, output, launcher, invitations)
}

/// Runs the start that `--lan` or `--no-lan` came with, once that setting is saved, and
/// the same for the flags that save the choice to keep media inside Tailscale. A
/// Windows start that finds a host, or is turned away, says that nothing changed. After
/// the save that is no longer so, and a host that already runs has gone by the setting:
/// the start is told that the setting was saved, and says only what it did not do. The
/// answers of sign-in startup say nothing of the kind.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn run_after_lan_flag(
    start: Action,
    output: &mut impl Write,
    launcher: Option<launcher_owner::LauncherOwner>,
    invitations: host_banner::Invitations,
) -> Result<(), String> {
    use windows_host::LanFlag::Saved;
    let started = match start {
        // `--qr` wraps the start inside the LAN flag, and the start still saved the setting.
        Action::WithQr(then) => {
            host_qr::show_qr();
            return run_after_lan_flag(*then, output, launcher, invitations);
        }
        Action::HostUp => windows_host::up(output, launcher, Saved),
        Action::HostDetach => {
            update::note_cli();
            windows_host::detach(output, invitations, Saved)
        }
        other => return run_with(other, output, launcher, invitations),
    };
    started.map_err(|error| windows_host::after_lan_flag(error).to_string())
}

/// The same on Linux: a background start that finds a host, or is turned away, says that
/// nothing changed, and after the save that is no longer so.
#[cfg(target_os = "linux")]
fn run_after_lan_flag(
    start: Action,
    output: &mut impl Write,
    launcher: Option<launcher_owner::LauncherOwner>,
    invitations: host_banner::Invitations,
) -> Result<(), String> {
    match start {
        Action::HostDetach => {
            update::note_cli();
            linux_host::detach(output, invitations, linux_host::LanFlag::Saved)
                .map_err(|error| linux_host::after_lan_flag(error).to_string())
        }
        Action::WithQr(then) => {
            host_qr::show_qr();
            run_after_lan_flag(*then, output, launcher, invitations)
        }
        other => run_with(other, output, launcher, invitations),
    }
}

/// A text list for a person at a terminal, shown as it checks. Only a run of `rdx` itself
/// goes here: the interface runs its commands into a buffer of its own.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn live_list(output: &mut impl Write, is_tracked: bool) -> Result<(), String> {
    let (tracked, notice) = list_scope(is_tracked);
    list_live::run(output, &tracked, notice)
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    if let Some(code) = rdx_guest_link::desktop::dispatch_capture_worker() {
        return code;
    }
    let launcher = match launcher_owner::LauncherOwner::capture() {
        Ok(owner) => owner,
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}");
            return ExitCode::FAILURE;
        }
    };
    let action = match parse(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(action) => action,
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}");
            return ExitCode::from(2);
        }
    };
    // The terminal interface draws through its own stdout handle, and the panic hook writes the
    // restore sequences from another thread: holding the lock here would block that restore.
    if let Action::TailscalePolicy(args) = action {
        let code = tailscale_policy_cmd::run(&args);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let outcome = match action {
        Action::Tui => run(action, &mut io::sink(), launcher),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Action::List {
            json: false,
            tracked,
        } if list_live::is_wanted() => live_list(&mut io::stdout().lock(), tracked),
        action => run(action, &mut io::stdout().lock(), launcher),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn a_development_build_names_its_source_revision_in_the_version() {
        assert_eq!(version_line("0.2.0", ""), "rdx 0.2.0");
        assert_eq!(
            version_line("0.2.0", "0123456789ab"),
            "rdx 0.2.0 (development 0123456789ab)"
        );
        let mut output = Vec::new();
        write_version(&mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!(
                "{}\n",
                version_line(env!("CARGO_PKG_VERSION"), SOURCE_REVISION)
            )
        );
    }
    #[test]
    fn json_is_restricted_to_reports() {
        assert_eq!(
            parse(&args(&["--json", "--list"])),
            Ok(Action::List {
                json: true,
                tracked: false
            })
        );
        for values in [
            vec!["--json"],
            vec!["host", "--json"],
            vec!["doctor", "extra"],
            vec!["join", "--listen", "extra"],
        ] {
            assert!(parse(&args(&values)).is_err());
        }
    }
    #[test]
    fn mcp_takes_only_headed() {
        assert_eq!(parse(&args(&["mcp"])), Ok(Action::Mcp { headed: false }));
        assert_eq!(
            parse(&args(&["mcp", "--headed"])),
            Ok(Action::Mcp { headed: true })
        );
        for values in [
            vec!["mcp", "--json"],
            vec!["mcp", "studio"],
            vec!["mcp", ""],
            vec!["mcp", "--headed", "--headed"],
            vec!["mcp", "--headed", "studio"],
            vec!["mcp", "on", "off"],
            vec!["mcp", "--headed", "on"],
            vec!["mcp", "status", "--json"],
            vec!["mcp", "On"],
        ] {
            assert_eq!(parse(&args(&values)), Err(INVALID_ARGUMENTS), "{values:?}");
        }
    }
    /// The email is the one word that may follow `--email`; nothing else is taken, and above
    /// all no password. A device to sign out is the start of its ID, at least eight of its hex
    /// digits, or `--others`; a word that cannot be one is turned away before anything is asked.
    #[test]
    fn auth_takes_login_status_devices_revoke_and_logout() {
        use auth_cmd::{Command, Revoke};
        let email = Some("owner@example.com".to_owned());
        let id = "0A1B2C3D-0000-4000-8000-000000000002";
        for (words, command) in [
            (vec!["auth", "login"], Command::Login { email: None }),
            (
                vec!["auth", "login", "--email", "owner@example.com"],
                Command::Login { email },
            ),
            (vec!["auth", "status"], Command::Status),
            (vec!["auth", "logout"], Command::Logout),
            (vec!["auth", "devices"], Command::Devices),
            (
                vec!["auth", "revoke", "--others"],
                Command::Revoke(Revoke::Others),
            ),
            (
                vec!["auth", "revoke", "0A1b2c3d"],
                Command::Revoke(Revoke::Device("0a1b2c3d".into())),
            ),
            (
                vec!["auth", "revoke", id],
                Command::Revoke(Revoke::Device(id.to_lowercase())),
            ),
        ] {
            assert_eq!(parse(&args(&words)), Ok(Action::Auth(command)));
        }
        for values in [
            vec!["auth"],
            vec!["auth", "login", "--email"],
            vec!["auth", "login", "--email", "--password"],
            vec!["auth", "login", "--password", "secret"],
            vec!["auth", "status", "--json"],
            vec!["auth", "logout", "extra"],
            vec!["auth", "devices", "--json"],
            vec!["auth", "revoke"],
            vec!["auth", "revoke", "--all"],
            vec!["auth", "revoke", "--others", "0a1b2c3d"],
        ] {
            assert_eq!(parse(&args(&values)), Err(auth_cmd::USAGE), "{values:?}");
        }
        let longer = format!("{id}0");
        for id in ["0a1b2c3", "0a1b2c3g", "laptop", longer.as_str()] {
            assert_eq!(
                parse(&args(&["auth", "revoke", id])),
                Err(rdx_words::account::devices::BAD_ID),
                "{id}"
            );
        }
    }
    /// `rdx account` is gone: it is an unknown word like any other, with no pointer to `auth`.
    #[test]
    fn account_is_an_unknown_command() {
        for values in [vec!["account"], vec!["account", "status"]] {
            assert_eq!(parse(&args(&values)), Err(INVALID_ARGUMENTS), "{values:?}");
        }
    }
    /// `host guest list` and `revoke <id>` are routed to the account's links; any other words
    /// after `host guest` are still the flags of a link to mint.
    #[test]
    fn host_guest_list_and_revoke_are_the_accounts_links_and_flags_still_mint() {
        use host_guest::LinksCommand;
        let id = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        assert_eq!(
            parse(&args(&["host", "guest", "list"])),
            Ok(Action::HostGuestLinks(LinksCommand::List))
        );
        assert_eq!(
            parse(&args(&["host", "guest", "revoke", &id.to_lowercase()])),
            Ok(Action::HostGuestLinks(LinksCommand::Revoke {
                id: id.into()
            }))
        );
        assert!(matches!(
            parse(&args(&[
                "host",
                "guest",
                "--page",
                "http://127.0.0.1:9",
                "--splice",
                "ws://127.0.0.1:9",
                "--plan",
                "plan.bin",
                "--seconds",
                "60"
            ])),
            Ok(Action::HostGuest(_))
        ));
        assert_eq!(
            parse(&args(&["host", "guest", "list", "--json"])),
            Err(host_guest::USAGE)
        );
    }
    #[test]
    fn update_installs_or_with_check_only_looks() {
        assert_eq!(
            parse(&args(&["update"])),
            Ok(Action::Update(update::Command::Install))
        );
        assert_eq!(
            parse(&args(&["update", "--check"])),
            Ok(Action::Update(update::Command::Check))
        );
        assert!(HELP.contains("update --check"));
    }

    /// `rdx update --repair` is in help, as the repair a person runs; the form that names the
    /// asking app's process is the app bridge's and is not.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn update_repair_is_in_help_and_the_apps_own_form_is_not() {
        assert_eq!(
            parse(&args(&["update", "--repair"])),
            Ok(Action::Update(update::Command::Repair { for_app: None }))
        );
        assert!(HELP.contains("update --repair"));
        assert!(!HELP.contains("--for-app"));
    }

    #[test]
    fn update_clean_viewers_is_parsed_and_absent_from_help() {
        assert_eq!(
            parse(&args(&["update", "--clean-viewers"])),
            Ok(Action::Update(update::Command::CleanViewers))
        );
        assert!(!HELP.contains("--clean-viewers"));
        assert!(!HELP.contains(update::REOPEN_APP));
        assert_eq!(
            parse(&args(&["update", "--clean-viewers", "extra"])),
            Err(update::USAGE)
        );
    }
    /// A computer after `update` is asked, not this one, and `--check` may stand on either
    /// side of it; a flag the command does not take, and any other extra word, are turned
    /// away as before, and the hidden stages a host hands an update to still parse.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn update_takes_a_computer_with_or_without_check() {
        let remote = |machine: &str, is_check| {
            Ok(Action::Update(update::Command::Remote {
                machine: machine.to_owned(),
                is_check,
            }))
        };
        assert_eq!(parse(&args(&["update", "studio"])), remote("studio", false));
        assert_eq!(
            parse(&args(&["update", "192.0.2.20", "--check"])),
            remote("192.0.2.20", true)
        );
        assert_eq!(
            parse(&args(&["update", "--check", "studio"])),
            remote("studio", true)
        );
        let instance = "a".repeat(64);
        for words in [
            vec!["update", "--force"],
            vec!["update", "studio", "extra"],
            vec!["update", "--check", "--check"],
            vec!["update", "studio", "--check", "extra"],
            vec!["update", "--for-host"],
            vec!["update", "--for-host", instance.as_str()],
        ] {
            assert_eq!(parse(&args(&words)), Err(update::USAGE), "{words:?}");
        }
        assert!(matches!(
            parse(&args(&["update", "--for-host", &instance, "0.2.0", "-"])),
            Ok(Action::Update(update::Command::ForHost { .. }))
        ));
        assert!(HELP.contains("update <machine> --check"));
    }
    #[test]
    fn firewall_allowance_is_an_explicit_host_command() {
        assert_eq!(
            parse(&args(&["host", "allow-firewall"])),
            Ok(Action::HostAllowFirewall)
        );
        assert!(parse(&args(&["host", "allow-firewall", "--yes"])).is_err());
        #[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
        {
            let mut output = Vec::new();
            let error = run(Action::HostAllowFirewall, &mut output, None).unwrap_err();
            assert!(error.contains("No firewall rules changed"));
        }
    }

    #[test]
    fn host_access_is_a_host_command_of_its_own_and_help_lists_it_where_this_build_hosts() {
        use host_access::Command;
        let access = |words: &[&str]| parse(&args(&[&["host", "access"], words].concat()));
        assert_eq!(access(&[]), Ok(Action::HostAccess(Command::Show)));
        assert_eq!(
            access(&["snippet"]),
            Ok(Action::HostAccess(Command::SnippetDevices))
        );
        assert!(access(&["--detach"]).is_err());
        // A start mode never takes the word, so nothing is started by a mistyped one.
        for words in [
            vec!["host", "--detach", "access"],
            vec!["host", "up", "access"],
        ] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        for line in [
            "  host access       Show who may",
            "  host access snippet <device>  ",
            "  host access --wait <device>   ",
        ] {
            assert_eq!(help.contains(line), CAN_HOST, "{line:?}:\n{help}");
        }
    }

    #[test]
    fn startup_commands_parse_without_accepting_unattended_alone() {
        assert_eq!(
            parse(&args(&["host", "--install"])),
            Ok(Action::HostInstall)
        );
        assert_eq!(
            parse(&args(&["host", "up", "--install"])),
            Ok(Action::HostInstall)
        );
        assert_eq!(
            parse(&args(&["host", "down", "--uninstall"])),
            Ok(Action::HostUninstall)
        );
        assert!(parse(&args(&["host", "up", "--unattended"])).is_err());
        assert!(parse(&args(&["host", "down", "--install"])).is_err());
        assert!(parse(&args(&["host", "reset", "--force"])).is_err());
    }

    #[test]
    fn detach_daemon_and_removal_map_to_host_lifecycle_actions() {
        for (words, expected) in [
            (vec!["host", "--detach"], Action::HostDetach),
            (vec!["host", "up", "--detach"], Action::HostDetach),
            (vec!["host", "--daemon"], Action::HostInstall),
            (vec!["host", "up", "--daemon"], Action::HostInstall),
            (vec!["host", "--detach", "--daemon"], Action::HostInstall),
            (vec!["host", "--daemon-remove"], Action::HostUninstall),
            (
                vec!["host", "down", "--daemon-remove"],
                Action::HostUninstall,
            ),
            (vec!["host", "down"], Action::HostDown),
            (vec!["host"], Action::HostUp),
            (vec!["host", "--daemon", "--unattended"], Action::Planned),
            (
                vec!["host", "--daemon", "--elevated"],
                Action::HostInstallElevated(true),
            ),
            (
                vec!["host", "--install", "--no-elevated"],
                Action::HostInstallElevated(false),
            ),
        ] {
            assert_eq!(parse(&args(&words)), Ok(expected), "{words:?}");
        }
        for words in [
            vec!["host", "down", "--detach"],
            vec!["host", "down", "--daemon"],
            vec!["host", "up", "--daemon-remove"],
        ] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
    }

    #[test]
    fn host_start_flags_wrap_the_start_mode() {
        assert_eq!(
            parse(&args(&["host", "--detach", "--no-lan", "--qr"])),
            Ok(Action::LanHosting {
                enabled: false,
                then: Box::new(Action::WithQr(Box::new(Action::HostDetach))),
            })
        );
    }

    /// The flag that saves the media route setting wraps the start outermost, around the
    /// one that saves the LAN hosting choice, so both are saved before one start. A start
    /// that this build turns away under them is still found, so that nothing is saved for
    /// it, and the launcher is kept or let go by the start alone.
    #[test]
    fn the_media_route_flag_wraps_the_start_around_the_lan_flag() {
        let media = |enabled, then| Action::MediaInsideTailscale {
            enabled,
            then: Box::new(then),
        };
        let lan_off = |then| Action::LanHosting {
            enabled: false,
            then: Box::new(then),
        };
        let with_qr = Action::WithQr(Box::new(Action::HostDetach));
        for (words, expected) in [
            (
                vec!["host", "--media-inside-tailscale"],
                media(true, Action::HostUp),
            ),
            (
                vec!["host", "up", "--no-lan", "--no-media-inside-tailscale"],
                media(false, lan_off(Action::HostUp)),
            ),
            (
                vec![
                    "host",
                    "--detach",
                    "--media-inside-tailscale",
                    "--qr",
                    "--no-lan",
                ],
                media(true, lan_off(with_qr)),
            ),
        ] {
            assert_eq!(parse(&args(&words)), Ok(expected), "{words:?}");
        }
        let foreground = parse(&args(&["host", "up", "--media-inside-tailscale", "--lan"]));
        assert!(keeps_launcher(&foreground.unwrap()));
        let background = parse(&args(&["host", "--daemon", "--media-inside-tailscale"]));
        assert!(!keeps_launcher(&background.unwrap()));
        // A Windows build without a host catalog starts no host: the start under both flags
        // is the one that is judged.
        let qr = Action::LanHosting {
            enabled: true,
            then: Box::new(Action::WithQr(Box::new(Action::HostUp))),
        };
        let can_host = cfg!(not(all(
            target_os = "windows",
            not(feature = "windows-host-catalog")
        )));
        assert_eq!(is_start_available(&qr), can_host);
    }

    /// The flag that saves the sound setting wraps the start outermost, around the media
    /// route flag and the LAN hosting flag, so that a build with no sound setting turns the
    /// start away before the others saved anything. A start that this build turns away
    /// under all three is still found, and the launcher is kept or let go by the start
    /// alone.
    #[test]
    fn the_audio_flag_wraps_the_start_outermost() {
        let sound = |enabled, then| Action::SoundSharing {
            enabled,
            then: Box::new(then),
        };
        let media = |then| Action::MediaInsideTailscale {
            enabled: true,
            then: Box::new(then),
        };
        let lan_off = |then| Action::LanHosting {
            enabled: false,
            then: Box::new(then),
        };
        let with_qr = Action::WithQr(Box::new(Action::HostDetach));
        for (words, expected) in [
            (vec!["host", "--audio"], sound(true, Action::HostUp)),
            (
                vec!["host", "up", "--no-audio", "--no-lan"],
                sound(false, lan_off(Action::HostUp)),
            ),
            (
                vec![
                    "host",
                    "--detach",
                    "--media-inside-tailscale",
                    "--no-lan",
                    "--audio",
                    "--qr",
                ],
                sound(true, media(lan_off(with_qr))),
            ),
            (
                vec!["host", "--daemon", "--no-audio"],
                sound(false, Action::HostInstall),
            ),
        ] {
            assert_eq!(parse(&args(&words)), Ok(expected), "{words:?}");
        }
        let foreground = parse(&args(&["host", "up", "--no-audio", "--lan"]));
        assert!(keeps_launcher(&foreground.unwrap()));
        let background = parse(&args(&["host", "--daemon", "--audio"]));
        assert!(!keeps_launcher(&background.unwrap()));
        // A Windows build without a host catalog starts no host: the start under all three
        // flags is the one judged.
        let qr = sound(
            true,
            media(lan_off(Action::WithQr(Box::new(Action::HostUp)))),
        );
        let can_host = cfg!(not(all(
            target_os = "windows",
            not(feature = "windows-host-catalog")
        )));
        assert_eq!(is_start_available(&qr), can_host);
    }

    /// `host audio` alone is the view, and only `on|off` saves. No start mode takes the
    /// words, so nothing is started by a mistyped one. Help lists the command only where a
    /// host has the setting: on macOS and Linux, and in a Windows build that can host.
    #[test]
    fn host_audio_takes_on_or_off_or_nothing_and_help_lists_it_where_a_host_has_it() {
        use host_audio::Command::{Set, Show};
        let audio = |words: &[&str]| parse(&args(&[&["host", "audio"], words].concat()));
        for (words, expected) in [
            (vec![], Show),
            (vec!["on"], Set { enabled: true }),
            (vec!["off"], Set { enabled: false }),
        ] {
            assert_eq!(audio(&words), Ok(Action::HostAudio(expected)), "{words:?}");
        }
        for words in [
            vec!["maybe"],
            vec!["on", "off"],
            vec!["--no-audio"],
            vec!["On"],
        ] {
            assert_eq!(audio(&words), Err(host_audio::USAGE), "{words:?}");
        }
        for words in [
            vec!["host", "up", "audio", "off"],
            vec!["host", "--audio", "audio"],
        ] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        for line in [
            "  host audio        Show whether this computer shares its sound",
            "  host audio on|off  ",
            "  host up --no-audio  ",
        ] {
            let has_setting = cfg!(any(
                target_os = "macos",
                target_os = "linux",
                all(target_os = "windows", feature = "windows-host-catalog")
            ));
            assert_eq!(help.contains(line), has_setting, "{line:?}:\n{help}");
        }
    }

    /// `host p2p` alone is the view, and only `on|off` saves. No start mode takes the words,
    /// so nothing is started by a mistyped one. Help lists the command only where a host has
    /// the setting: on macOS and in a Windows build that can host.
    #[test]
    fn host_p2p_takes_on_or_off_or_nothing_and_help_lists_it_where_a_host_has_it() {
        use host_p2p::Command::{Set, Show};
        let p2p = |words: &[&str]| parse(&args(&[&["host", "p2p"], words].concat()));
        for (words, expected) in [
            (vec![], Show),
            (vec!["on"], Set { enabled: true }),
            (vec!["off"], Set { enabled: false }),
        ] {
            assert_eq!(p2p(&words), Ok(Action::HostP2p(expected)), "{words:?}");
        }
        for words in [vec!["maybe"], vec!["on", "off"], vec!["On"]] {
            assert_eq!(p2p(&words), Err(host_p2p::USAGE), "{words:?}");
        }
        for words in [
            vec!["host", "up", "p2p", "on"],
            vec!["host", "up", "p2p", "off"],
        ] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        let has_setting = cfg!(any(
            target_os = "macos",
            all(target_os = "windows", feature = "windows-host-catalog")
        ));
        for line in ["  host p2p          ", "  host p2p on|off   "] {
            assert_eq!(help.contains(line), has_setting, "{line:?}:\n{help}");
        }
    }

    /// `host media` alone is the view, and only `inside-tailscale on|off` saves. No start
    /// mode takes the words, so nothing is started by a mistyped one.
    #[test]
    fn host_media_takes_its_two_switches_or_nothing_and_help_lists_it_where_a_host_has_it() {
        use host_media::Command::{InsideTailscale, Show};
        let media = |words: &[&str]| parse(&args(&[&["host", "media"], words].concat()));
        for (words, expected) in [
            (vec![], Show),
            (
                vec!["inside-tailscale", "on"],
                InsideTailscale { enabled: true },
            ),
            (
                vec!["inside-tailscale", "off"],
                InsideTailscale { enabled: false },
            ),
        ] {
            assert_eq!(media(&words), Ok(Action::HostMedia(expected)), "{words:?}");
        }
        for words in [
            vec!["on"],
            vec!["inside-tailscale"],
            vec!["inside-tailscale", "maybe"],
            vec!["inside-tailscale", "on", "off"],
            vec!["--media-inside-tailscale"],
        ] {
            assert_eq!(media(&words), Err(host_media::USAGE), "{words:?}");
        }
        for words in [
            vec!["host", "up", "media", "inside-tailscale", "on"],
            vec!["host", "--media-inside-tailscale", "media"],
        ] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        let has_setting = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ));
        for line in [
            "  host media        Show whether media stays inside Tailscale",
            "  host media inside-tailscale on|off  ",
        ] {
            assert_eq!(help.contains(line), has_setting, "{line:?}:\n{help}");
        }
    }

    /// `host lan` alone is the view. The words of the removed LAN access command are
    /// answered with the usage like any other word the command does not take.
    #[test]
    fn host_lan_takes_on_or_off_or_nothing_and_help_lists_it_where_this_build_hosts() {
        use host_lan::Command::{Hosting, ResetAttempts, Show};
        let lan = |words: &[&str]| parse(&args(&[&["host", "lan"], words].concat()));
        for (words, expected) in [
            (vec![], Show),
            (vec!["on"], Hosting { enabled: true }),
            (vec!["off"], Hosting { enabled: false }),
            (vec!["reset-attempts"], ResetAttempts),
        ] {
            assert_eq!(lan(&words), Ok(Action::HostLan(expected)), "{words:?}");
        }
        for words in [
            vec!["maybe"],
            vec!["on", "off"],
            vec!["reset-attempts", "--yes"],
            vec!["--no-lan"],
            vec!["access", "all", "--yes"],
            vec!["access", "code"],
        ] {
            assert_eq!(lan(&words), Err(host_lan::USAGE), "{words:?}");
        }
        // A start mode never takes the word, so nothing is started by a mistyped one.
        for words in [
            vec!["host", "up", "lan", "off"],
            vec!["host", "--lan", "lan"],
        ] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        for line in [
            "  host lan          Show LAN hosting, saved and in the running host\n",
            "  host lan on|off   Turn LAN hosting on or off",
            "  host lan reset-attempts  ",
            "  host up --no-lan  Host on Tailscale only",
        ] {
            assert_eq!(help.contains(line), CAN_HOST, "{line:?}:\n{help}");
        }
    }

    /// `--lan` and `--no-lan` save the setting before the start they came with. A start
    /// that this build turns away says that nothing changed, so nothing is saved for it.
    /// A save prints its line before anything else, and one that failed answers with that
    /// failure, so a start that was turned away with nothing printed saved nothing.
    ///
    /// The flag each start comes with is the one that says what is saved already: were it
    /// saved after all, nothing would change for a host that runs on the PC under test. A
    /// build that can host goes on to start one for these words, which no test does.
    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    #[test]
    fn a_lan_flag_saves_nothing_before_a_start_that_this_build_turns_away() {
        let is_on = rdx_session::lan::hosting::installed().allows_lan();
        let flag = if is_on { "--lan" } else { "--no-lan" };
        // `--qr` changes only how a code is shown, so it is turned away for the same reason.
        let without_catalog = [
            (vec!["host", "up", flag], HOST_CATALOG_MISSING),
            (vec!["host", "--detach", flag], HOST_CATALOG_MISSING),
            (vec!["host", "--daemon", flag], STARTUP_CATALOG_MISSING),
            (vec!["host", "up", flag, "--qr"], HOST_CATALOG_MISSING),
            (vec!["host", "--detach", flag, "--qr"], HOST_CATALOG_MISSING),
            (
                vec!["host", "--daemon", flag, "--qr"],
                STARTUP_CATALOG_MISSING,
            ),
        ];
        for (words, refusal) in without_catalog {
            let start = parse(&args(&words)).unwrap();
            assert!(matches!(start, Action::LanHosting { .. }), "{words:?}");
            let mut output = Vec::new();
            let answered = run(start, &mut output, None);
            assert_eq!(answered, Err(refusal.to_owned()), "{words:?}");
            let printed = String::from_utf8_lossy(&output);
            assert!(output.is_empty(), "{words:?} printed {printed}");
        }
    }

    #[test]
    fn devices_and_its_alias_take_the_same_words_and_help_lists_them_everywhere() {
        for command in ["devices", "pairings"] {
            assert_eq!(
                parse(&args(&[command, "name", "A1B2", "Büro", "Mac"])),
                Ok(Action::Devices(devices::Command::Name {
                    id: "a1b2".into(),
                    name: Some("Büro Mac".into()),
                }))
            );
            assert_eq!(
                parse(&args(&[command, "name", "a1b2", "--clear"])),
                Ok(Action::Devices(devices::Command::Name {
                    id: "a1b2".into(),
                    name: None,
                }))
            );
            assert!(parse(&args(&[command, "name", "a1b2"])).is_err());
            assert_eq!(
                parse(&args(&[command, "share-name", "off"])),
                Ok(Action::Devices(devices::Command::ShareName {
                    share: Some(false)
                }))
            );
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        for line in [
            "  devices [--json]  List saved LAN pairings on this computer\n",
            "  devices forget <id>  Stop a paired LAN device from connecting\n",
            "  devices name <id> <name>  Name a saved pairing on this computer (--clear removes the name)\n",
        ] {
            assert!(help.contains(line), "{line:?} missing:\n{help}");
        }
        // Listed where a join can report the name: a Windows build without the app catalog
        // joins no LAN host, so the setting has nothing to change there.
        let reports_a_name = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-app-catalog")
        ));
        let share_name = "  devices share-name [on|off]  Show or set whether the LAN hosts this computer joins are told its name\n";
        assert_eq!(help.contains(share_name), reports_a_name, "{help}");
    }

    /// `viewer` alone shows, a switch alone shows it, and a switch with `on` or `off` saves
    /// it; help lists them where a build joins from a computer that can have the app.
    #[test]
    fn viewer_takes_two_switches_and_help_lists_them_where_the_app_can_be() {
        use viewer_settings_cmd::Command::{InsideTailscale, Show, Swap};
        let viewer = |words: &[&str]| parse(&args(&[&["viewer"], words].concat()));
        for (words, expected) in [
            (vec![], Show),
            (vec!["swap"], Swap(None)),
            (vec!["swap", "off"], Swap(Some(false))),
            (vec!["inside-tailscale", "on"], InsideTailscale(Some(true))),
        ] {
            assert_eq!(viewer(&words), Ok(Action::Viewer(expected)), "{words:?}");
        }
        assert_eq!(viewer(&["swap", "maybe"]), Err(viewer_settings_cmd::USAGE));
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        let line = "  viewer swap on|off  Save whether Control and Command trade places in the RDX app's sessions\n";
        // On Linux the app is had by channel and catalog at run time, and a development build
        // (which this test runs) has it.
        let has_app = cfg!(any(
            target_os = "macos",
            all(target_os = "windows", feature = "windows-app-catalog")
        )) || (cfg!(target_os = "linux") && crate::component::has_app());
        assert_eq!(help.contains(line), has_app, "{help}");
    }

    /// `quality` is a command of its own that the parser hands its words to, and help lists
    /// it where a build joins from a computer that can have the app.
    #[test]
    fn quality_takes_its_own_words_and_help_lists_it_where_the_app_can_be() {
        use quality_cmd::{Command, Target};
        let quality = |words: &[&str]| parse(&args(&[&["quality"], words].concat()));
        assert_eq!(
            quality(&[]),
            Ok(Action::Quality(Command::Show { json: false }))
        );
        assert_eq!(
            quality(&["reset", "--all"]),
            Ok(Action::Quality(Command::Reset(Target::All)))
        );
        assert_eq!(quality(&["reset"]), Err(quality_cmd::USAGE));
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        let line = "  quality reset <device>|--all  Forget one device's remembered quality settings, or every device's\n";
        let has_app = cfg!(any(
            target_os = "macos",
            all(target_os = "windows", feature = "windows-app-catalog")
        )) || (cfg!(target_os = "linux") && crate::component::has_app());
        assert_eq!(help.contains(line), has_app, "{help}");
    }

    #[test]
    fn tui_takes_no_arguments() {
        assert_eq!(parse(&args(&["tui"])), Ok(Action::Tui));
        for values in [
            vec!["tui", "--json"],
            vec!["tui", "extra"],
            vec!["tui", "--help"],
            vec!["--tui"],
        ] {
            assert!(parse(&args(&values)).is_err(), "{values:?}");
        }
    }

    /// Every build that can host lists the command; a Windows build without a host catalog
    /// starts no host to serve a link, and leaves it out rather than name a command that does
    /// not host there.
    #[test]
    fn help_lists_guest_links_where_this_build_can_host() {
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        if !cfg!(target_os = "windows") || cfg!(feature = "windows-host-catalog") {
            assert!(help.contains("  host guest        Mint a guest link"));
            assert!(help.contains("  host guest list   Show your guest links"));
            assert!(help.contains("  host guest revoke <id>  Revoke a guest link"));
        } else {
            assert!(!help.contains("host guest"));
        }
    }

    #[test]
    fn help_lists_tui_on_every_platform() {
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains("  tui               Open the terminal interface"));
    }

    #[test]
    fn only_terminal_bound_commands_keep_the_launcher() {
        for words in [
            vec!["host"],
            vec!["host", "up", "--no-lan"],
            vec!["host", "up", "--qr", "--lan"],
            vec!["join", "--listen"],
            vec!["join", "example"],
            vec!["tui"],
        ] {
            assert!(keeps_launcher(&parse(&args(&words)).unwrap()), "{words:?}");
        }
        for words in [
            vec!["host", "--detach"],
            vec!["host", "--detach", "--no-lan"],
            vec!["host", "--daemon"],
            vec!["host", "--daemon", "--qr"],
            vec!["host", "down"],
            vec!["list"],
        ] {
            assert!(!keeps_launcher(&parse(&args(&words)).unwrap()), "{words:?}");
        }
    }

    #[test]
    fn no_arguments_print_a_short_summary_and_list_is_an_alias() {
        assert_eq!(parse(&[]), Ok(Action::Summary));
        assert_eq!(parse(&args(&["help"])), Ok(Action::Help));
        let list = |json, tracked| Ok(Action::List { json, tracked });
        assert_eq!(parse(&args(&["list"])), list(false, false));
        assert_eq!(parse(&args(&["list", "--json"])), list(true, false));
        let text = summary();
        assert!(text.starts_with("RDX "));
        assert!(text.lines().count() <= 10);
        assert!(text.contains("rdx list"));
        assert!(text.contains("rdx --help"));
        assert_eq!(text.contains("rdx host --daemon"), CAN_HOST);
        assert_eq!(text.contains("rdx join <target>"), CAN_JOIN);
    }

    #[test]
    fn list_takes_tracked_and_json_once_each_in_either_order_and_help_names_the_flag() {
        let list = |json, tracked| Ok(Action::List { json, tracked });
        for command in ["list", "--list"] {
            assert_eq!(parse(&args(&[command, "--tracked"])), list(false, true));
            assert_eq!(
                parse(&args(&[command, "--tracked", "--json"])),
                list(true, true)
            );
            assert_eq!(
                parse(&args(&[command, "--json", "--tracked"])),
                list(true, true)
            );
            for extra in ["--tracked", "--json", "--all", "studio"] {
                let words = [command, "--tracked", "--json", extra];
                assert!(parse(&args(&words)).is_err(), "{words:?}");
            }
        }
        for words in [vec!["--tracked"], vec!["--tracked", "--list"]] {
            assert!(parse(&args(&words)).is_err(), "{words:?}");
        }
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains("  list --tracked    List only the tracked Tailscale machines"));
    }

    #[test]
    fn help_explains_detach_versus_daemon() {
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains("host --daemon-remove"));
        if CAN_HOST {
            assert!(help.contains(
                "host --detach     Host in the background until you sign out or restart\n"
            ));
            assert!(!help.contains("Background hosting without sign-in startup"));
        }
        if cfg!(any(target_os = "macos", target_os = "windows")) && CAN_HOST {
            assert!(help.contains("survives restarts"));
        }
        if cfg!(target_os = "macos") {
            assert!(!help.contains("Linux"));
            assert!(!help.contains("Planned"));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn help_names_the_control_permission_as_the_shared_words_do() {
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        let line = help
            .lines()
            .find(|line| line.trim_start().starts_with("host permissions"))
            .expect("help lists host permissions");
        assert!(line.contains(rdx_words::mac_settings::ControlPane::Either.name()));
    }

    #[test]
    fn empty_list_says_how_to_find_a_host() {
        let mut output = Vec::new();
        write_device_list_rows(
            &mut output,
            discovery::DeviceListReport {
                schema_version: 2,
                devices: Vec::new(),
                warnings: Vec::new(),
            },
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("run rdx host"));
        assert!(text.contains("rdx join 192.0.2.20"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn host_reset_parses_as_its_own_command() {
        assert_eq!(parse(&args(&["host", "reset"])), Ok(Action::HostReset));
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        assert!(String::from_utf8(help).unwrap().contains("host reset"));
    }

    /// Doctor's note on a Mac names the pane that Mac shows.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_permissions_note_names_the_pane_this_mac_shows() {
        use rdx_words::mac_settings::ControlPane;
        let said = permissions_note(ControlPane::DeviceControl);
        assert!(
            said.starts_with("Screen capture and Device Control and Data Access can only be"),
            "{said}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn host_permissions_parses_as_its_own_command_and_takes_no_words() {
        assert_eq!(
            parse(&args(&["host", "permissions"])),
            Ok(Action::HostPermissions)
        );
        assert!(parse(&args(&["host", "permissions", "--yes"])).is_err());
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        assert!(String::from_utf8(help)
            .unwrap()
            .contains("host permissions"));
    }

    /// Only macOS has a host that keeps a permission window: elsewhere the words are not a
    /// command at all.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn host_permissions_is_no_command_off_macos() {
        assert!(parse(&args(&["host", "permissions"])).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_help_advertises_user_session_startup() {
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains("enable startup at user sign-in"));
        assert!(help
            .contains("GNOME X11 or Wayland session for background hosting and sign-in startup"));
        // The sound setting is Linux's too.
        assert!(help.contains("  host audio on|off  Share this computer's sound with viewers"));
        assert_eq!(doctor().capabilities["host"], Availability::Unknown);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_host_capability_matches_compiled_catalog() {
        let expected = if cfg!(feature = "windows-host-catalog") {
            Availability::Unknown
        } else {
            Availability::NotImplemented
        };
        assert_eq!(doctor().capabilities["host"], expected);
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        assert_eq!(
            help.contains("host              Host in this terminal until Ctrl+C"),
            cfg!(feature = "windows-host-catalog")
        );
        assert_eq!(
            help.contains("host allow-firewall"),
            cfg!(feature = "windows-host-catalog")
        );
        assert!(!help.contains("view-only hosting"));
        for flag in ["host --detach", "host --daemon "] {
            assert_eq!(
                help.contains(flag),
                cfg!(feature = "windows-host-catalog"),
                "{flag}"
            );
        }
        assert!(help.contains("host --daemon-remove"));
        assert!(!help.contains("schema"));
        assert!(!help.contains("Schema"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_help_advertises_listening_with_a_viewer_catalog() {
        let mut help = Vec::new();
        write_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();
        assert_eq!(
            help.contains("join --listen     Wait for newly available Tailscale and LAN hosts"),
            cfg!(feature = "windows-app-catalog")
        );
        assert!(!help.contains("still in development"));
    }

    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    #[test]
    fn windows_install_without_catalog_rejects_without_mutation() {
        let error = run(Action::HostInstall, &mut Vec::new(), None).unwrap_err();
        assert!(error.contains("no trusted host catalog was compiled"));
        assert!(error.contains("No startup changes were made"));
    }

    /// A Linux background start that finds no desktop session to capture is turned away
    /// before any flag saves its setting: the sound, media route and LAN hosting flags are
    /// saved only for a start this build makes, so outside a desktop session (as in a test
    /// run) the background start's own refusal comes first and nothing is saved.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_saves_no_setting_for_a_start_it_refuses() {
        if linux_startup::background_session().is_ok() {
            return;
        }
        for words in [
            &["host", "--detach", "--qr", "--media-inside-tailscale"][..],
            &["host", "--detach", "--no-audio"],
            &["host", "--detach", "--no-lan", "--no-audio", "--qr"],
        ] {
            let mut printed = Vec::new();
            let answered = run(parse(&args(words)).unwrap(), &mut printed, None).unwrap_err();
            assert!(
                answered.starts_with("Background hosting must start from"),
                "{words:?}: {answered}"
            );
            assert!(
                !String::from_utf8(printed).unwrap().contains("Saved"),
                "{words:?}"
            );
        }
    }

    /// Only a background start this build makes saves the CLI the host hands updates to, and
    /// it does so where the start runs: never a start this build turns away (which a test of
    /// that refusal would otherwise save as the installed host's CLI), a flag that wraps a
    /// start, or a host a terminal holds.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn only_a_background_start_this_build_makes_saves_its_cli() {
        let can_host = cfg!(not(all(
            target_os = "windows",
            not(feature = "windows-host-catalog")
        )));
        assert_eq!(notes_cli(&Action::HostDetach), can_host);
        assert_eq!(notes_cli(&Action::HostInstall), can_host);
        assert_eq!(
            notes_cli(&Action::HostInstallElevated(true)),
            cfg!(all(target_os = "windows", feature = "windows-host-catalog"))
        );
        for words in [
            &["host", "--detach", "--no-audio"][..],
            &["host", "--daemon", "--lan"],
            &["host", "--detach", "--qr"],
            &["host"],
            &["host", "down"],
        ] {
            let action = parse(&args(words)).unwrap();
            assert!(!notes_cli(&action), "{words:?}");
        }
    }

    /// macOS and Linux hosts have no administrator rights to choose: the start is refused
    /// before a setting flag that came with it saves anything.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn elevation_is_refused_off_windows_before_any_setting_is_saved() {
        let start = parse(&args(&["host", "--daemon", "--no-lan", "--elevated"])).unwrap();
        assert!(!is_start_available(&start));
        assert_eq!(
            run(Action::HostInstallElevated(true), &mut Vec::new(), None),
            Err(rdx_words::host::ELEVATED_WINDOWS_ONLY.to_owned())
        );
    }

    #[test]
    fn planned_commands_fail_without_side_effects() {
        assert!(run(
            parse(&args(&["host", "up", "--install", "--unattended"])).unwrap(),
            &mut Vec::new(),
            None
        )
        .unwrap_err()
        .starts_with("not_implemented"));
    }

    #[test]
    fn list_output_includes_empty_list_warning() {
        let mut output = Vec::new();
        let report = discovery::DeviceListReport {
            schema_version: 2,
            devices: Vec::new(),
            warnings: vec!["Tailscale is not running; device status is unknown.".to_string()],
        };
        assert!(write_device_list_rows(&mut output, report).is_ok());
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("No known devices."));
        assert!(text.contains("Tailscale is not running; device status is unknown."));
    }

    /// `rdx list --tracked` with nothing to go by scans every machine, and says so in place
    /// of a list that would read as the tracked ones: when no machine is tracked, and when
    /// the tracked machines cannot be read. That a plain `rdx list` reads none of it is held
    /// where the command runs (`tests/cli.rs`).
    #[test]
    fn a_tracked_list_says_when_it_has_no_tracked_machines_to_go_by() {
        use tracked_devices::{Change, Tracked, UNREADABLE};
        let (scanned, said) = tracked_scope(Ok(Tracked::default()));
        assert!(scanned.is_empty());
        let nothing = "No machines are tracked, so every machine was scanned.";
        assert!(said.is_some_and(|said| said.starts_with(nothing)));
        let (scanned, said) = tracked_scope(Err(UNREADABLE));
        assert!(scanned.is_empty());
        let unreadable = "Tracked machines could not be read, so every machine is scanned.";
        assert!(said.is_some_and(|said| said.starts_with(unreadable)));
        let mut tracked = Tracked::default();
        let studio = Change::Add {
            node: "studio-fixture".into(),
            name: "Studio".into(),
        };
        tracked.apply(&studio).unwrap();
        let (scanned, said) = tracked_scope(Ok(tracked));
        assert!(scanned.contains("studio-fixture") && said.is_none());
    }

    /// Doctor reads Tailscale through the program the host on this computer asks. Where RDX
    /// asks none, doctor says which of the two it is and why, in the words `rdx list` and
    /// `rdx host access` say it in, with the host's own line about a program it refuses:
    /// "not installed" would send a person looking for an install that is there. A program
    /// that was asked reads as it did before.
    #[test]
    fn doctor_says_why_no_tailscale_is_asked_and_reads_as_before_where_one_is() {
        use discovery::{NoProgram, TailscaleReport, TailscaleState};
        const NOT_FOUND: &str = "RDX finds no Tailscale program where it looks for one, so it lists and joins no Tailscale devices, and a host that starts now lets nobody in over Tailscale.";
        const NOT_ASKED: &str = "RDX found a Tailscale program where it looks for one and does not ask it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";
        const LINE: &str = "RDX does not use /usr/local/bin/tailscale: the program belongs to another account. Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";
        let reported = |state, no_program| {
            let mut report = doctor();
            let read = TailscaleReport {
                state,
                no_program,
                source: None,
                facts: None,
                prefs: None,
                grants: None,
            };
            record_tailscale(&mut report, read);
            let (mut text, mut json) = (Vec::new(), Vec::new());
            write_doctor_report(&mut text, &report, false).unwrap();
            write_doctor_report(&mut json, &report, true).unwrap();
            let text = String::from_utf8(text).unwrap();
            let line = text.lines().find(|line| line.starts_with("Tailscale: "));
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            (line.unwrap().to_owned(), json)
        };
        let (line, json) = reported(TailscaleState::NotFound, Some(NoProgram::NotFound));
        assert_eq!(line, format!("Tailscale: {NOT_FOUND}"));
        assert_eq!(json["tailscale"], "not_installed");
        assert_eq!(json["tailscale_note"], NOT_FOUND);
        assert_eq!(json["integrations"]["tailscale"], "unavailable");
        let refused = NoProgram::Refused(LINE.into());
        let (line, json) = reported(TailscaleState::Refused, Some(refused));
        assert_eq!(line, format!("Tailscale: {NOT_ASKED} {LINE}"));
        assert_eq!(json["tailscale"], "refused");
        assert_eq!(json["tailscale_note"], format!("{NOT_ASKED} {LINE}"));
        assert_eq!(json["integrations"]["tailscale"], "unavailable");
        // The local Tailscale's own endpoint that is not used is no program that was found.
        const NOT_USED: &str = "RDX found the local Tailscale's own endpoint and does not use it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";
        const ENDPOINT: &str = "RDX does not use the local Tailscale's own endpoint: it belongs to an account that is not the system's. Tailscale stays unavailable until that is corrected.";
        let unused = NoProgram::Endpoint(ENDPOINT.into());
        let (line, json) = reported(TailscaleState::EndpointRefused, Some(unused));
        assert_eq!(line, format!("Tailscale: {NOT_USED} {ENDPOINT}"));
        assert_eq!(json["tailscale"], "endpoint_refused");
        assert_eq!(json["tailscale_note"], format!("{NOT_USED} {ENDPOINT}"));
        assert_eq!(json["integrations"]["tailscale"], "unavailable");
        for (state, words, integration) in [
            (TailscaleState::Running, "running", "available"),
            (
                TailscaleState::NotRunning,
                "installed but not running",
                "unavailable",
            ),
            (
                TailscaleState::Unknown,
                "installed; daemon state could not be read",
                "unknown",
            ),
        ] {
            let (line, json) = reported(state, None);
            assert_eq!(line, format!("Tailscale: {words}"));
            assert!(json.get("tailscale_note").is_none(), "{words}");
            assert_eq!(json["integrations"]["tailscale"], integration);
        }
    }

    /// Doctor says what the status it read establishes, after the state line and in the
    /// design's order: how Tailscale is asked, why it cannot work here, how it reaches the
    /// other devices, then the host. A report that read none of it says none of it, and the
    /// keys it had are unchanged.
    #[test]
    fn doctor_says_what_the_status_and_the_host_establish_and_nothing_it_did_not_read() {
        use discovery::{TailscaleReport, TailscaleState};
        use local_facts::{Cause, Facts, Routes};
        use rdx_session::TailscaleSource;
        let facts = Facts {
            causes: vec![Cause::KeyExpired, Cause::Tagged],
            routes: Some(Routes {
                direct: 2,
                relayed: 1,
                regions: vec!["fra".into()],
                ..Routes::default()
            }),
        };
        let read = TailscaleReport {
            state: TailscaleState::Running,
            no_program: None,
            source: Some(TailscaleSource::Api),
            facts: Some(facts),
            prefs: None,
            grants: None,
        };
        let mut report = doctor();
        record_tailscale(&mut report, read);
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            use host_access::rule::Standing;
            report.host = Some(doctor_host::HostReport::of(Standing::Older));
        }
        let (mut text, mut json) = (Vec::new(), Vec::new());
        write_doctor_report(&mut text, &report, false).unwrap();
        write_doctor_report(&mut json, &report, true).unwrap();
        let text = String::from_utf8(text).unwrap();
        let said: Vec<&str> = text
            .lines()
            .filter(|line| {
                ["Tailscale", "Running host"]
                    .iter()
                    .any(|start| line.starts_with(start))
            })
            .collect();
        let mut expected = vec![
            "Tailscale: running",
            "Tailscale source: Tailscale is asked through its local API.",
            "Tailscale note: This computer's Tailscale key has expired.",
            "Tailscale note: This computer is a tagged Tailscale device, so no RDX host lets it in and it lets nobody in.",
            "Tailscale routes to your other devices: 2 connected directly, 1 relayed through Tailscale (fra).",
        ];
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        expected.extend([
            "Running host: The host running now is an older RDX and admits every device on your Tailscale account until it restarts with this version.",
            "Running host: Tailscale access after that: only devices granted RDX access in the Tailscale admin console.",
        ]);
        assert_eq!(said, expected);
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["tailscale_source"], "api");
        assert_eq!(
            json["tailscale_notes"],
            serde_json::json!([
                "This computer's Tailscale key has expired.",
                "This computer is a tagged Tailscale device, so no RDX host lets it in and it lets nobody in."
            ])
        );
        assert_eq!(json["tailscale_routes"]["direct"], 2);
        assert_eq!(json["tailscale_routes"]["relay_regions"][0], "fra");
        assert_eq!(json["tailscale"], "running");
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        assert_eq!(json["host"]["access"], "older");

        // Nothing read, nothing said: the report keeps the keys it had.
        let mut bare = doctor();
        let nothing = TailscaleReport {
            state: TailscaleState::Unknown,
            no_program: None,
            source: None,
            facts: None,
            prefs: None,
            grants: None,
        };
        record_tailscale(&mut bare, nothing);
        let mut json = Vec::new();
        write_doctor_report(&mut json, &bare, true).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        for key in [
            "tailscale_source",
            "tailscale_notes",
            "tailscale_routes",
            "tailscale_prefs",
            "tailscale_grants",
            "tailscale_ping",
            "host",
        ] {
            assert!(json.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn doctor_parses_ping_and_formats_prefs_grants_and_ping_reports() {
        assert_eq!(
            parse(&args(&["doctor"])),
            Ok(Action::Doctor {
                json: false,
                ping: None
            })
        );
        assert_eq!(
            parse(&args(&["doctor", "--json", "--ping", "studio"])),
            Ok(Action::Doctor {
                json: true,
                ping: Some("studio".to_owned())
            })
        );
        assert_eq!(
            parse(&args(&["doctor", "--ping", "studio", "--json"])),
            Ok(Action::Doctor {
                json: true,
                ping: Some("studio".to_owned())
            })
        );
        for bad in [
            vec!["doctor", "--ping"],
            vec!["doctor", "--ping", "--json"],
            vec!["doctor", "--ping", "studio", "--ping", "den"],
            vec!["doctor", "--json", "--json"],
        ] {
            assert!(parse(&args(&bad)).is_err(), "{bad:?}");
        }
        assert_eq!(
            parse(&args(&["tailscale", "policy", "check", "--json"])),
            Ok(Action::TailscalePolicy(args(&["check", "--json"])))
        );
        assert_eq!(
            parse(&args(&["host", "access", "delegated", "on"])),
            Ok(Action::HostAccess(host_access::Command::Delegated(
                host_access::DelegatedCommand::Set(true)
            )))
        );

        let mut report = doctor();
        let prefs = local_facts::PrefsReport::of(&rdx_session::LocalPrefs {
            shields_up: true,
            route_all: false,
            exit_node_id: Some("exit-1".to_owned()),
            exit_node_ip: None,
            corp_dns: true,
        });
        let grants = local_facts::GrantsReport::new(2, 3, true);
        record_tailscale(
            &mut report,
            discovery::TailscaleReport {
                state: discovery::TailscaleState::Running,
                no_program: None,
                source: Some(rdx_session::TailscaleSource::Api),
                facts: None,
                prefs: Some(prefs),
                grants: Some(grants),
            },
        );
        report.tailscale_ping = Some(local_facts::PingSummary::of(&rdx_session::PingReport {
            endpoint: Some("192.0.2.5:41641".to_owned()),
            latency_ms: Some(7.5),
            ..Default::default()
        }));
        let (mut text, mut json) = (Vec::new(), Vec::new());
        write_doctor_report(&mut text, &report, false).unwrap();
        write_doctor_report(&mut json, &report, true).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains(
            "Tailscale warning: Incoming Tailscale connections are blocked by Shields Up."
        ));
        assert!(text.contains("Tailscale grants: 2 of 3 devices hold getrdx.io/cap/rdx"));
        assert!(text.contains("Tailscale ping: Direct UDP (7.5 ms)"));
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["tailscale_prefs"]["shields_up"], true);
        assert_eq!(json["tailscale_prefs"]["exit_node_active"], true);
        assert_eq!(json["tailscale_grants"]["granted_peers"], 2);
        assert_eq!(json["tailscale_grants"]["delegated_opt_in"], true);
        assert_eq!(json["tailscale_ping"]["path"], "direct_udp");
        assert_eq!(json["tailscale_ping"]["latency_ms"], 7.5);
    }

    /// Doctor says which of four things `rdx tui` kept of the viewer: a refusal, macOS
    /// letting it search, macOS not answered, or none of them. Which of them a file holds is
    /// read where the file is (`local_network`).
    #[cfg(target_os = "macos")]
    #[test]
    fn doctor_says_whether_a_refusal_a_search_macos_let_through_or_neither_was_seen() {
        use local_network::Seen;
        const DENIED: &str = "macOS has not allowed the RDX viewer to use the local network. Allow it in System Settings > Privacy & Security > Local Network. (As rdx tui last saw it.)";
        const ALLOWED: &str =
            "macOS let the installed RDX viewer use the local network. (As rdx tui last saw it.)";
        const UNANSWERED: &str = "macOS has not been told whether the RDX viewer may use the local network. Answer its question, or allow the viewer in System Settings > Privacy & Security > Local Network. (As rdx tui last saw it.)";
        const UNSEEN: &str = "rdx tui has seen no refusal of the RDX viewer, and no search of it that found a computer, so macOS may not have let it search yet. Doctor does not search the network, so it cannot tell more.";
        for (seen, viewer, observed_at, line) in [
            (Seen::Denied(5), "denied", Some(5), DENIED),
            (Seen::Allowed(6), "allowed_seen", Some(6), ALLOWED),
            (Seen::Unanswered(7), "unanswered", Some(7), UNANSWERED),
            (Seen::Neither, "nothing_seen", None, UNSEEN),
        ] {
            let mut report = doctor();
            report.local_network = Some(LocalNetworkReport::of(seen));
            let (mut text, mut json) = (Vec::new(), Vec::new());
            write_doctor_report(&mut text, &report, false).unwrap();
            write_doctor_report(&mut json, &report, true).unwrap();
            let text = String::from_utf8(text).unwrap();
            let expected = format!("\nLocal network: {line}\n");
            assert!(text.contains(&expected), "{text}");
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(json["local_network"]["viewer"], viewer);
            assert_eq!(json["local_network"]["observed_at"].as_u64(), observed_at);
        }
    }

    /// The installed host, and the RDX app where the build offers it, are said the same way on
    /// every platform: a line each, a component entry each, and a capability that says what was
    /// established. A build with no catalog for a component can neither install nor accept
    /// one, so it is not implemented there.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn doctor_says_each_installed_component_and_marks_it_available_only_where_it_matches() {
        let read = |components: BTreeMap<&'static str, ComponentReport>| {
            let mut report = doctor();
            record_components(&mut report, components);
            let (mut text, mut json) = (Vec::new(), Vec::new());
            write_doctor_report(&mut text, &report, false).unwrap();
            write_doctor_report(&mut json, &report, true).unwrap();
            let text = String::from_utf8(text).unwrap();
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            (report, text, json)
        };
        let matching =
            || ComponentReport::matching(env!("CARGO_PKG_VERSION"), rdx_control::CONTROL_PROTOCOL);
        let not_installed = || {
            ComponentReport::of_lookup::<()>(&Err(io::ErrorKind::NotFound.into()), |_| {
                unreachable!("an absent component is not accepted")
            })
        };

        let (report, text, json) = read(BTreeMap::from([
            ("host", matching()),
            ("app", not_installed()),
        ]));
        let channel = rdx_control::CHANNEL;
        let lines = format!(
            "\nHost: installed {} ({channel}), matches this CLI\nApp: not installed\n",
            env!("CARGO_PKG_VERSION")
        );
        assert!(text.contains(&lines), "{text}");
        assert!(text.contains("\nLocal network: "), "{text}");
        assert_eq!(json["components"]["host"]["state"], "matches");
        assert_eq!(
            json["components"]["host"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(json["components"]["app"]["state"], "not_installed");
        assert_eq!(json["capabilities"]["host"], "available");
        assert_eq!(json["capabilities"]["app"], "unavailable");
        assert_eq!(
            report.components.unwrap()["host"].state,
            ComponentState::Matches
        );

        let (report, text, json) = read(BTreeMap::from([
            ("host", ComponentReport::no_catalog()),
            ("app", matching()),
        ]));
        let line = "\nHost: unavailable: this build has no trusted catalog for it\nApp: installed";
        assert!(text.contains(line), "{text}");
        assert_eq!(json["components"]["host"]["state"], "no_catalog");
        assert_eq!(report.capabilities["host"], Availability::NotImplemented);
        assert_eq!(report.capabilities["app"], Availability::Available);

        // A build that does not offer the app says nothing of it.
        let (_, text, json) = read(BTreeMap::from([("host", matching())]));
        assert!(!text.contains("\nApp: "), "{text}");
        assert!(json["components"].get("app").is_none());
    }

    /// Where the build offers the RDX app, doctor says right after the app's line how the
    /// window's last launch went, in the words of `launch_report`, and the JSON report holds
    /// it as `interface_launch`; a build without the app says nothing of the window.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn doctor_says_how_the_rdx_window_last_launched_where_the_build_offers_the_app() {
        use launch_report::Kind;
        let read = |report: &DoctorReport| {
            let (mut text, mut json) = (Vec::new(), Vec::new());
            write_doctor_report(&mut text, report, false).unwrap();
            write_doctor_report(&mut json, report, true).unwrap();
            let text = String::from_utf8(text).unwrap();
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            (text, json)
        };
        let matching =
            || ComponentReport::matching(env!("CARGO_PKG_VERSION"), rdx_control::CONTROL_PROTOCOL);
        let mut report = doctor();
        record_components(
            &mut report,
            BTreeMap::from([("host", matching()), ("app", matching())]),
        );
        let three_days_ago = owner_table::now() - 3 * 86_400;
        report.interface_launch = Some(LaunchReport::Failed {
            kind: Kind::NotStarted,
            at: u64::try_from(three_days_ago).unwrap(),
            build: "rdx-interface 0.2.0".to_owned(),
            repair: None,
        });
        let (text, json) = read(&report);
        let line = "RDX window: Failed to open 3 days ago: the system did not start it. Run rdx update --repair, or open RDX and press Repair.\n";
        let app_then_window = format!("\nApp: installed {}", env!("CARGO_PKG_VERSION"));
        let after_app = text.split_once(&app_then_window).expect("the App line");
        let next_line = after_app.1.split_once('\n').unwrap().1;
        assert!(next_line.starts_with(line), "{text}");
        assert_eq!(json["interface_launch"]["state"], "failed");
        assert_eq!(json["interface_launch"]["kind"], "not_started");

        // No record is a line of its own; a build that reads none says nothing.
        report.interface_launch = Some(LaunchReport::None);
        assert!(read(&report)
            .0
            .contains("\nRDX window: No launch recorded yet.\n"));
        report.interface_launch = None;
        let (text, json) = read(&report);
        assert!(!text.contains("RDX window"), "{text}");
        assert!(json.get("interface_launch").is_none());
    }

    /// Doctor reads the launch record of the window exactly where it says the `App:` line: a
    /// build that offers no app has none to read. Whatever the record holds (it is this
    /// computer's own, read and never written), a build with the app has a report of it.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn doctor_reads_the_launch_record_only_where_the_build_offers_the_app() {
        let matching =
            || ComponentReport::matching(env!("CARGO_PKG_VERSION"), rdx_control::CONTROL_PROTOCOL);
        let mut report = doctor();
        record_components(&mut report, BTreeMap::from([("host", matching())]));
        record_launch(&mut report);
        assert_eq!(report.interface_launch, None);
        record_components(
            &mut report,
            BTreeMap::from([("host", matching()), ("app", matching())]),
        );
        record_launch(&mut report);
        assert!(report.interface_launch.is_some());
    }

    /// Where a Linux build has the RDX app, doctor says after the app's line which of the
    /// libraries it needs and RDX does not ship are missing, in the words that say what to
    /// install, and lists them in the JSON report.
    #[cfg(target_os = "linux")]
    #[test]
    fn doctor_says_what_the_linux_app_needs_and_is_missing() {
        use rdx::doctor_components::{NO_DECODER, NO_GTK};
        let mut report = doctor();
        report.app_runtime = Some(AppRuntime {
            missing: vec![NO_GTK, NO_DECODER],
        });
        let (mut text, mut json) = (Vec::new(), Vec::new());
        write_doctor_report(&mut text, &report, false).unwrap();
        write_doctor_report(&mut json, &report, true).unwrap();
        let text = String::from_utf8(text).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert!(
            text.contains(&format!("\nApp libraries: {NO_GTK} {NO_DECODER}\n")),
            "{text}"
        );
        assert_eq!(
            json["app_runtime"]["missing"],
            serde_json::json!([NO_GTK, NO_DECODER])
        );
    }

    /// A Linux background host captures the desktop session it was started from (GNOME on
    /// X11, or Wayland), and ends with it, so doctor says which this session is, and for a
    /// session that is neither, the cause the start would refuse with. It checks nothing else
    /// of the desktop: a Wayland compositor the host cannot share is found by its preflight.
    #[cfg(target_os = "linux")]
    #[test]
    fn doctor_says_which_desktop_session_a_background_host_would_capture() {
        use linux_startup::DesktopSession;
        let said = |result: io::Result<DesktopSession>| {
            let mut report = doctor();
            report.graphical_session = Some(SessionReport::of(result));
            let (mut text, mut json) = (Vec::new(), Vec::new());
            write_doctor_report(&mut text, &report, false).unwrap();
            write_doctor_report(&mut json, &report, true).unwrap();
            let text = String::from_utf8(text).unwrap();
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            (text, json)
        };
        let (text, json) = said(Ok(DesktopSession::GnomeX11));
        let line = "\nGraphical session: this command runs in the account's active GNOME X11 session, which rdx host --detach and rdx host --daemon capture; rdx host --detach also needs graphical-session.target active, and it is.\n";
        assert!(text.contains(line), "{text}");
        assert_eq!(json["graphical_session"]["state"], "gnome_x11");

        let (text, json) = said(Ok(DesktopSession::Wayland));
        let line = "\nGraphical session: this command runs in the account's active Wayland session, which rdx host --detach and rdx host --daemon capture where its compositor lets them (wlroots compositors such as labwc and sway).\n";
        assert!(text.contains(line), "{text}");
        assert_eq!(json["graphical_session"]["state"], "wayland");

        let (text, json) = said(Err(rdx_control::invalid("DISPLAY is unavailable")));
        let note = "not available (DISPLAY is unavailable). rdx host --detach and rdx host --daemon start only from the account's active GNOME X11 session (with graphical-session.target active) or Wayland session; neither starts over SSH.";
        assert!(
            text.contains(&format!("\nGraphical session: {note}\n")),
            "{text}"
        );
        assert_eq!(json["graphical_session"]["state"], "unavailable");
        assert_eq!(json["graphical_session"]["note"], note);
    }

    /// macOS decides for each app, so what `rdx tui` kept of one viewer app is said only
    /// while that app is the one installed: doctor holds the record against the installed
    /// viewer, and against none where no viewer is accepted.
    #[cfg(target_os = "macos")]
    #[test]
    fn doctor_says_macos_let_the_viewer_search_only_of_the_viewer_installed_now() {
        use local_network::test_support::{thin, viewer_app_of};
        use local_network::{Recorder, Search, Viewer};
        let state = state_file::test_support::TempDir::new();
        let dir = &state.0;
        let [installed, other] = [1, 2].map(|uuid| viewer_app_of(dir, uuid, &thin(uuid)));
        Recorder::at(Some(dir.clone()), Viewer::at(&installed)).note(Search::Found);
        let said = |viewer: Option<&std::path::Path>| {
            LocalNetworkReport::read(Some(dir.as_path()), viewer).viewer
        };
        assert_eq!(said(Some(&installed)), "allowed_seen");
        assert_eq!(said(Some(&other)), "nothing_seen");
        assert_eq!(said(None), "nothing_seen");
        Recorder::at(Some(dir.clone()), Viewer::at(&installed)).note(Search::Unanswered);
        assert_eq!(said(Some(&installed)), "unanswered");
        assert_eq!(said(Some(&other)), "nothing_seen");
    }

    #[test]
    fn write_help_uses_version_from_env() {
        let mut output = Vec::new();
        assert!(write_help(&mut output).is_ok());
        let text = String::from_utf8(output).unwrap();
        assert!(text.starts_with("RDX "));
        assert!(text.contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(text.contains("host mic"), host_mic::IS_SUPPORTED);
        assert_eq!(text.contains("--no-mic"), host_mic::IS_SUPPORTED);
    }

    /// Protects CLI parsing of `rdx host mic [status|on|off|install|uninstall]` and
    /// `--mic` / `--no-mic` start flags across foreground and background start modes.
    #[test]
    fn host_mic_and_start_mic_flags_parse_and_refuse_conflicts() {
        use host_mic::Command;
        let parse_ok = |words: &[&str]| {
            parse(&args(words)).unwrap_or_else(|e| {
                panic!("expected parse success for {words:?}, got {e:?}");
            })
        };
        assert!(matches!(
            parse_ok(&["host", "mic"]),
            Action::HostMic(Command::Show)
        ));
        assert!(matches!(
            parse_ok(&["host", "mic", "status"]),
            Action::HostMic(Command::Show)
        ));
        assert!(matches!(
            parse_ok(&["host", "mic", "on"]),
            Action::HostMic(Command::Set { enabled: true })
        ));
        assert!(matches!(
            parse_ok(&["host", "mic", "off"]),
            Action::HostMic(Command::Set { enabled: false })
        ));
        assert!(matches!(
            parse_ok(&["host", "mic", "install"]),
            Action::HostMic(Command::Install)
        ));
        assert!(matches!(
            parse_ok(&["host", "mic", "uninstall"]),
            Action::HostMic(Command::Uninstall)
        ));
        assert_eq!(
            parse(&args(&["host", "mic", "bogus"])),
            Err(rdx_words::mic::cli::USAGE)
        );

        assert!(matches!(
            parse_ok(&["host", "up", "--mic"]),
            Action::MicForwarding {
                enabled: true,
                then
            } if matches!(*then, Action::HostUp)
        ));
        assert!(matches!(
            parse_ok(&["host", "--detach", "--no-mic"]),
            Action::MicForwarding {
                enabled: false,
                then
            } if matches!(*then, Action::HostDetach)
        ));
        assert!(parse(&args(&["host", "up", "--mic", "--no-mic"])).is_err());
    }
}
