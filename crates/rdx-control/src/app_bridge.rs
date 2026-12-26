//! The app bridge: how the RDX app asks the installed `rdx` for what only the command-line
//! tool does (this computer's host, its settings and pairing code, Tailscale access, guest
//! links, the RDX account and saved pairings).
//!
//! The app starts `rdx app-bridge` (a hidden command), writes one [`Envelope`] holding a
//! [`Request`] as one line of JSON on its standard input, and reads JSON lines from its
//! standard output. Every request but [`Request::GuestCreate`] is answered with exactly one
//! [`Answer`] line, after which the process ends. A guest link belongs to the process that
//! asked for it, as it belongs to `rdx host guest`: the bridge writes one [`GuestEvent`] line
//! for each step of the link and ends after [`GuestEvent::Ended`]. Closing the bridge's
//! standard input turns the link off, which the host then reports. [`Request::Join`] is
//! answered with [`JoinEvent`] lines and ends after its one `handed_over` or `failed`; closing
//! standard input cancels it. [`Request::WatchStatus`]
//! is answered with an [`Answer::QuickStatus`] line at once and another each time what it
//! reads changes, until the app closes the bridge's standard input or [`WATCH_FOR_SECS`]
//! pass; the bridge then ends without another line.
//!
//! Every sentence in an answer is the command-line tool's own, so a shell holds no sentence
//! of its own for any of this. Secrets (a sign-in code, a guest link's address) travel only
//! on the pipes, never as arguments.
//!
//! The bridge is the same build as the app's own CLI and speaks exactly [`VERSION`]: an
//! envelope of another version is answered with [`Answer::Refused`] and the bridge's own
//! version, and an app that reads another version says the CLI does not match.

use serde::{Deserialize, Serialize};

/// The one version of the operational request/answer schema.
pub const VERSION: u32 = 1;
/// The longest line either side writes, in bytes. A longer line is a fault.
pub const MAX_LINE: usize = 256 * 1024;

/// Why an operational request failed before returning an [`Answer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The operation did not start, did not complete in time, or returned nothing readable.
    Failed,
}

impl Fault {
    pub fn sentence(&self) -> String {
        match self {
            Self::Failed => rdx_words::app_bridge::CLI_FAILED.to_owned(),
        }
    }
}
/// How long the bridge waits for [`Request::CodeShown`] after it sent a pairing code. The host
/// waits 5 s for the bridge's acknowledgement, and the Windows bridge spends up to about
/// 1.3 s of that checking the host before it answers, so 3 s leaves an answer the bridge
/// takes one the host can still take.
pub const CODE_SHOWN_WAIT_SECS: u64 = 3;
/// How often a [`Request::WatchStatus`] bridge reads the host and its settings. A read is a
/// question to the running host's control endpoint and a few small files, about 10 ms.
pub const WATCH_EVERY_MS: u64 = 500;
/// How long one [`Request::WatchStatus`] bridge watches before it ends by itself. A window
/// that stays on screen asks again; one that was hidden stops costing anything within this.
pub const WATCH_FOR_SECS: u64 = 60;

/// One line of JSON, either way: the version and what it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope<T> {
    pub v: u32,
    pub body: T,
}

impl<T: Serialize> Serialize for Envelope<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::flat_frame::serialize_with_prefix("v", &self.v, &self.body, serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Envelope<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (v, body) = crate::flat_frame::deserialize_with_prefix(deserializer, "v")?;
        Ok(Self { v, body })
    }
}

impl<T> Envelope<T> {
    pub fn new(body: T) -> Self {
        Self { v: VERSION, body }
    }
}

/// What the app asks.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Everything the app's Host, Account and onboarding screens show: [`Status`].
    Status,
    /// What changes from outside the app while a page is on screen, read cheaply enough to ask
    /// every few seconds: [`QuickStatus`]. It reads no sign-in startup, Tailscale, account or
    /// firewall, which only [`Request::Status`] reads; `sign_in_startup` is what the app's last
    /// [`Status`] said of sign-in startup, which the host's lines are worded with.
    QuickStatus { sign_in_startup: SignInStartup },
    /// What [`Request::QuickStatus`] reads, followed: an [`Answer::QuickStatus`] at once and
    /// one more each time it changes, read every [`WATCH_EVERY_MS`], until the app closes
    /// standard input or [`WATCH_FOR_SECS`] pass. A change made in a terminal, or by the host
    /// itself, reaches the window within a fraction of a second.
    WatchStatus { sign_in_startup: SignInStartup },
    /// Starts, stops or registers this computer's host, as `rdx host` does:
    /// [`Answer::Hosting`], which says why a change that failed did, and nothing `rdx` printed.
    Host { action: HostAction },
    /// Saves one of the host's settings, as `rdx host lan|audio|media|web|p2p` does, in the
    /// bridge's own process: [`Answer::Setting`] with what the running host did about it, or
    /// [`Answer::NotChanged`] with why it was not saved.
    Setting { setting: HostSetting, on: bool },
    /// A pairing code from the running host, as the Host tab of `rdx tui` gives it:
    /// [`PairingCode`]. The host learns that the code was delivered only once the app has
    /// shown it: the app answers on the same standard input with [`Request::CodeShown`]
    /// within [`CODE_SHOWN_WAIT_SECS`], and a code it did not show is withdrawn. After
    /// [`Request::CodeShown`] the bridge writes one last [`Done`]: `ok` only where the host
    /// counted the code delivered. Any other end means the code no longer works.
    PairingCode,
    /// The app drew the pairing code it was given. Only after [`Request::PairingCode`].
    CodeShown,
    /// `rdx host lan reset-attempts`: [`Done`].
    ResetAttempts,
    /// `rdx host access`: who this computer's host lets in over Tailscale, as lines: [`Done`].
    Access,
    /// Who this computer's host lets in over Tailscale, as data the app words itself:
    /// [`Answer::AccessList`]. What `rdx host access` reads; nothing it prints (no sentence,
    /// no command, no Tailscale node id).
    AccessList,
    /// `rdx host access snippet [device…|--all]`: the lines that grant devices, in
    /// [`Done::lines`]. `all` takes the place of `devices`.
    AccessSnippet { devices: Vec<String>, all: bool },
    /// `rdx devices --json`'s pairings: [`Pairings`].
    Pairings,
    /// `rdx devices name <id> <name>`, or `--clear` where `name` is None: [`Done`].
    PairingName { id: String, name: Option<String> },
    /// `rdx devices forget <id>`: [`Done`].
    PairingForget { id: String },
    /// The first half of `rdx auth login`: emails a sign-in code: [`Done`].
    AccountSendCode { email: String },
    /// The second half: the code that was emailed. [`Done`] holds what `rdx auth status`
    /// says once signed in.
    AccountSignIn { email: String, code: String },
    /// `rdx auth logout`: [`Done`].
    AccountSignOut,
    /// `rdx auth devices`: the devices the account is signed in on, as lines: [`Done`].
    AccountDevices,
    /// The same devices, one row each, for a list that signs one out: [`AccountDevices`], or
    /// [`Answer::Refused`] with the CLI's sentence where they could not be asked for. Asks the
    /// account service, so it blocks for up to about 15 seconds.
    AccountDeviceList,
    /// `rdx auth revoke <id>`, `id` as [`AccountDevice::id`] gives it: [`Done`].
    AccountRevoke { id: String },
    /// `rdx auth revoke --others`: [`Done`].
    AccountRevokeOthers,
    /// The account's plan, what it unlocks and its guest link use this period, as
    /// `rdx auth status` says them: [`AccountPlan`]. Asks the account service, so it blocks
    /// for up to about 15 seconds; the app asks it when the Account page opens, not with
    /// every [`Request::Status`].
    AccountPlan,
    /// `rdx host guest list`: [`GuestLinks`].
    GuestLinks,
    /// `rdx host guest revoke <id>`: [`Done`].
    GuestRevoke { id: String },
    /// `rdx host guest`, with the signed-in account's plan: [`GuestEvent`] lines until the
    /// link ends. `seconds` None is the CLI's default (an hour). `mic` defaults to false and is
    /// strictly refused unless `input` is also true.
    GuestCreate {
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        #[serde(default)]
        mic: bool,
    },
    /// Hands a guest link to the RDX app this `rdx` pins, through the app's own way in for a
    /// guest link, the one the `rdx` scheme uses: the app is looked up and installed as a join
    /// does; on macOS the link is opened with that app by LaunchServices, and on Windows it
    /// goes to the app's guest launch (`--rdx-guest`), which hands it to the running app. The
    /// app then reads the link and asks the person where it goes exactly as for a link from
    /// the scheme, so nothing here opens a session, skips that question or admits anyone.
    /// Answered with one [`Answer::GuestOpened`]. A text that is not a guest link
    /// (`rdx_guest::GuestUrl::parse` refuses it) is answered with [`Answer::Refused`] and
    /// handed to nothing. The link travels only on the pipe, never as an argument of the
    /// bridge; on Windows the app's own guest launch carries it on its command line for the
    /// moment of the hand-over, as the scheme's launch does.
    GuestOpen { link: Secret },
    /// `rdx host allow-firewall` (Windows): [`Done`]. Windows asks for administrator rights;
    /// the answer comes once that is over.
    AllowFirewall,
    /// Installs or updates the channel virtual microphone driver: [`Done`] with GUI-safe text.
    /// On macOS and Windows the OS asks for administrator approval; on Linux no driver install
    /// is needed.
    InstallVirtualMic,
    /// Removes the channel virtual microphone driver: [`Done`] with GUI-safe text.
    UninstallVirtualMic,
    /// Whether the channel has published a newer build, as `rdx update --check` finds it:
    /// [`UpdateCheck`], or [`Answer::Refused`] with the app's sentence where the channel's
    /// manifest could not be read or was refused. Its sentences are the app's, never the
    /// CLI's, which names files and commands.
    UpdateCheck,
    /// The codecs this computer decodes in hardware, as `rdx viewer codec` lists them:
    /// [`Answer::DecodableCodecs`].
    DecodableCodecs,
    /// `rdx update`: [`Done`]. Where `app_pid` names the process of the window that asked (the
    /// RDX app, or the GPUI interface its tree carries) and that process has ended, whether or
    /// not the update went through, the program at the bridge's path is started as
    /// `rdx update --reopen-app <pid>` before the answer, to open the app it pins once the
    /// update closed the asking one.
    Update { app_pid: Option<u32> },
    /// `rdx update --repair`, with `--for-app <pid>` where `app_pid` names the process of the
    /// RDX app that asked: [`Done`], in the app's words. The RDX app asks it from the alert it
    /// shows where its window (the interface) did not open (issue #722), to reinstall the app
    /// this `rdx` pins. Nothing is reopened: the app that asked starts the interface again.
    Repair { app_pid: Option<u32> },
    /// `rdx update <machine>`, or `rdx update <machine> --check` where `check`: [`Done`]. The
    /// machine is named as `rdx join` names one. Blocks while the other computer's host
    /// updates.
    RemoteUpdate { machine: String, check: bool },
    /// `rdx quality reset <device>`: [`Done`]. The device is named as `rdx quality` lists it:
    /// a Tailscale machine's name, a saved pairing's name or the start of its id.
    QualityReset { device: String },
    /// `rdx quality reset --all`: [`Done`]. A request of its own, so that no missing or
    /// unreadable device name can widen into every device.
    QualityResetAll,
    /// `rdx host web password`: sets Web Connect's connection password to `password`
    /// (`docs/web-connect.md`): [`Done`]. The app asks for it twice before it sends it.
    WebPassword { password: Secret },
    /// `rdx host web password clear`: [`Done`].
    WebPasswordClear,
    /// `rdx host web password reset-attempts`: [`Done`].
    WebPasswordResetAttempts,
    /// Joins a host as `rdx join` does and hands the session to the RDX app: the same path
    /// (the app looked up and installed as needed, launched, and the session handed to it),
    /// with a typed target in place of text, so no address and nothing that reads as one is
    /// taken from the app. `display` is `rdx join --display`. Answered with [`JoinEvent`]
    /// lines, which end after exactly one [`JoinEvent::HandedOver`] or [`JoinEvent::Failed`];
    /// the app it launched outlives the bridge, as it outlives `rdx join`. Closing the
    /// bridge's standard input, or writing anything to it, cancels the join. It never prompts
    /// and needs no console or terminal: a host that asks for a pairing code fails it as
    /// [`JoinFailure::NeedsPairing`]. A display outside `1..=16` is refused with
    /// [`Answer::Refused`] and nothing else.
    ///
    /// `app` is the one application whose window the session shows alone, as
    /// `rdx stream <target> <app>` opens it. It chooses what the session shows and admits
    /// nobody: the host admits the join as any other. Before anything is opened, such a join
    /// is refused where `rdx stream` is refused: on a computer that is no Mac or Windows PC
    /// ([`JoinFailure::AppStreamUnavailable`]) and where the account's plan does not let it
    /// stream one app ([`JoinFailure::AppStreamLocked`]). A window shows an application or a
    /// display, never both (the owner's open refuses both): a join that names both is refused
    /// with [`Answer::Refused`], as one with a display no host has. A join without one writes
    /// no `app` at all.
    Join {
        target: JoinTarget,
        display: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<AppId>,
    },
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status => f.write_str("Status"),
            Self::QuickStatus { sign_in_startup } => f
                .debug_struct("QuickStatus")
                .field("sign_in_startup", sign_in_startup)
                .finish(),
            Self::WatchStatus { sign_in_startup } => f
                .debug_struct("WatchStatus")
                .field("sign_in_startup", sign_in_startup)
                .finish(),
            Self::Host { action } => f.debug_struct("Host").field("action", action).finish(),
            Self::Setting { setting, on } => f
                .debug_struct("Setting")
                .field("setting", setting)
                .field("on", on)
                .finish(),
            Self::PairingCode => f.write_str("PairingCode"),
            Self::CodeShown => f.write_str("CodeShown"),
            Self::ResetAttempts => f.write_str("ResetAttempts"),
            Self::Access => f.write_str("Access"),
            Self::AccessList => f.write_str("AccessList"),
            Self::AccessSnippet { devices, all } => f
                .debug_struct("AccessSnippet")
                .field("devices", devices)
                .field("all", all)
                .finish(),
            Self::Pairings => f.write_str("Pairings"),
            Self::PairingName { id, name } => f
                .debug_struct("PairingName")
                .field("id", id)
                .field("name", name)
                .finish(),
            Self::PairingForget { id } => f.debug_struct("PairingForget").field("id", id).finish(),
            Self::AccountSendCode { email } => f
                .debug_struct("AccountSendCode")
                .field("email", email)
                .finish(),
            Self::AccountSignIn { email, code: _ } => f
                .debug_struct("AccountSignIn")
                .field("email", email)
                .field("code", &"<redacted>")
                .finish(),
            Self::AccountSignOut => f.write_str("AccountSignOut"),
            Self::AccountDevices => f.write_str("AccountDevices"),
            Self::AccountDeviceList => f.write_str("AccountDeviceList"),
            Self::AccountRevoke { id } => f.debug_struct("AccountRevoke").field("id", id).finish(),
            Self::AccountRevokeOthers => f.write_str("AccountRevokeOthers"),
            Self::AccountPlan => f.write_str("AccountPlan"),
            Self::GuestLinks => f.write_str("GuestLinks"),
            Self::GuestRevoke { id } => f.debug_struct("GuestRevoke").field("id", id).finish(),
            Self::GuestCreate {
                seconds,
                input,
                audio,
                mic,
            } => f
                .debug_struct("GuestCreate")
                .field("seconds", seconds)
                .field("input", input)
                .field("audio", audio)
                .field("mic", mic)
                .finish(),
            Self::GuestOpen { link } => f.debug_struct("GuestOpen").field("link", link).finish(),
            Self::AllowFirewall => f.write_str("AllowFirewall"),
            Self::InstallVirtualMic => f.write_str("InstallVirtualMic"),
            Self::UninstallVirtualMic => f.write_str("UninstallVirtualMic"),
            Self::UpdateCheck => f.write_str("UpdateCheck"),
            Self::DecodableCodecs => f.write_str("DecodableCodecs"),
            Self::Update { app_pid } => f.debug_struct("Update").field("app_pid", app_pid).finish(),
            Self::Repair { app_pid } => f.debug_struct("Repair").field("app_pid", app_pid).finish(),
            Self::RemoteUpdate { machine, check } => f
                .debug_struct("RemoteUpdate")
                .field("machine", machine)
                .field("check", check)
                .finish(),
            Self::QualityReset { device } => f
                .debug_struct("QualityReset")
                .field("device", device)
                .finish(),
            Self::QualityResetAll => f.write_str("QualityResetAll"),
            Self::WebPassword { password } => f
                .debug_struct("WebPassword")
                .field("password", password)
                .finish(),
            Self::WebPasswordClear => f.write_str("WebPasswordClear"),
            Self::WebPasswordResetAttempts => f.write_str("WebPasswordResetAttempts"),
            Self::Join {
                target,
                display,
                app,
            } => f
                .debug_struct("Join")
                .field("target", target)
                .field("display", display)
                .field("app", app)
                .finish(),
        }
    }
}

/// An application a [`Request::Join`] shows alone, as the viewer owner's open names one
/// (`client_owner::wire::is_open_app`): 1 to 255 bytes of ASCII letters, digits, `-` and `.`,
/// which a Mac's bundle identifier and a PC's program file name both are. Nothing else is
/// one. Its `Debug` says nothing of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AppId(String);

impl AppId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AppId {
    type Error = InvalidApp;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        let is_app = crate::client_owner::wire::is_open_app(&text);
        is_app.then_some(Self(text)).ok_or(InvalidApp)
    }
}

impl From<AppId> for String {
    fn from(app: AppId) -> Self {
        app.0
    }
}

impl std::fmt::Debug for AppId {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("AppId(..)")
    }
}

/// Text that is no [`AppId`]. It says nothing of the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidApp;

impl std::fmt::Display for InvalidApp {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("not an application a join shows")
    }
}

impl std::error::Error for InvalidApp {}

/// The host a [`Request::Join`] joins, as the viewer core's directory names it. Its `Debug`
/// says which kind it is and nothing of the device or the pairing.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum JoinTarget {
    /// One of the owner's tailnet devices.
    Tailscale { device: TailscaleDevice },
    /// A host this computer saved a LAN pairing with, by the pairing's id. The join is pinned
    /// to that pairing.
    Pairing { id: PairingId },
}

impl std::fmt::Debug for JoinTarget {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Tailscale { .. } => "JoinTarget::Tailscale(..)",
            Self::Pairing { .. } => "JoinTarget::Pairing(..)",
        })
    }
}

/// Text that is no [`TailscaleDevice`] or [`PairingId`]. It says nothing of the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidTarget;

impl std::fmt::Display for InvalidTarget {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("not a target the bridge joins")
    }
}

impl std::error::Error for InvalidTarget {}

/// A tailnet device as the viewer core's directory names it: the canonical text of one of
/// its Tailscale addresses (in the IPv4 and IPv6 ranges Tailscale assigns), which is what a
/// Tailscale row's target is, or a DNS-shaped name (letters, digits, hyphens and dots; labels
/// of 1 to 63 bytes that neither begin nor end with a hyphen; at most 253 bytes; not all
/// digits and dots). Nothing else is one: no other address, above all none on a LAN, which
/// `rdx join` would take as a LAN route; no port; nothing that reads as a flag. Its `Debug`
/// says nothing of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TailscaleDevice(String);

impl TailscaleDevice {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TailscaleDevice {
    type Error = InvalidTarget;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        let is_device = match text.parse::<std::net::IpAddr>() {
            Ok(ip) => is_tailscale_address(ip) && ip.to_string() == text,
            Err(_) => is_device_name(&text),
        };
        is_device.then_some(Self(text)).ok_or(InvalidTarget)
    }
}

/// Whether `ip` is in the ranges Tailscale assigns, the rule `rdx_session::PublicAddress`
/// holds a typed address to (this crate cannot depend on that one; `rdx` tests that the two
/// agree).
fn is_tailscale_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]),
        std::net::IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Whether `text` is a DNS-shaped device name, as Tailscale's resolver takes one but stricter:
/// no trailing dot.
fn is_device_name(text: &str) -> bool {
    let is_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let is_dotted_number =
        text.contains('.') && text.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    (1..=253).contains(&text.len()) && text.split('.').all(is_label) && !is_dotted_number
}

impl From<TailscaleDevice> for String {
    fn from(device: TailscaleDevice) -> Self {
        device.0
    }
}

impl std::fmt::Debug for TailscaleDevice {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("TailscaleDevice(..)")
    }
}

/// A saved LAN pairing's id as `rdx devices` prints it and the viewer core's saved hosts give
/// it: exactly 12 lowercase hexadecimal digits. Its `Debug` says nothing of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PairingId(String);

impl PairingId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PairingId {
    type Error = InvalidTarget;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        let is_id = text.len() == 12
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        is_id.then_some(Self(text)).ok_or(InvalidTarget)
    }
}

impl From<PairingId> for String {
    fn from(id: PairingId) -> Self {
        id.0
    }
}

impl std::fmt::Debug for PairingId {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("PairingId(..)")
    }
}

/// One line the bridge writes while a [`Request::Join`] goes on. No event holds a sentence:
/// the app words each from `rdx-words` itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum JoinEvent {
    /// The request was read and the join begins: the target is looked up, and the RDX app.
    Preparing,
    /// The RDX app is being launched for the session.
    Launching,
    /// The last line of a join that succeeded: the app took the session over.
    HandedOver,
    /// The last line of a join that did not.
    Failed { kind: JoinFailure },
}

/// Why a [`Request::Join`] failed. The design's eight kinds, and five more: `busy` (the owner's
/// `Busy`), `unconfirmed`, where the app may own the session, and the three refusals of a join
/// that names an application, which `rdx stream` makes too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinFailure {
    /// No RDX app can be had for this build on this computer: none in this build or for this
    /// platform, or none installed and verified.
    AppMissing,
    /// The app this `rdx` pins is not what is installed, or this `rdx` pins none it accepts.
    PinMismatch,
    /// The host does not let this device in.
    NotAllowed,
    /// The host could not be reached, or Tailscale here could not find it.
    Unreachable,
    /// The host asks for a pairing code, or the saved pairing must be made again: a join
    /// never prompts.
    NeedsPairing,
    /// The connection or a code it waited on ran out of time.
    TimedOut,
    /// The app closed the bridge's standard input, or the owner cancelled.
    Canceled,
    /// The host is in use, or the viewer is at its session limit. Added to the design's
    /// kinds: a Retry at once meets the same answer, which `other` would invite.
    Busy,
    /// The session may have been handed over with its acknowledgement lost, or its cleanup is
    /// unconfirmed: the app may own it, so a Retry is the wrong advice. Added to the design's
    /// kinds.
    Unconfirmed,
    /// The join names an application, and this account does not let it stream one: it is
    /// signed out, its sign-in has ended, it holds no plan that includes it, or this build
    /// checks no plan (`rdx_account::Lock`). Nothing was opened.
    AppStreamLocked,
    /// The join names an application, and whether this account's plan lets it stream one
    /// could not be checked: the account service was not reached, or answered with nothing
    /// this build accepts as a plan (`rdx_account::Lock::{Unreachable, Unchecked}`). Nothing
    /// was opened.
    AppStreamUnchecked,
    /// The join names an application, and this computer is no Mac or Windows PC, the only
    /// places `rdx stream` runs (`rdx_words::stream::MACOS_OR_WINDOWS_ONLY`). Nothing was
    /// opened.
    AppStreamUnavailable,
    /// Any other end.
    Other,
}

/// Why a [`Request::GuestOpen`] did not hand its link to the RDX app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestOpenFailure {
    /// No RDX app that opens a guest link can be had for this build on this computer: none in
    /// this build or for this platform (the Linux app opens none yet, `docs/parity.md`, "Guest
    /// links"), or none installed and verified.
    AppMissing,
    /// The app this `rdx` pins is not what is installed, or this `rdx` pins none it accepts.
    PinMismatch,
    /// The app was found, and the link could not be handed to it.
    NotHanded,
}

/// Text that is a secret, such as a connection password: its `Debug` says nothing of it, and it
/// is wiped when dropped. On the wire it is a plain string.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Secret")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

/// What [`Request::Host`] does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostAction {
    /// `rdx host --detach`, with the start flags.
    Background { flags: StartFlags },
    /// `rdx host down`.
    Stop,
    /// `rdx host --daemon`, with the start flags. `elevated` is Windows' `--elevated` or
    /// `--no-elevated`, None for neither; elsewhere it must be None.
    SignInStartup {
        flags: StartFlags,
        elevated: Option<bool>,
    },
    /// `rdx host --daemon-remove`.
    RemoveSignInStartup,
    /// `rdx host reset` (macOS).
    Reset,
    /// `rdx host permissions` (macOS): the running host shows its own permission window, whose
    /// Allow buttons ask macOS for Screen Recording and Accessibility as RDX Host.
    PermissionSetup,
}

/// The settings a start saves first: `--lan`/`--no-lan`, `--audio`/`--no-audio` and
/// `--media-inside-tailscale`/`--no-media-inside-tailscale`. None leaves one as saved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartFlags {
    pub lan: Option<bool>,
    pub audio: Option<bool>,
    pub media_inside_tailscale: Option<bool>,
}

/// The host settings [`Request::Setting`] saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSetting {
    Lan,
    Audio,
    /// Whether connected viewers may forward microphone audio to this host's virtual microphone.
    Mic,
    MediaInsideTailscale,
    /// RDX Hosted: whether the account's page can open this computer (`rdx host web`).
    Web,
    /// Direct peer-to-peer upgrades for Web Connect and guest links (`rdx host p2p`).
    GuestDirectP2p,
    /// Windows: whether the next Start Hosting runs with administrator rights.
    Elevated,
}

/// Health state of this computer's virtual microphone driver, reported by `rdx doctor` and
/// `rdx host mic status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualMicDoctorState {
    Ready,
    RestartRequired,
    Outdated,
    NotInstalled,
    NotVerified,
    Unsupported,
    ThirdPartyAvailable,
}

/// Snapshot of this computer's virtual microphone status for CLI and app-bridge IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualMicStatus {
    pub state: VirtualMicDoctorState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setting_on: Option<bool>,
    #[serde(default)]
    pub active_session: bool,
}

/// What the running host did about a setting [`Request::Setting`] saved. Only the host's own
/// report says it is in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostTook {
    /// No host runs: the next one reads the setting as it starts.
    NoHost,
    /// The host's report shows the new setting in effect.
    Confirmed,
    /// The host follows the setting, and its report did not show the change in time.
    NotConfirmed,
    /// The host keeps the setting it started with: its build does not go by it.
    NotFollowed,
    /// The host could not be asked which one it is, or its report could not be read.
    Unchecked,
}

impl From<HostTook> for rdx_words::app_shell::HostTook {
    fn from(took: HostTook) -> Self {
        match took {
            HostTook::NoHost => Self::NoHost,
            HostTook::Confirmed => Self::Confirmed,
            HostTook::NotConfirmed => Self::NotConfirmed,
            HostTook::NotFollowed => Self::NotFollowed,
            HostTook::Unchecked => Self::Unchecked,
        }
    }
}

/// Why [`Request::Setting`] saved nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotChanged {
    /// Saving the setting failed.
    NotSaved,
    /// The bridge runs with `RDX_STATE_DIR` set, which leaves the installed settings alone.
    Isolated,
}

impl From<NotChanged> for rdx_words::app_shell::NotChanged {
    fn from(reason: NotChanged) -> Self {
        match reason {
            NotChanged::NotSaved => Self::NotSaved,
            NotChanged::Isolated => Self::Isolated,
        }
    }
}

/// Why a hosting change ([`Request::Host`]) did not go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFault {
    /// Background hosting was asked from outside this computer's desktop: a remote login, or
    /// an app one started.
    NeedsDesktop,
    /// The installed host is not one this `rdx` can take or replace.
    NotSetUp,
    /// macOS waits for the person to allow RDX in Login Items.
    LoginItems,
    /// Hosting did not start, for none of the reasons above.
    StartFailed,
    /// Hosting did not stop.
    StopFailed,
    /// Hosting at sign-in was not turned off.
    SignInOffFailed,
    /// A reset or the permission setup did not go through.
    ChangeFailed,
}

impl From<HostFault> for rdx_words::app_bridge::HostFault {
    fn from(fault: HostFault) -> Self {
        match fault {
            HostFault::NeedsDesktop => Self::NeedsDesktop,
            HostFault::NotSetUp => Self::NotSetUp,
            HostFault::LoginItems => Self::LoginItems,
            HostFault::StartFailed => Self::StartFailed,
            HostFault::StopFailed => Self::StopFailed,
            HostFault::SignInOffFailed => Self::SignInOffFailed,
            HostFault::ChangeFailed => Self::ChangeFailed,
        }
    }
}

/// Web Connect's connection password, for the app's Host page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebPasswordState {
    pub set: bool,
    /// What `rdx host web` says of the password: whether one is set, and any pause.
    pub line: String,
}

/// One answer line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Status(Box<Status>),
    QuickStatus(Box<QuickStatus>),
    Done(Done),
    PairingCode(PairingCode),
    Pairings(Pairings),
    GuestLinks(GuestLinks),
    AccountPlan(AccountPlan),
    UpdateCheck(UpdateCheck),
    AccountDevices(AccountDevices),
    AccessList(AccessList),
    /// [`Request::DecodableCodecs`]: bit (id − 1) of each codec this computer decodes in
    /// hardware, the presenters' `RDX_PRESENTER_CODEC_*` ids; H.264's always.
    DecodableCodecs {
        decodable: u32,
    },
    /// [`Request::Setting`]: the setting is saved, and this is what the running host did
    /// about it, as its own report says.
    Setting {
        took: HostTook,
    },
    /// [`Request::Setting`]: the setting was not saved.
    NotChanged {
        reason: NotChanged,
    },
    /// [`Request::Host`]: the change went through, or `fault` says why it did not.
    Hosting {
        fault: Option<HostFault>,
    },
    /// [`Request::GuestOpen`]: the link was handed to the RDX app (`failure` None), or why it
    /// was not.
    GuestOpened {
        failure: Option<GuestOpenFailure>,
    },
    /// The request was not carried out, in one sentence. Nothing was changed.
    Refused {
        sentence: String,
    },
}

/// What a command said and whether it succeeded: the lines it printed, standard output then
/// standard error, in its own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Done {
    pub ok: bool,
    pub lines: Vec<String>,
}

/// This computer, as one read found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    /// The CLI's platform: `macos`, `windows` or `linux`.
    pub platform: String,
    /// The build's channel: `development` or `release`.
    pub channel: String,
    /// The CLI's version line, as `rdx --version` prints it.
    pub version: String,
    /// Whether this build can host at all (a Windows build without a host catalog cannot).
    pub can_host: bool,
    /// Whether this build mints guest links (every development and release build since
    /// guest links shipped in release, behind the guest-link plan; kept for the app).
    pub can_mint_guest_links: bool,
    pub host: HostState,
    pub sign_in_startup: SignInStartup,
    /// The lines `rdx host status` prints.
    pub host_lines: Vec<String>,
    pub lan: SettingState,
    /// None where the platform has no such setting (Linux).
    pub audio: Option<SettingState>,
    /// Whether connected viewers may forward microphone audio (`rdx host mic`); None when
    /// isolated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_mic: Option<SettingState>,
    /// Read-only live status of this computer's virtual microphone driver; None when isolated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_mic: Option<VirtualMicStatus>,
    pub media_inside_tailscale: Option<SettingState>,
    /// RDX Hosted (Web Connect); None where the platform's host takes no web session (Linux).
    pub web: Option<SettingState>,
    /// Whether a connection password guards Web Connect (a file that cannot be read counts as
    /// one), with what `rdx host web` says of it; None where there is no Web Connect.
    pub web_password: Option<WebPasswordState>,
    /// Direct peer-to-peer upgrades for Web Connect and guest links (`rdx host p2p`); None where
    /// the platform's host does not follow it (Linux).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_direct_p2p: Option<SettingState>,
    /// Windows only. None on macOS and Linux. `saved` is None when the file is missing or
    /// unreadable. With no saved file, the switch shows the running host's rights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elevated: Option<SettingState>,
    pub tailscale: TailscaleState,
    pub account: AccountState,
    /// Windows only: whether the host's firewall rules are in place.
    pub firewall: Option<FirewallState>,
}

/// The part of [`Status`] that [`Request::QuickStatus`] reads: the host and its settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuickStatus {
    pub host: HostState,
    /// The lines `rdx host status` prints, with sign-in startup as the request named it.
    pub host_lines: Vec<String>,
    pub lan: SettingState,
    pub audio: Option<SettingState>,
    /// Whether connected viewers may forward microphone audio (`rdx host mic`); None when
    /// isolated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_mic: Option<SettingState>,
    /// Read-only live status of this computer's virtual microphone driver; None when isolated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_mic: Option<VirtualMicStatus>,
    pub media_inside_tailscale: Option<SettingState>,
    pub web: Option<SettingState>,
    pub web_password: Option<WebPasswordState>,
    /// Direct peer-to-peer upgrades for Web Connect and guest links (`rdx host p2p`); None where
    /// the platform's host does not follow it (Linux).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_direct_p2p: Option<SettingState>,
    /// Windows only. None on macOS and Linux. `saved` is None when the file is missing or
    /// unreadable. With no saved file, the switch shows the running host's rights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elevated: Option<SettingState>,
}

impl Status {
    /// Takes what a quick read found, keeping what only a full read reads.
    pub fn take_quick(&mut self, quick: QuickStatus) {
        let QuickStatus {
            host,
            host_lines,
            lan,
            audio,
            host_mic,
            virtual_mic,
            media_inside_tailscale,
            web,
            web_password,
            guest_direct_p2p,
            elevated,
        } = quick;
        self.host = host;
        self.host_lines = host_lines;
        self.lan = lan;
        self.audio = audio;
        self.host_mic = host_mic;
        self.virtual_mic = virtual_mic;
        self.media_inside_tailscale = media_inside_tailscale;
        self.web = web;
        self.web_password = web_password;
        self.guest_direct_p2p = guest_direct_p2p;
        self.elevated = elevated;
    }
}

/// Whether a host runs on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostState {
    NotRunning,
    /// A host is there and could not be read.
    Unreadable,
    /// `RDX_STATE_DIR` is set: the installed host is not read.
    Isolated,
    Running(RunningHost),
}

/// What a running host says of itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunningHost {
    pub start: HostStart,
    /// The sentence a person reads of whether a viewer is connected, from the host's own word.
    pub occupancy: String,
    /// Whether the host's own word is `vacant`: no device is in or being let in, and the last
    /// session's cleanup is confirmed. False for every other word, one this build does not know
    /// included, so a window says a host is ready for devices only when the host said so.
    #[serde(default)]
    pub vacant: bool,
    /// macOS only: Screen Recording and Accessibility as the host reports them.
    pub permissions: Option<HostPermissions>,
    /// Windows only: whether the host runs with administrator rights; None where unread.
    pub elevated: Option<bool>,
    /// The guest links the host holds, where it serves them and holds one.
    pub guest_links: Option<crate::guest::GuestLinks>,
    /// The device in a session with the host, from the record that host saved as the session
    /// began. Only while the host's own word is `in_use` and the record names the instance
    /// that answered; None otherwise, and None says nothing of whether a device is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<HostViewer>,
}

/// A device in a session with this computer's host, as the host recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostViewer {
    /// The device's name: what the host's own whois said of a Tailscale device, or what a
    /// device paired on this network reported of itself while its pairing is listed. None
    /// where neither gave one. Shown in a window, never logged.
    pub name: Option<String>,
    pub route: ViewerRoute,
}

/// How the device reached the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewerRoute {
    Tailscale,
    Lan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStart {
    Foreground,
    Background,
    Stopping,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPermissions {
    pub screen_recording: Grant,
    pub accessibility: Grant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    Granted,
    NotGranted,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInStartup {
    On,
    Off,
    /// macOS: waits for approval in System Settings > General > Login Items.
    NeedsApproval,
    Unread,
    /// Not read: `RDX_STATE_DIR` is set.
    NotRead,
}

/// A saved setting of the host: what the file holds (None where it cannot be read, which
/// takes the narrower meaning) and the line `rdx host lan|audio|media` shows for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingState {
    pub saved: Option<bool>,
    pub lines: Vec<String>,
}

/// The local Tailscale, as the one lookup finds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TailscaleState {
    /// A Tailscale program is asked on this computer.
    pub found: bool,
    /// Its daemon says it runs and is signed in.
    pub running: bool,
    /// What `rdx doctor` says of it, a sentence each.
    pub lines: Vec<String>,
}

/// The RDX account this computer is signed in to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountState {
    /// The email signed in, None where none is.
    pub email: Option<String>,
    /// Who is signed in, as `rdx auth status` first says it. The plan and its guest link use,
    /// which ask the account service, are [`Request::AccountPlan`]'s.
    pub lines: Vec<String>,
}

/// What [`Request::UpdateCheck`] found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCheck {
    /// This `rdx`'s version line, as `rdx --version` prints it.
    pub current: String,
    /// The channel's newest build where it is newer than this one, by its version line.
    pub published: Option<String>,
    /// What `rdx update --check` says of it.
    pub sentence: String,
}

/// The account's plan and what it unlocks: [`Request::AccountPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPlan {
    pub tier: PlanTier,
    /// Why the tier is unknown, in the owner's words; empty where it is known.
    pub lines: Vec<String>,
    /// The guest link use this period; None where it could not be read.
    pub usage: Option<GuestUsage>,
    /// What each premium feature comes to on this plan.
    pub features: Vec<FeatureAccess>,
}

/// The account's plan: Free has no entitled Standard or Unlimited subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanTier {
    Free,
    Standard,
    Unlimited,
    /// Not signed in, or the plan could not be checked: [`AccountPlan::lines`] says which.
    Unknown,
}

/// The account's guest link use in the service's period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestUsage {
    pub used_bytes: u64,
    /// The subscription's cap; None without one.
    pub cap_bytes: Option<u64>,
    /// The cap is soft: past it the links go on.
    pub fair_use: bool,
    /// When the period ends, in seconds since 1970.
    pub period_ends_at: i64,
    /// Guest passes left.
    pub passes: i64,
}

/// One premium feature and whether this plan unlocks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureAccess {
    pub feature: PremiumFeature,
    pub unlocked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiumFeature {
    /// `rdx stream`: needs Standard or Unlimited.
    AppStreaming,
    /// `rdx host guest`: a subscription under its hard cap, or a guest pass.
    GuestLinks,
}

fn default_can_allow() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirewallState {
    /// The host's rules are in place for the program that hosts.
    pub in_place: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub public_network: bool,
    #[serde(default = "default_can_allow", skip_serializing_if = "is_true")]
    pub can_allow: bool,
    pub lines: Vec<String>,
}

/// A pairing code, shown on this computer for the device that pairs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingCode {
    /// `XXXX-XXXX`.
    pub code: String,
    /// Seconds until the code ends.
    pub expires_in_secs: u64,
    /// The `RDX://PAIR/1/` invitation the phone scans, where the host has a LAN address.
    pub invitation: Option<String>,
    /// What `rdx host code` says beside the code.
    pub lines: Vec<String>,
}

impl std::fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingCode")
            .field("code", &"<redacted>")
            .field("expires_in_secs", &self.expires_in_secs)
            .field(
                "invitation",
                &self.invitation.as_ref().map(|_| "<redacted>"),
            )
            .field("lines", &self.lines)
            .finish()
    }
}

impl Drop for PairingCode {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.code);
        if let Some(invitation) = &mut self.invitation {
            zeroize::Zeroize::zeroize(invitation);
        }
    }
}

/// The saved LAN pairings, as `rdx devices --json` lists them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pairings {
    pub pairings: Vec<Pairing>,
    /// Warnings under the list, such as names that could not be read.
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pairing {
    /// The id, which `PairingName` and `PairingForget` take.
    pub id: String,
    /// `joinable_host` (this computer joins it) or `controls_this_computer`.
    pub relationship: String,
    /// `paired`, `pending` or `forgotten`.
    pub status: String,
    /// What `rdx devices` lists it as: its name, marked `~` where nobody typed it here, or
    /// what is known of it without one.
    pub label: String,
    /// The name saved on this computer, where there is one.
    pub name: Option<String>,
    /// Whether a person typed that name.
    pub is_typed_name: bool,
    /// The last saved address of a host this computer joins.
    pub address: Option<String>,
}

/// The owner's guest links where billing lists them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestLinks {
    pub links: Vec<GuestLinkRow>,
    pub lines: Vec<String>,
}

/// One link, in the words of its row in `rdx host guest list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestLinkRow {
    /// The id `GuestRevoke` takes.
    pub id: String,
    /// The computer it shares, as billing lists it.
    pub computer: String,
    /// `View` or `Control`, or `-` where billing does not say.
    pub access: String,
    pub made: String,
    pub expires: String,
    pub last_used: String,
    /// `Active`, `In use`, `Ended`, `Revoked` or `Expired`.
    pub status: String,
    /// Whether it is live, so that a revoke has something to do.
    pub is_live: bool,
}

/// The devices the account is signed in on, in the service's order, last used first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountDevices {
    pub devices: Vec<AccountDevice>,
}

/// One device, in the words of its row in `rdx auth devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountDevice {
    /// The start of its id that `AccountRevoke` takes, as the list shows it.
    pub id: String,
    /// The service's name for it, such as `rdx on macOS`.
    pub name: String,
    pub signed_in: String,
    /// None where the service sent no time it could read.
    pub last_active: Option<String>,
    pub ip: Option<String>,
    /// This computer, which `AccountRevoke` does not sign out: signing out does.
    pub is_current: bool,
}

/// Who this computer's host lets in over Tailscale: [`Request::AccessList`]. Data only; the
/// app words it. The device names are the only text in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessList {
    /// What is known of the running host, which says what the grants below come to.
    pub rule: AccessRule,
    /// The owner's other devices that Tailscale lists, then each device the host refused that
    /// it does not, in the order `rdx host access` lists them (by name). Never this computer.
    pub devices: Vec<AccessDevice>,
    /// Why the local Tailscale could not be read; None where it was read. Refused devices are
    /// still listed then, with an unknown grant. Never left out: a line without it would read
    /// as a Tailscale that was read.
    #[serde(deserialize_with = "present")]
    pub unread: Option<TailscaleUnread>,
    /// The host's list of the devices it refused could not be read.
    pub refused_unreadable: bool,
}

/// What is known of the running host and the access rule, as `rdx host access` judges it.
/// Only [`AccessRule::NoHost`], [`AccessRule::GrantedOnly`] and [`AccessRule::Nobody`] state
/// the rule as the running host's (or the next one's).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRule {
    /// No host runs: the next one lets in only devices granted access.
    NoHost,
    /// The running host's report names it: it lets in only devices granted access.
    GrantedOnly,
    /// The running host's report names it and says it finds no Tailscale program it asks: it
    /// lets nobody in over Tailscale.
    Nobody,
    /// A host from before the access rule: it admits every device on the owner's Tailscale
    /// account.
    Older,
    /// A host runs and could not be checked.
    Unchecked,
    /// `RDX_STATE_DIR` is set: neither the running host nor the refused devices are read.
    Isolated,
}

impl From<AccessRule> for rdx_words::app_shell::AccessRule {
    fn from(rule: AccessRule) -> Self {
        match rule {
            AccessRule::NoHost => Self::NoHost,
            AccessRule::GrantedOnly => Self::GrantedOnly,
            AccessRule::Nobody => Self::Nobody,
            AccessRule::Older => Self::Older,
            AccessRule::Unchecked => Self::Unchecked,
            AccessRule::Isolated => Self::Isolated,
        }
    }
}

/// One device of an [`AccessList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessDevice {
    /// The device's own name, cleaned, with the name Tailscale gives it in front where two
    /// devices report one name (that name alone where the device has none of its own). None
    /// where it has no name at all: the app words that itself, and no placeholder of the
    /// command's crosses. It names one of the owner's devices: shown as text, never logged,
    /// never sent back. Never left out.
    #[serde(deserialize_with = "present")]
    pub name: Option<String>,
    pub grant: AccessGrant,
    /// How many seconds ago the host last refused it; None where it has not. Never left out.
    #[serde(deserialize_with = "present")]
    pub refused_secs_ago: Option<u64>,
}

/// An optional field that must still be in the line, as `null` where it has no value: serde
/// otherwise reads a missing one as None.
fn present<'de, D, T>(read: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(read)
}

/// What the local Tailscale says a device holds toward this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessGrant {
    Granted,
    NotGranted,
    /// Granted with a value this build cannot read, which lets the device in nowhere.
    NotUnderstood,
    /// Tailscale gave no answer about the device, or not one that shows it as the owner's.
    Unknown,
}

/// Why the local Tailscale could not be read for an [`AccessList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailscaleUnread {
    /// RDX finds no Tailscale program where it looks for one.
    NotFound,
    /// RDX found a program, or Tailscale's own endpoint, and does not ask it.
    Refused,
    /// Tailscale was asked and gave no list.
    NoAnswer,
}

impl From<TailscaleUnread> for rdx_words::app_shell::TailscaleUnread {
    fn from(unread: TailscaleUnread) -> Self {
        match unread {
            TailscaleUnread::NotFound => Self::NotFound,
            TailscaleUnread::Refused => Self::Refused,
            TailscaleUnread::NoAnswer => Self::NoAnswer,
        }
    }
}

/// One line the bridge writes while a guest link lives.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum GuestEvent {
    /// Something to say before the link exists, such as that a plan is being asked for.
    Note { line: String },
    /// A step the host reported, and its line.
    Report {
        report: crate::guest::GuestReport,
        line: String,
    },
    /// The link's address, once the host waits at the splice (and billing registered it).
    /// It carries the link's secret: show it, copy it, never log it.
    Ready { url: String },
    /// The last line. `ok` is false where the link failed (refused, screen failed, host
    /// stopped, billing refused it, host lost) rather than ending by its deadline, by being
    /// turned off or by a revoke.
    Ended { ok: bool, line: Option<String> },
}

impl std::fmt::Debug for GuestEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Note { line } => f.debug_struct("Note").field("line", line).finish(),
            Self::Report { report, line } => f
                .debug_struct("Report")
                .field("report", report)
                .field("line", line)
                .finish(),
            Self::Ready { url: _ } => f.debug_struct("Ready").field("url", &"<redacted>").finish(),
            Self::Ended { ok, line } => f
                .debug_struct("Ended")
                .field("ok", ok)
                .field("line", line)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A password the app sends is a plain string on the wire, and nothing of it is in Debug.
    #[test]
    fn a_password_request_travels_as_text_and_debug_says_nothing_of_it() {
        let request = Request::WebPassword {
            password: Secret::new("correct horse"),
        };
        let wire = serde_json::to_string(&Envelope::new(request.clone())).unwrap();
        assert!(wire.contains(r#""password":"correct horse""#), "{wire}");
        assert_eq!(
            serde_json::from_str::<Envelope<Request>>(&wire)
                .unwrap()
                .body,
            request
        );
        assert!(!format!("{request:?}").contains("horse"));
    }

    fn round_trip<T>(value: &Envelope<T>) -> String
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let line = serde_json::to_string(value).unwrap();
        let back: Envelope<T> = serde_json::from_str(&line).unwrap();
        assert_eq!(&back, value);
        line
    }

    /// The Swift app decodes these lines with its own types, so their shape is the contract:
    /// a change here that the app does not follow fails this first.
    #[test]
    fn requests_and_answers_have_the_shape_the_apps_decode() {
        assert_eq!(
            round_trip(&Envelope::new(Request::Status)),
            r#"{"v":1,"op":"status"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Host {
                action: HostAction::Background {
                    flags: StartFlags {
                        lan: Some(true),
                        ..StartFlags::default()
                    }
                }
            })),
            r#"{"v":1,"op":"host","action":{"action":"background","flags":{"lan":true,"audio":null,"media_inside_tailscale":null}}}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Setting {
                setting: HostSetting::MediaInsideTailscale,
                on: false
            })),
            r#"{"v":1,"op":"setting","setting":"media_inside_tailscale","on":false}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Setting {
                setting: HostSetting::GuestDirectP2p,
                on: true
            })),
            r#"{"v":1,"op":"setting","setting":"guest_direct_p2p","on":true}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Setting {
                setting: HostSetting::Mic,
                on: false
            })),
            r#"{"v":1,"op":"setting","setting":"mic","on":false}"#
        );
        let status = VirtualMicStatus {
            state: VirtualMicDoctorState::Ready,
            driver_version: Some("1.0.0".into()),
            setting_on: Some(true),
            active_session: false,
        };
        let status_json = serde_json::to_string(&status).unwrap();
        assert_eq!(
            status_json,
            r#"{"state":"ready","driver_version":"1.0.0","setting_on":true,"active_session":false}"#
        );
        assert_eq!(
            serde_json::from_str::<VirtualMicStatus>(&status_json).unwrap(),
            status
        );
        for (state, word) in [
            (VirtualMicDoctorState::Ready, r#""ready""#),
            (
                VirtualMicDoctorState::RestartRequired,
                r#""restart_required""#,
            ),
            (VirtualMicDoctorState::Outdated, r#""outdated""#),
            (VirtualMicDoctorState::NotInstalled, r#""not_installed""#),
            (VirtualMicDoctorState::NotVerified, r#""not_verified""#),
            (VirtualMicDoctorState::Unsupported, r#""unsupported""#),
            (
                VirtualMicDoctorState::ThirdPartyAvailable,
                r#""third_party_available""#,
            ),
        ] {
            let encoded = serde_json::to_string(&state).unwrap();
            assert_eq!(encoded, word);
            assert_eq!(
                serde_json::from_str::<VirtualMicDoctorState>(&encoded).unwrap(),
                state
            );
        }
        assert_eq!(
            round_trip(&Envelope::new(Request::InstallVirtualMic)),
            r#"{"v":1,"op":"install_virtual_mic"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::UninstallVirtualMic)),
            r#"{"v":1,"op":"uninstall_virtual_mic"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::GuestCreate {
                seconds: Some(3600),
                input: true,
                audio: false,
                mic: true,
            })),
            r#"{"v":1,"op":"guest_create","seconds":3600,"input":true,"audio":false,"mic":true}"#
        );
        let guest_without_mic: Envelope<Request> = serde_json::from_str(
            r#"{"v":1,"op":"guest_create","seconds":3600,"input":true,"audio":false}"#,
        )
        .unwrap();
        assert_eq!(
            guest_without_mic.body,
            Request::GuestCreate {
                seconds: Some(3600),
                input: true,
                audio: false,
                mic: false,
            }
        );
        assert_eq!(
            round_trip(&Envelope::new(Answer::Done(Done {
                ok: true,
                lines: vec!["Saved.".into()]
            }))),
            r#"{"v":1,"answer":"done","ok":true,"lines":["Saved."]}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Answer::Refused {
                sentence: "No.".into()
            })),
            r#"{"v":1,"answer":"refused","sentence":"No."}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(GuestEvent::Report {
                report: crate::guest::GuestReport::Waiting,
                line: "Waiting.".into()
            })),
            r#"{"v":1,"event":"report","report":{"step":"waiting"},"line":"Waiting."}"#
        );
    }

    /// The Mac app's Allow beside a permission sends this line (`BridgeRequest.permissionSetup`).
    #[test]
    fn the_permission_setup_request_has_the_shape_the_mac_app_sends() {
        assert_eq!(
            round_trip(&Envelope::new(Request::Host {
                action: HostAction::PermissionSetup
            })),
            r#"{"v":1,"op":"host","action":{"action":"permission_setup"}}"#
        );
    }

    #[test]
    fn the_account_device_and_quality_requests_have_the_shape_the_apps_decode() {
        assert_eq!(
            round_trip(&Envelope::new(Request::AccountDeviceList)),
            r#"{"v":1,"op":"account_device_list"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::AccountRevoke {
                id: "0a1b2c3d".into()
            })),
            r#"{"v":1,"op":"account_revoke","id":"0a1b2c3d"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::AccountRevokeOthers)),
            r#"{"v":1,"op":"account_revoke_others"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::QualityReset {
                device: "Studio Mac".into()
            })),
            r#"{"v":1,"op":"quality_reset","device":"Studio Mac"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::QualityResetAll)),
            r#"{"v":1,"op":"quality_reset_all"}"#
        );
        // A reset that names no device is refused, never read as every device.
        for line in [
            r#"{"v":1,"op":"quality_reset"}"#,
            r#"{"v":1,"op":"quality_reset","device":null}"#,
        ] {
            let read: Result<Envelope<Request>, _> = serde_json::from_str(line);
            assert!(read.is_err(), "{line}");
        }
        assert_eq!(
            round_trip(&Envelope::new(Answer::AccountDevices(AccountDevices {
                devices: vec![AccountDevice {
                    id: "0a1b2c3d".into(),
                    name: "rdx on macOS".into(),
                    signed_in: "2 days ago".into(),
                    last_active: None,
                    ip: Some("192.0.2.1".into()),
                    is_current: true,
                }]
            }))),
            r#"{"v":1,"answer":"account_devices","devices":[{"id":"0a1b2c3d","name":"rdx on macOS","signed_in":"2 days ago","last_active":null,"ip":"192.0.2.1","is_current":true}]}"#
        );
    }

    /// A viewer-settings page lists the codecs `rdx viewer codec` lists, which only the CLI
    /// probes (`hardware_codecs`): it asks the bridge and reads the bits back. No app asks yet;
    /// the request stays for the GPUI interface's settings.
    #[test]
    fn the_decodable_codecs_request_and_answer_have_the_shape_the_interface_decodes() {
        assert_eq!(
            round_trip(&Envelope::new(Request::DecodableCodecs)),
            r#"{"v":1,"op":"decodable_codecs"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Answer::DecodableCodecs { decodable: 0b111 })),
            r#"{"v":1,"answer":"decodable_codecs","decodable":7}"#
        );
        let unsaid: Result<Envelope<Answer>, _> =
            serde_json::from_str(r#"{"v":1,"answer":"decodable_codecs"}"#);
        assert!(unsaid.is_err(), "an answer that names no codecs is refused");
    }

    /// Paste Guest Link: the interface hands a link to the app through the bridge and reads
    /// whether it was handed, and why not, as words of the wire's own. The link travels as
    /// text, a line with a field the bridge does not read is refused, and nothing of the link
    /// is in `Debug`.
    #[test]
    fn the_guest_open_request_and_answer_have_the_shape_the_interface_decodes() {
        let request = Request::GuestOpen {
            link: Secret::new("https://relay.example.com/g/abc#secret"),
        };
        assert_eq!(
            round_trip(&Envelope::new(request.clone())),
            r##"{"v":1,"op":"guest_open","link":"https://relay.example.com/g/abc#secret"}"##
        );
        let said = format!("{request:?}");
        assert!(
            !said.contains("relay") && !said.contains("abc") && !said.contains("secret"),
            "{said}"
        );
        for line in [
            r#"{"v":1,"op":"guest_open"}"#,
            r#"{"v":1,"op":"guest_open","link":"https://relay.example.com/g/abc","app":"x"}"#,
        ] {
            let read: Result<Envelope<Request>, _> = serde_json::from_str(line);
            assert!(read.is_err(), "{line}");
        }
        assert_eq!(
            round_trip(&Envelope::new(Answer::GuestOpened { failure: None })),
            r#"{"v":1,"answer":"guest_opened","failure":null}"#
        );
        for (failure, word) in [
            (GuestOpenFailure::AppMissing, "app_missing"),
            (GuestOpenFailure::PinMismatch, "pin_mismatch"),
            (GuestOpenFailure::NotHanded, "not_handed"),
        ] {
            assert_eq!(
                round_trip(&Envelope::new(Answer::GuestOpened {
                    failure: Some(failure)
                })),
                format!(r#"{{"v":1,"answer":"guest_opened","failure":"{word}"}}"#)
            );
        }
    }

    /// The hub draws who has access from data and words it itself (issue #618): the answer
    /// carries the rule, each device's name, grant and time, and why Tailscale was not read,
    /// and no sentence, command or node. A line missing a part, or with one the bridge does
    /// not send, is refused rather than drawn as less than it says.
    #[test]
    fn the_access_list_request_and_answer_have_the_shape_the_interface_decodes() {
        assert_eq!(
            round_trip(&Envelope::new(Request::AccessList)),
            r#"{"v":1,"op":"access_list"}"#
        );
        let list = AccessList {
            rule: AccessRule::Nobody,
            devices: vec![
                AccessDevice {
                    name: Some("Garden Tablet".into()),
                    grant: AccessGrant::NotUnderstood,
                    refused_secs_ago: Some(300),
                },
                AccessDevice {
                    name: None,
                    grant: AccessGrant::Unknown,
                    refused_secs_ago: None,
                },
            ],
            unread: Some(TailscaleUnread::NoAnswer),
            refused_unreadable: true,
        };
        assert_eq!(
            round_trip(&Envelope::new(Answer::AccessList(list))),
            r#"{"v":1,"answer":"access_list","rule":"nobody","devices":[{"name":"Garden Tablet","grant":"not_understood","refused_secs_ago":300},{"name":null,"grant":"unknown","refused_secs_ago":null}],"unread":"no_answer","refused_unreadable":true}"#
        );
        for line in [
            r#"{"v":1,"answer":"access_list","devices":[],"unread":null,"refused_unreadable":false}"#,
            r#"{"v":1,"answer":"access_list","rule":"granted_only","devices":[{"name":"Den","grant":"granted"}],"unread":null,"refused_unreadable":false}"#,
            r#"{"v":1,"answer":"access_list","rule":"granted_only","devices":[],"refused_unreadable":false}"#,
            r#"{"v":1,"answer":"access_list","rule":"granted_only","devices":[{"grant":"granted","refused_secs_ago":null}],"unread":null,"refused_unreadable":false}"#,
            r#"{"v":1,"answer":"access_list","rule":"granted_only","devices":[],"unread":null,"refused_unreadable":false,"lines":[]}"#,
            r#"{"v":1,"answer":"access_list","rule":"granted_only","devices":[{"name":"Den","grant":"granted","refused_secs_ago":null,"node":"n1"}],"unread":null,"refused_unreadable":false}"#,
            r#"{"v":1,"answer":"access_list","rule":"everyone","devices":[],"unread":null,"refused_unreadable":false}"#,
        ] {
            let read: Result<Envelope<Answer>, _> = serde_json::from_str(line);
            assert!(read.is_err(), "{line}");
        }
    }

    #[test]
    fn the_update_requests_and_the_check_answer_have_the_shape_the_apps_decode() {
        assert_eq!(
            round_trip(&Envelope::new(Request::UpdateCheck)),
            r#"{"v":1,"op":"update_check"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Update { app_pid: Some(42) })),
            r#"{"v":1,"op":"update","app_pid":42}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Update { app_pid: None })),
            r#"{"v":1,"op":"update","app_pid":null}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Answer::UpdateCheck(UpdateCheck {
                current: "rdx 0.1.0 (a)".into(),
                published: Some("rdx 0.1.0 (b)".into()),
                sentence: "rdx 0.1.0 (a) → rdx 0.1.0 (b)".into(),
            }))),
            r#"{"v":1,"answer":"update_check","current":"rdx 0.1.0 (a)","published":"rdx 0.1.0 (b)","sentence":"rdx 0.1.0 (a) → rdx 0.1.0 (b)"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::RemoteUpdate {
                machine: "studio".into(),
                check: true
            })),
            r#"{"v":1,"op":"remote_update","machine":"studio","check":true}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Repair { app_pid: Some(42) })),
            r#"{"v":1,"op":"repair","app_pid":42}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::Repair { app_pid: None })),
            r#"{"v":1,"op":"repair","app_pid":null}"#
        );
        // The request an earlier app sent is refused, not taken as an update.
        let old: Result<Envelope<Request>, _> =
            serde_json::from_str(r#"{"v":1,"op":"update","check":true}"#);
        assert!(old.is_err());
        assert_eq!(
            round_trip(&Envelope::new(Request::QuickStatus {
                sign_in_startup: SignInStartup::NeedsApproval
            })),
            r#"{"v":1,"op":"quick_status","sign_in_startup":"needs_approval"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Request::WatchStatus {
                sign_in_startup: SignInStartup::Off
            })),
            r#"{"v":1,"op":"watch_status","sign_in_startup":"off"}"#
        );
        assert_eq!(
            round_trip(&Envelope::new(Answer::QuickStatus(Box::new(quick(true))))),
            r#"{"v":1,"answer":"quick_status","host":{"state":"not_running"},"host_lines":["No host is running on this computer."],"lan":{"saved":true,"lines":["LAN on."]},"audio":null,"media_inside_tailscale":null,"web":null,"web_password":null}"#
        );
        let mut with_p2p = quick(true);
        with_p2p.guest_direct_p2p = Some(setting(true, "Direct P2P on."));
        assert_eq!(
            round_trip(&Envelope::new(Answer::QuickStatus(Box::new(with_p2p)))),
            r#"{"v":1,"answer":"quick_status","host":{"state":"not_running"},"host_lines":["No host is running on this computer."],"lan":{"saved":true,"lines":["LAN on."]},"audio":null,"media_inside_tailscale":null,"web":null,"web_password":null,"guest_direct_p2p":{"saved":true,"lines":["Direct P2P on."]}}"#
        );
    }

    /// A setting's switch is answered with what the running host did about it, or why it was
    /// not saved, in words of the wire's own and no line of `rdx`.
    #[test]
    fn a_settings_answer_has_the_shape_the_apps_decode() {
        assert_eq!(
            round_trip(&Envelope::new(Answer::Setting {
                took: HostTook::NotFollowed
            })),
            r#"{"v":1,"answer":"setting","took":"not_followed"}"#
        );
        for (took, word) in [
            (HostTook::NoHost, "no_host"),
            (HostTook::Confirmed, "confirmed"),
            (HostTook::NotConfirmed, "not_confirmed"),
            (HostTook::Unchecked, "unchecked"),
        ] {
            let said = round_trip(&Envelope::new(Answer::Setting { took }));
            assert_eq!(
                said,
                format!(r#"{{"v":1,"answer":"setting","took":"{word}"}}"#)
            );
        }
        assert_eq!(
            round_trip(&Envelope::new(Answer::NotChanged {
                reason: NotChanged::Isolated
            })),
            r#"{"v":1,"answer":"not_changed","reason":"isolated"}"#
        );
    }

    #[test]
    fn a_hosting_answer_carries_its_fault_and_no_lines() {
        assert_eq!(
            round_trip(&Envelope::new(Answer::Hosting { fault: None })),
            r#"{"v":1,"answer":"hosting","fault":null}"#
        );
        for (fault, word) in [
            (HostFault::NeedsDesktop, "needs_desktop"),
            (HostFault::NotSetUp, "not_set_up"),
            (HostFault::LoginItems, "login_items"),
            (HostFault::StartFailed, "start_failed"),
            (HostFault::StopFailed, "stop_failed"),
            (HostFault::SignInOffFailed, "sign_in_off_failed"),
            (HostFault::ChangeFailed, "change_failed"),
        ] {
            let said = round_trip(&Envelope::new(Answer::Hosting { fault: Some(fault) }));
            assert_eq!(
                said,
                format!(r#"{{"v":1,"answer":"hosting","fault":"{word}"}}"#)
            );
        }
    }

    fn setting(saved: bool, line: &str) -> SettingState {
        SettingState {
            saved: Some(saved),
            lines: vec![line.into()],
        }
    }

    fn quick(lan: bool) -> QuickStatus {
        QuickStatus {
            host: HostState::NotRunning,
            host_lines: vec!["No host is running on this computer.".into()],
            lan: setting(lan, if lan { "LAN on." } else { "LAN off." }),
            audio: None,
            host_mic: None,
            virtual_mic: None,
            media_inside_tailscale: None,
            web: None,
            web_password: None,
            guest_direct_p2p: None,
            elevated: None,
        }
    }

    fn full() -> Status {
        Status {
            platform: "macos".into(),
            channel: "development".into(),
            version: "rdx 0.2.0 (a)".into(),
            can_host: true,
            can_mint_guest_links: true,
            host: HostState::Unreadable,
            sign_in_startup: SignInStartup::On,
            host_lines: vec!["A host is there and could not be read just now.".into()],
            lan: setting(false, "LAN off."),
            audio: Some(setting(true, "Sound on.")),
            host_mic: Some(setting(true, "")),
            virtual_mic: Some(VirtualMicStatus {
                state: VirtualMicDoctorState::NotInstalled,
                driver_version: None,
                setting_on: Some(true),
                active_session: false,
            }),
            media_inside_tailscale: Some(setting(false, "Media off.")),
            web: Some(setting(true, "Web on.")),
            web_password: Some(WebPasswordState {
                set: true,
                line: "A password is set.".into(),
            }),
            guest_direct_p2p: Some(setting(true, "Direct P2P on.")),
            tailscale: TailscaleState {
                found: true,
                running: true,
                lines: vec![],
            },
            account: AccountState {
                email: Some("owner@example.com".into()),
                lines: vec!["Signed in.".into()],
            },
            firewall: None,
            elevated: None,
        }
    }

    fn device(text: &str) -> Result<TailscaleDevice, InvalidTarget> {
        TailscaleDevice::try_from(text.to_owned())
    }

    fn pairing(text: &str) -> Result<PairingId, InvalidTarget> {
        PairingId::try_from(text.to_owned())
    }

    fn app(text: &str) -> Result<AppId, InvalidApp> {
        AppId::try_from(text.to_owned())
    }

    /// The interface writes these lines and reads these events through
    /// `rdx_ops::ops_client::OpsClient::join`: their shape is the contract.
    #[test]
    fn a_join_and_its_events_have_the_shape_the_interface_uses() {
        let tailscale = JoinTarget::Tailscale {
            device: device("studio").unwrap(),
        };
        assert_eq!(
            round_trip(&Envelope::new(Request::Join {
                target: tailscale,
                display: None,
                app: None,
            })),
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"studio"},"display":null}"#
        );
        let saved = JoinTarget::Pairing {
            id: pairing("0f0f0f0f0f0f").unwrap(),
        };
        assert_eq!(
            round_trip(&Envelope::new(Request::Join {
                target: saved,
                display: Some(2),
                app: None,
            })),
            r#"{"v":1,"op":"join","target":{"kind":"pairing","id":"0f0f0f0f0f0f"},"display":2}"#
        );
        let studio = JoinTarget::Tailscale {
            device: device("studio").unwrap(),
        };
        assert_eq!(
            round_trip(&Envelope::new(Request::Join {
                target: studio,
                display: None,
                app: Some(app("com.apple.TextEdit").unwrap()),
            })),
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"studio"},"display":null,"app":"com.apple.TextEdit"}"#
        );
        for (event, line) in [
            (JoinEvent::Preparing, r#"{"v":1,"event":"preparing"}"#),
            (JoinEvent::Launching, r#"{"v":1,"event":"launching"}"#),
            (JoinEvent::HandedOver, r#"{"v":1,"event":"handed_over"}"#),
        ] {
            assert_eq!(round_trip(&Envelope::new(event)), line);
        }
        for (kind, word) in [
            (JoinFailure::AppMissing, "app_missing"),
            (JoinFailure::PinMismatch, "pin_mismatch"),
            (JoinFailure::NotAllowed, "not_allowed"),
            (JoinFailure::Unreachable, "unreachable"),
            (JoinFailure::NeedsPairing, "needs_pairing"),
            (JoinFailure::TimedOut, "timed_out"),
            (JoinFailure::Canceled, "canceled"),
            (JoinFailure::Busy, "busy"),
            (JoinFailure::Unconfirmed, "unconfirmed"),
            (JoinFailure::AppStreamLocked, "app_stream_locked"),
            (JoinFailure::AppStreamUnchecked, "app_stream_unchecked"),
            (JoinFailure::AppStreamUnavailable, "app_stream_unavailable"),
            (JoinFailure::Other, "other"),
        ] {
            assert_eq!(
                round_trip(&Envelope::new(JoinEvent::Failed { kind })),
                format!(r#"{{"v":1,"event":"failed","kind":"{word}"}}"#)
            );
        }
    }

    /// A target is a tailnet device as the directory names it: an address of the ranges
    /// Tailscale assigns, in its canonical text, or a DNS-shaped name. Everything else, and a
    /// LAN address above all (which `rdx join` would route on the LAN), is no target.
    #[test]
    fn a_tailscale_device_is_a_tailnet_address_or_a_name_and_nothing_else() {
        let longest = [
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(61),
        ]
        .join(".");
        assert_eq!(longest.len(), 253);
        // The ranges Tailscale assigns and the private ones are built, never written out: the
        // privacy check refuses them as text.
        let v4 = |a, b, c, d| std::net::Ipv4Addr::new(a, b, c, d).to_string();
        let v6 = |third, last| std::net::Ipv6Addr::new(0xfd7a, 0x115c, third, 0, 0, 0, 0, last);
        let tailnet = v4(100, 64, 0, 1);
        let tailnet_v6 = v6(0xa1e0, 1).to_string();
        let taken = [
            tailnet.clone(),
            v4(100, 127, 255, 254),
            tailnet_v6.clone(),
            v6(0xa1e0, 0xb240).to_string(),
            "studio".into(),
            "Studio-Mac".into(),
            "studio.example-tailnet.ts.net".into(),
            "123".into(),
            "x".into(),
            longest.clone(),
        ];
        for taken in taken {
            assert!(device(&taken).is_ok(), "{taken} was refused");
        }
        let link_local = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let refused = [
            String::new(),
            v4(192, 168, 1, 20),
            v4(10, 0, 0, 5),
            v4(172, 16, 0, 9),
            "203.0.113.7".into(),
            v4(100, 63, 255, 255),
            v4(100, 128, 0, 1),
            format!("{tailnet}:49379"),
            format!("[{tailnet_v6}]"),
            format!("[{tailnet_v6}]:49379"),
            // Not its canonical text: a zero group the canonical form drops, and upper case.
            tailnet_v6.replace("::", ":0::"),
            tailnet_v6.to_uppercase(),
            v6(0xa1e1, 1).to_string(),
            "2001:db8::1".into(),
            format!("::ffff:{tailnet}"),
            format!("{link_local}%en0"),
            "1.2.3".into(),
            tailnet.replacen(".64.", ".064.", 1),
            "-x".into(),
            "x-".into(),
            "studio.-x".into(),
            "studio..ts.net".into(),
            "studio.".into(),
            ".studio".into(),
            "a b".into(),
            " studio".into(),
            "studio\n".into(),
            "a\u{7}".into(),
            "stüdio".into(),
            "studio_mac".into(),
            "studio:49379".into(),
            "--all".into(),
            format!("{longest}e"),
            "a".repeat(64),
        ];
        for refused in refused {
            assert_eq!(
                device(&refused),
                Err(InvalidTarget),
                "{refused:?} was taken"
            );
        }
    }

    #[test]
    fn a_pairing_id_is_exactly_twelve_lowercase_hex_digits() {
        assert!(pairing("0f0f0f0f0f0f").is_ok());
        assert!(pairing("0123456789ab").is_ok());
        for refused in [
            "",
            "0f0f0f0f0f0",
            "0f0f0f0f0f0f0",
            "0F0F0F0F0F0F",
            "0f0f0f0f0f0g",
            " 0f0f0f0f0f0f",
            "0f0f-0f0f0f0f",
            "lan:0f0f0f0f0f0f",
        ] {
            assert_eq!(
                pairing(refused),
                Err(InvalidTarget),
                "{refused:?} was taken"
            );
        }
    }

    /// An application a join shows alone is what an open of the viewer owner may name (a Mac's
    /// bundle identifier, a PC's program file name) and nothing else, and a join line that
    /// names anything else is unreadable.
    #[test]
    fn a_join_app_is_one_an_open_may_name_and_nothing_else() {
        for taken in [
            "com.apple.TextEdit".to_owned(),
            "notepad.exe".into(),
            "Calculator".into(),
            "a".into(),
            "a".repeat(255),
        ] {
            assert!(app(&taken).is_ok(), "{taken} was refused");
        }
        for refused in [
            String::new(),
            "a".repeat(256),
            "com.apple/../x".into(),
            "Text Edit".into(),
            " com.apple.TextEdit".into(),
            "com.apple.TextEdit\n".into(),
            "stüdio".into(),
            "com_apple".into(),
            "C:\\x.exe".into(),
        ] {
            assert_eq!(app(&refused), Err(InvalidApp), "{refused:?} was taken");
        }
        for line in [
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"studio"},"display":null,"app":""}"#,
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"studio"},"display":null,"app":"a b"}"#,
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"studio"},"display":null,"app":7}"#,
        ] {
            let read: Result<Envelope<Request>, _> = serde_json::from_str(line);
            assert!(read.is_err(), "{line}");
        }
    }

    /// The bridge reads no target the interface could not have built: a line that names one
    /// is unreadable, as is a target with a field of another kind or one more.
    #[test]
    fn a_join_line_with_a_target_that_is_not_one_is_unreadable() {
        let lan = std::net::Ipv4Addr::new(192, 168, 1, 20);
        let lan = format!(
            r#"{{"v":1,"op":"join","target":{{"kind":"tailscale","device":"{lan}"}},"display":null}}"#
        );
        for line in [
            lan.as_str(),
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"-x"},"display":null}"#,
            r#"{"v":1,"op":"join","target":{"kind":"pairing","id":"0F0F0F0F0F0F"},"display":null}"#,
            r#"{"v":1,"op":"join","target":{"kind":"pairing","device":"studio"},"display":null}"#,
            r#"{"v":1,"op":"join","target":{"kind":"lan","address":"192.0.2.7"},"display":null}"#,
            r#"{"v":1,"op":"join","target":{"kind":"tailscale","device":"studio","port":1},"display":null}"#,
            r#"{"v":1,"op":"join","target":"studio","display":null}"#,
        ] {
            let read: Result<Envelope<Request>, _> = serde_json::from_str(line);
            assert!(read.is_err(), "{line}");
        }
    }

    /// Nothing of a target reaches a log through `Debug`: host-influenced names are never
    /// logged.
    #[test]
    fn a_join_target_says_nothing_of_its_device_or_pairing_in_debug() {
        let request = Request::Join {
            target: JoinTarget::Tailscale {
                device: device("studio").unwrap(),
            },
            display: None,
            app: Some(app("com.example.Studio").unwrap()),
        };
        let pinned = JoinTarget::Pairing {
            id: pairing("0f0f0f0f0f0f").unwrap(),
        };
        let said = format!("{request:?} {pinned:?}");
        assert!(
            !said.contains("tudio") && !said.contains("0f0f") && !said.contains("example"),
            "{said}"
        );
    }

    /// A quick read replaces exactly what it read, and keeps what only a full read reads
    /// (sign-in startup, Tailscale, the account, the firewall, the build).
    #[test]
    fn a_quick_read_replaces_only_what_it_read() {
        let mut status = full();
        let mut next_quick = quick(true);
        next_quick.host_mic = Some(setting(false, ""));
        next_quick.virtual_mic = Some(VirtualMicStatus {
            state: VirtualMicDoctorState::Ready,
            driver_version: Some("1.0.0".into()),
            setting_on: Some(false),
            active_session: false,
        });
        status.take_quick(next_quick.clone());
        let mut expected = full();
        expected.host = HostState::NotRunning;
        expected.host_lines = vec!["No host is running on this computer.".into()];
        expected.lan = setting(true, "LAN on.");
        expected.audio = None;
        expected.host_mic = next_quick.host_mic;
        expected.virtual_mic = next_quick.virtual_mic;
        expected.media_inside_tailscale = None;
        expected.web = None;
        expected.web_password = None;
        expected.guest_direct_p2p = None;
        assert_eq!(status, expected);
    }

    #[test]
    fn secret_carrying_bridge_types_redact_debug_and_envelope_accepts_any_key_order() {
        let sign_in = Request::AccountSignIn {
            email: "owner@example.com".into(),
            code: "987654".into(),
        };
        assert!(!format!("{sign_in:?}").contains("987654"));

        let pairing = PairingCode {
            code: "ABCD-2345".into(),
            expires_in_secs: 120,
            invitation: Some("RDX://PAIR/1/synthetic-secret".into()),
            lines: vec![],
        };
        let pairing_debug = format!("{pairing:?}");
        assert!(!pairing_debug.contains("ABCD-2345"), "{pairing_debug}");
        assert!(
            !pairing_debug.contains("synthetic-secret"),
            "{pairing_debug}"
        );

        let ready = GuestEvent::Ready {
            url: "https://guest.example.test/g/ABCD#synthetic-fragment".into(),
        };
        let ready_debug = format!("{ready:?}");
        assert!(
            !ready_debug.contains("synthetic-fragment") && !ready_debug.contains("ABCD"),
            "{ready_debug}"
        );

        let reordered: Envelope<Request> =
            serde_json::from_str(r#"{"op":"status","v":1}"#).unwrap();
        assert_eq!(reordered, Envelope::new(Request::Status));
        assert!(serde_json::from_str::<Envelope<Request>>(r#"{"op":"status"}"#).is_err());
        assert!(
            serde_json::from_str::<Envelope<Request>>(r#"{"v":1,"op":"status","v":1}"#).is_err()
        );
    }

    #[test]
    fn firewall_state_round_trips_and_accepts_legacy_payloads() {
        let public = FirewallState {
            in_place: false,
            public_network: true,
            can_allow: false,
            lines: vec!["Public network.".into()],
        };
        let encoded = serde_json::to_value(&public).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "in_place": false,
                "public_network": true,
                "can_allow": false,
                "lines": ["Public network."],
            })
        );
        let decoded: FirewallState = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, public);

        let legacy: FirewallState =
            serde_json::from_str(r#"{"in_place":false,"lines":["Rules are missing."]}"#).unwrap();
        assert_eq!(
            legacy,
            FirewallState {
                in_place: false,
                public_network: false,
                can_allow: true,
                lines: vec!["Rules are missing.".into()],
            }
        );
        let reencoded = serde_json::to_value(&legacy).unwrap();
        assert_eq!(
            reencoded,
            serde_json::json!({
                "in_place": false,
                "lines": ["Rules are missing."],
            })
        );

        assert!(serde_json::from_str::<FirewallState>(
            r#"{"in_place":false,"lines":[],"unexpected":true}"#
        )
        .is_err());
    }
}
