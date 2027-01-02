//! The pages of the home window that ask the installed `rdx` (`rdx_app::bridge`): This PC
//! (hosting this computer, its settings, the firewall, pairing a device, the saved pairings
//! and Tailscale access), Guest Links, Account, and the Welcome that walks a person through
//! what this computer needs. Plain Rust, run without a window: what a page shows is a list of
//! [`Block`]s, and what a control asks for is a [`Job`] the window runs off its thread and
//! hands back as an [`Outcome`]. Every sentence is the command-line tool's or
//! `rdx_words::app_shell`'s, which the macOS app shares.
//!
//! Nothing here says more of the host than its own report: the page shows what the last
//! status read found, and reads it again after anything that changes it.

use std::cell::{Cell, RefCell};

use rdx_control::app_bridge::{
    AccessGrant, AccessList, AccountDevice, AccountPlan, Answer, Fault, FirewallState, Grant,
    GuestEvent, GuestLinkRow, GuestLinks, GuestUsage, HostAction, HostSetting, HostStart,
    HostState, PairingCode, Pairings, PlanTier, PremiumFeature, QuickStatus, Request, RunningHost,
    Secret, SignInStartup, StartFlags, Status, ViewerRoute, VirtualMicStatus, WebPasswordState,
};
use rdx_viewer_core::facade::{ListRead, LocalNetworkAccess};
use rdx_words::app_shell as words;
use zeroize::Zeroizing;

pub use permissions::{local_network_state, PrivacyPane};

pub use guest::{
    ArmTarget, ArmView, GuestGate, GuestOptions, GuestStatus, GuestView, LinkRow, LinkView,
};
pub use host_arm::HostArm;
pub use reset_all::{ResetAllResult, ResetAllStage, ResetAllView};

use crate::hold::{Cue, Hold};
use crate::list_load::STILL_MS;

/// A page of the home window's pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Devices,
    ThisPc,
    GuestLinks,
    Account,
    Settings,
    Welcome,
}

impl Page {
    /// The pages in the pane's order. Settings stands only where the app keeps settings.
    pub const PANE: [Page; 6] = [
        Page::Devices,
        Page::ThisPc,
        Page::GuestLinks,
        Page::Account,
        Page::Settings,
        Page::Welcome,
    ];

    /// The pages of the Grid look's tab row (and the Mac's sidebar), in its order. Account
    /// has no tab: the signed-in email at the row's end opens it, and the Welcome opens by
    /// itself.
    pub const TABS: [Page; 4] = [
        Page::Devices,
        Page::ThisPc,
        Page::GuestLinks,
        Page::Settings,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Page::Devices => words::COMPUTERS,
            Page::ThisPc => words::this_computer(crate::words::PLATFORM),
            Page::GuestLinks => words::GUEST_LINKS,
            Page::Account => words::ACCOUNT,
            Page::Settings => words::SETTINGS,
            Page::Welcome => words::WELCOME,
        }
    }

    /// The page's glyph in Segoe Fluent Icons.
    pub fn glyph(self) -> char {
        match self {
            Page::Devices => '\u{E7F4}',
            Page::ThisPc => '\u{E977}',
            Page::GuestLinks => '\u{E71B}',
            Page::Account => '\u{E77B}',
            Page::Settings => '\u{E713}',
            Page::Welcome => '\u{E8BC}',
        }
    }

    /// Whether the page shows what the installed `rdx` says.
    pub fn asks_cli(self) -> bool {
        matches!(
            self,
            Page::ThisPc | Page::GuestLinks | Page::Account | Page::Welcome
        )
    }
}

/// How a paragraph reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Body,
    Secondary,
    Failure,
}

/// One of the two text fields of the Account page and the Welcome's account step, which are
/// system text fields the window keeps for as long as it lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Field {
    Email,
    Code,
    /// The connection password on This PC, typed twice; concealed fields that show dots.
    Password,
    PasswordAgain,
    /// The name typed for a saved pairing on This PC.
    PairingName,
}

/// What a control asks for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Act {
    Refresh,
    StartHosting,
    StopHosting,
    SignInStartup(bool),
    Elevated(bool),
    Lan(bool),
    Audio(bool),
    Mic(bool),
    MediaInside(bool),
    GuestDirectP2p(bool),
    Web(bool),
    /// Shows the two fields of the connection password.
    EditPassword,
    /// Hides them, and the window empties them.
    CancelPassword,
    /// Saves what the two fields hold: [`Hub::set_password`], never [`Hub::act`].
    SetPassword,
    ClearPassword,
    ResetPasswordTries,
    AllowFirewall,
    InstallVirtualMic,
    UninstallVirtualMic,
    ShowCode,
    HideCode,
    ResetAttempts,
    ShowAccess,
    ShowAccountDevices,
    /// Signs one other device out of the account, by its short id.
    RevokeDevice(String),
    /// Signs every other device out of the account. Asked first ([`Hub::question`]).
    SignOutOthers,
    /// `rdx update <machine> --check`: which build another computer's host runs.
    CheckHost(String),
    /// `rdx update <machine>`. Asked first.
    UpdateHost(String),
    /// `rdx quality reset <device>`.
    ResetQuality(String),
    /// `rdx quality reset --all`. Asked first ([`Hub::question`]); a hub made
    /// [`Hub::with_reset_all_arming`] takes it as nothing and asks twice instead.
    ResetAllQuality,
    /// Settings, in a hub made [`Hub::with_reset_all_arming`]: the first press of Reset Quality
    /// for Every Device. It sends nothing: it arms [`Act::ConfirmResetAll`] for
    /// [`ARM_WINDOW_MS`] (the model is `hub::reset_all`'s doc).
    ArmResetAll,
    /// Reset Now, the second press: resets every device's quality while armed, past
    /// [`RESET_ALL_ARM_SETTLE_MS`] and inside the window, with nothing else under way.
    ConfirmResetAll,
    /// Takes the reset's arm away.
    CancelResetAll,
    CopyAccessSnippet,
    CopyDeviceAccessSnippet(String),
    Forget(String),
    /// Shows the name field under a saved pairing, by its id.
    RenamePairing(String),
    /// Hides it, and the window empties it.
    CancelRename,
    /// Saves what the name field holds: [`Hub::set_pairing_name`], never [`Hub::act`].
    SaveRename,
    GuestDuration(usize),
    GuestControl(bool),
    GuestSound(bool),
    GuestMic(bool),
    CreateLink,
    CopyLink,
    TurnOffLink,
    Revoke(String),
    SendCode,
    /// Re-sends the sign-in code to the email already waiting for a code.
    ResendCode,
    SignIn,
    SignOut,
    OtherEmail,
    GetTailscale,
    OpenTailscaleAcls,
    /// macOS: opens System Settings at a list of Privacy & Security, which changes nothing
    /// there. Never waits for a change.
    OpenPrivacy(PrivacyPane),
    OpenNetworkSettings,
    /// Opens the pricing page.
    SeePlans,
    /// Shows the Account page, where a person signs in.
    GoToAccount,
    /// Shows the This Mac / This PC page, where hosting and permissions are managed.
    GoToThisPc,
    WelcomeNext,
    WelcomeBack,
    WelcomeDone,
    /// Takes the finished hosting change's card away.
    DismissChange,
    /// macOS: the running host shows its own permission window (`rdx host permissions`),
    /// where macOS asks for Screen Recording and Accessibility.
    PermissionSetup,
    /// macOS: stops a host started in the background and, once it stopped, starts it as it
    /// was started, so it takes up a permission switched on since (macOS applies a grant to a
    /// program only once it restarts). Each step has its own hosting change card.
    RestartHosting,
    /// Settings: the first press of Restart Hosting. It sends nothing: it arms the second
    /// press for [`ARM_WINDOW_MS`], where a restart may be had now.
    ArmRestart,
    /// Settings: Restart Now, the second press. It restarts only while armed, past
    /// [`RESTART_ARM_SETTLE_MS`] and inside the window, with the restart still possible.
    ConfirmRestart,
    /// Settings: takes the arm away.
    CancelRestart,
    /// Settings: after a restart whose stop went through and whose start failed, starts the
    /// host as that restart would have, while no host runs.
    RestartStartAgain,
    /// The first press of Turn Off Link, and its second.
    ArmTurnOff,
    ConfirmTurnOff,
    /// The first press of Revoke on the listed link of this id, and its second.
    ArmRevoke(String),
    ConfirmRevoke(String),
    /// Takes the guest arm away.
    CancelGuestArm,
    /// This PC and Computers, in a hub made [`Hub::with_host_arming`]: the first press of an
    /// act that stops hosting, forgets a pairing, resets or updates a paired host or a
    /// Computers row's machine, or sets or removes the connection password. It sends nothing: it arms [`Act::ConfirmHost`] of the
    /// same target (the model is `hub::host_arm`'s doc). The window hands Set Password…'s first
    /// press, with the two fields, to [`Hub::arm_password`].
    ArmHost(HostArm),
    /// The second press: acts while armed for the same target, settled and inside the window.
    /// The window hands Set Password's, with the two fields, to [`Hub::set_password`].
    ConfirmHost(HostArm),
    /// Takes the host arm away.
    CancelHostArm,
}

impl Act {
    /// The hosting change this act asks for, which a card follows, if it is one.
    fn change(&self) -> Option<words::Change> {
        Some(match self {
            Act::StartHosting => words::Change::StartHosting,
            Act::StopHosting | Act::RestartHosting => words::Change::StopHosting,
            Act::SignInStartup(true) => words::Change::SignInStartupOn,
            Act::SignInStartup(false) => words::Change::SignInStartupOff,
            Act::Elevated(true) => words::Change::ElevatedOn,
            Act::Elevated(false) => words::Change::ElevatedOff,
            Act::AllowFirewall => words::Change::AllowFirewall,
            Act::InstallVirtualMic => words::Change::InstallVirtualMic,
            Act::UninstallVirtualMic => words::Change::UninstallVirtualMic,
            Act::Lan(true) => words::Change::LanOn,
            Act::Lan(false) => words::Change::LanOff,
            Act::Audio(true) => words::Change::AudioOn,
            Act::Audio(false) => words::Change::AudioOff,
            Act::Mic(true) => words::Change::MicOn,
            Act::Mic(false) => words::Change::MicOff,
            Act::MediaInside(true) => words::Change::MediaInsideOn,
            Act::MediaInside(false) => words::Change::MediaInsideOff,
            Act::GuestDirectP2p(true) => words::Change::DirectP2pOn,
            Act::GuestDirectP2p(false) => words::Change::DirectP2pOff,
            Act::Web(true) => words::Change::WebOn,
            Act::Web(false) => words::Change::WebOff,
            _ => return None,
        })
    }
}

impl Act {
    /// The act of a switch of this act turned to `on`. Acts that are no switch stay as they
    /// are.
    pub fn turned(&self, on: bool) -> Act {
        match self {
            Act::SignInStartup(_) => Act::SignInStartup(on),
            Act::Elevated(_) => Act::Elevated(on),
            Act::Lan(_) => Act::Lan(on),
            Act::Audio(_) => Act::Audio(on),
            Act::Mic(_) => Act::Mic(on),
            Act::MediaInside(_) => Act::MediaInside(on),
            Act::GuestDirectP2p(_) => Act::GuestDirectP2p(on),
            Act::Web(_) => Act::Web(on),
            Act::GuestControl(_) => Act::GuestControl(on),
            Act::GuestSound(_) => Act::GuestSound(on),
            Act::GuestMic(_) => Act::GuestMic(on),
            other => other.clone(),
        }
    }

    /// A guest link's first or second press, which handles the arm itself: a first press
    /// replaces it, a second takes it.
    fn is_guest_press(&self) -> bool {
        matches!(
            self,
            Act::ArmTurnOff | Act::ConfirmTurnOff | Act::ArmRevoke(_) | Act::ConfirmRevoke(_)
        )
    }

    /// The act of a list of this act with the choice at `index`.
    pub fn chosen(&self, index: usize) -> Act {
        match self {
            Act::GuestDuration(_) => Act::GuestDuration(index),
            other => other.clone(),
        }
    }
}

/// A control at the end of a card, or in a row of buttons.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// A switch; turning it is [`Act::turned`] of `act`.
    Switch { act: Act, on: bool, enabled: bool },
    Button {
        act: Act,
        label: String,
        is_accent: bool,
        enabled: bool,
        /// Shown beside the pointer over it, also while it is off: why it is off.
        hint: Option<String>,
        /// What a screen reader names it where the label alone does not say what it acts on,
        /// as each saved pairing's buttons (issue 713); the label is drawn either way.
        spoken: Option<String>,
    },
    /// A list of choices; choosing one is [`Act::chosen`] of `act`.
    Menu {
        act: Act,
        items: Vec<String>,
        selected: usize,
        enabled: bool,
    },
}

impl Control {
    fn button(act: Act, label: &str, enabled: bool) -> Control {
        Control::Button {
            act,
            label: label.to_owned(),
            is_accent: false,
            enabled,
            hint: None,
            spoken: None,
        }
    }

    fn accent(act: Act, label: &str, enabled: bool) -> Control {
        Control::Button {
            act,
            label: label.to_owned(),
            is_accent: true,
            enabled,
            hint: None,
            spoken: None,
        }
    }

    /// The button named `name` to a screen reader; any other control as it was.
    fn spoken_as(mut self, name: String) -> Control {
        if let Control::Button { spoken, .. } = &mut self {
            *spoken = Some(name);
        }
        self
    }

    /// What a screen reader names a button: its spoken name, else its label. None for a
    /// switch or a menu, which the card that holds it names.
    pub fn spoken(&self) -> Option<&str> {
        match self {
            Control::Button { spoken, label, .. } => Some(spoken.as_deref().unwrap_or(label)),
            Control::Switch { .. } | Control::Menu { .. } => None,
        }
    }

    /// What the control asks for.
    fn act(&self) -> &Act {
        match self {
            Control::Switch { act, .. }
            | Control::Button { act, .. }
            | Control::Menu { act, .. } => act,
        }
    }
}

/// One part of a page, top to bottom.
#[derive(Clone, PartialEq, Eq)]
pub enum Block {
    /// A large title and the sentence under it, at the top of a Welcome step.
    Hero {
        title: String,
        body: String,
    },
    Heading(String),
    Paragraph {
        text: String,
        tone: Tone,
    },
    /// A card: its title and the line under it at the start, a word of state, and its
    /// controls at the end.
    Card {
        title: String,
        /// What a screen reader says for the title where it differs from the drawn one (a
        /// pairing's hint mark is drawn and never spoken); None where the title is said as
        /// drawn.
        spoken_title: Option<String>,
        note: Option<String>,
        state: Option<CardState>,
        controls: Vec<Control>,
    },
    /// A named list of rows that hold no control, each read as one item (issue 708).
    List {
        name: String,
        rows: Vec<ListRow>,
    },
    /// The pairing code, large, with what it is for and the invitation a phone scans. The
    /// invitation holds the code: drawn, never logged.
    Code {
        code: String,
        note: String,
        invitation: Option<Zeroizing<String>>,
    },
    /// A guest link's address. It carries the link's secret: shown, copied, never logged.
    Secret(Zeroizing<String>),
    Field {
        field: Field,
        label: String,
    },
    /// Buttons in a row, at the end of the page's width.
    Buttons(Vec<Control>),
    /// How much of an amount is used: a title, the amount in words, a bar where there is a
    /// cap (`per_mille` of it used), and a line under it.
    Meter {
        title: String,
        amount: String,
        per_mille: Option<u16>,
        note: Option<String>,
    },
    /// A feature of the plan: ticked where the plan includes it, and greyed with "Premium
    /// only" and `hint` over it where it does not.
    Feature {
        title: String,
        unlocked: bool,
        hint: String,
    },
    /// What the page shows was asked for and has not come yet: a turning ring and the
    /// sentence beside it, so the page never stands empty while it waits.
    Loading(String),
    /// A hosting change that takes a while: a spinner and its title while it runs, then a
    /// tick or a cross and a short title, with why under a failure. Nothing `rdx` printed is
    /// shown.
    Progress {
        title: String,
        /// While it runs, what may come up meanwhile; once it failed, why.
        note: Option<String>,
        state: Progress,
        /// Always empty, and `expanded` always false: hosting answers carry no lines since
        /// they became typed. Both go with the next change to the shells' card.
        details: Vec<String>,
        expanded: bool,
        controls: Vec<Control>,
    },
    /// A first press that stands, in a hub that asks twice: in place of a row that held only
    /// the armed control, or right after the card or row that holds it. Boxed: it is by far
    /// the largest block.
    Armed(Box<Armed>),
}

impl std::fmt::Debug for Block {
    /// Pairing codes, invitations, and guest link addresses are secrets and omitted from Debug.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hero { title, body } => f
                .debug_struct("Hero")
                .field("title", title)
                .field("body", body)
                .finish(),
            Self::Heading(text) => f.debug_tuple("Heading").field(text).finish(),
            Self::Paragraph { text, tone } => f
                .debug_struct("Paragraph")
                .field("text", text)
                .field("tone", tone)
                .finish(),
            Self::Card {
                title,
                spoken_title,
                note,
                state,
                controls,
            } => f
                .debug_struct("Card")
                .field("title", title)
                .field("spoken_title", spoken_title)
                .field("note", note)
                .field("state", state)
                .field("controls", controls)
                .finish(),
            Self::List { name, rows } => f
                .debug_struct("List")
                .field("name", name)
                .field("rows", rows)
                .finish(),
            Self::Code {
                note, invitation, ..
            } => f
                .debug_struct("Code")
                .field("code", &"<secret>")
                .field("note", note)
                .field("invitation", &invitation.as_ref().map(|_| "<secret>"))
                .finish(),
            Self::Secret(_) => f.debug_tuple("Secret").field(&"<secret>").finish(),
            Self::Field { field, label } => f
                .debug_struct("Field")
                .field("field", field)
                .field("label", label)
                .finish(),
            Self::Buttons(controls) => f.debug_tuple("Buttons").field(controls).finish(),
            Self::Meter {
                title,
                amount,
                per_mille,
                note,
            } => f
                .debug_struct("Meter")
                .field("title", title)
                .field("amount", amount)
                .field("per_mille", per_mille)
                .field("note", note)
                .finish(),
            Self::Feature {
                title,
                unlocked,
                hint,
            } => f
                .debug_struct("Feature")
                .field("title", title)
                .field("unlocked", unlocked)
                .field("hint", hint)
                .finish(),
            Self::Loading(text) => f.debug_tuple("Loading").field(text).finish(),
            Self::Progress {
                title,
                note,
                state,
                details,
                expanded,
                controls,
            } => f
                .debug_struct("Progress")
                .field("title", title)
                .field("note", note)
                .field("state", state)
                .field("details", details)
                .field("expanded", expanded)
                .field("controls", controls)
                .finish(),
            Self::Armed(armed) => f.debug_tuple("Armed").field(armed).finish(),
        }
    }
}

/// A saved pairing's label as a screen reader says it: without the hint mark, which marks a
/// name nobody typed on this computer and is drawn, never read out. None where the label is
/// said as it is drawn; a typed name keeps whatever it starts with.
fn unhinted_label(pairing: &rdx_control::app_bridge::Pairing) -> Option<&str> {
    if pairing.is_typed_name {
        return None;
    }
    pairing.label.strip_prefix(rdx_words::app::HINT_MARK)
}

/// What a destructive confirmation asks inline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Armed {
    pub question: String,
    /// What the second press does, in plain words.
    pub effect: String,
    /// What a screen reader is told as the confirmation opens.
    pub announcement: String,
    /// Cancel, a plain button that dismisses the confirmation; then the confirm button.
    pub controls: [Control; 2],
}

/// A row of a [`Block::List`]: drawn as a card without controls, and read as one item by
/// `spoken`, which is its title, its word of state and its note, in that order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRow {
    pub title: String,
    pub note: Option<String>,
    pub state: Option<CardState>,
    pub spoken: String,
    pub controls: Vec<Control>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailscaleCause {
    Stopped,
    SignedOut,
    WaitingForApproval,
    KeyExpired,
    Tagged,
    Shared,
}

impl TailscaleCause {
    pub fn sentence(self) -> &'static str {
        match self {
            Self::Stopped => rdx_words::interface::JOIN_TAILSCALE_NOT_RUNNING,
            Self::SignedOut => rdx_words::interface::JOIN_TAILSCALE_SIGNED_OUT,
            Self::WaitingForApproval => rdx_words::interface::JOIN_TAILSCALE_WAITING_APPROVAL,
            Self::KeyExpired => rdx_words::interface::JOIN_TAILSCALE_KEY_EXPIRED,
            Self::Tagged => rdx_words::interface::JOIN_TAILSCALE_TAGGED,
            Self::Shared => rdx_words::interface::JOIN_TAILSCALE_SHARED,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TailscaleHealthInfo {
    pub found: bool,
    pub running: bool,
    pub causes: Vec<TailscaleCause>,
    pub shields_up: Option<bool>,
    pub route_all: Option<bool>,
    pub exit_node_active: bool,
    pub peer_count: Option<usize>,
    pub granted_peer_count: Option<usize>,
    pub delegated_opt_in: bool,
    pub lines: Vec<String>,
}

/// A card's word of state, and the status mark drawn beside it where the word is the state of
/// the world (a permission's, say). A card without a mark says its word alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardState {
    pub word: String,
    pub mark: Option<Mark>,
}

impl CardState {
    /// A word with no mark.
    pub fn word(word: impl Into<String>) -> CardState {
        CardState {
            word: word.into(),
            mark: None,
        }
    }

    /// A word with its status mark.
    pub fn marked(word: impl Into<String>, mark: Mark) -> CardState {
        CardState {
            word: word.into(),
            mark: Some(mark),
        }
    }
}

/// Where a hosting change stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Working,
    Done,
    Failed,
}

/// A hosting change and what came of it, shown on This PC and the Welcome's steps.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Change {
    change: words::Change,
    state: Progress,
    /// Why a change that failed did, in the app's words.
    reason: Option<String>,
}

/// How often the window follows the page on screen ([`Hub::follow`]), in milliseconds.
pub const FOLLOW_EVERY_MS: u32 = 4_000;

/// How many quick reads go between two full ones while a page is followed: at
/// [`FOLLOW_EVERY_MS`] that is one full read a minute.
pub const QUICK_READS_PER_FULL: u32 = 14;

/// How long a restart whose start went through waits for a status that shows the host
/// running before it says the host did not come back.
pub const RESTART_BACK_MS: u64 = 20_000;

/// Where a restart that Restart Now started stands while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartStage {
    Stopping,
    Starting,
    /// The start went through; no status has shown the host running yet.
    AwaitingHost,
}

impl RestartStage {
    pub fn words(self) -> &'static str {
        match self {
            RestartStage::Stopping => words::RESTART_STOPPING,
            RestartStage::Starting => words::RESTART_STARTING,
            RestartStage::AwaitingHost => words::RESTART_WAITING,
        }
    }
}

/// What the Settings page's Hosting section draws for Restart Hosting ([`Hub::restart_view`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartView {
    /// The status has not been read long enough to draw a placeholder.
    Quiet,
    /// The status is being read: a placeholder.
    Waiting,
    /// The read has run for [`STILL_MS`]: "Still loading…" and Retry, which is `retry`.
    Still {
        retry: Act,
    },
    /// The status read failed: its sentence and Check Again, which is `retry`.
    ReadFailed {
        sentence: String,
        retry: Act,
    },
    /// No restart can be had: why, in one sentence. The arm button is not offered.
    Unavailable {
        reason: &'static str,
    },
    /// The arm button, enabled.
    Ready,
    /// Another change is under way: the arm button shows and waits.
    Busy,
    /// Armed: the inline confirmation with Cancel and Restart Now.
    Armed,
    Running(RestartStage),
    /// The host reported running again after the restart.
    Back,
    /// The restart did not go through at `at`. `retry` is what the section offers beside
    /// it; None where the arm button, offered again as it may, is the retry.
    Failed {
        at: words::RestartStep,
        sentence: String,
        retry: Option<Act>,
    },
}

/// The mark drawn beside a status line's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Ok,
    Idle,
    Progress,
    /// Waiting on a person: a permission not allowed, say.
    Warning,
    Failure,
}

/// How a screen reader hears a told sentence, by whose doing it is (the cause rule of issue
/// 665): the outcome of a press in this window is told at once, and a change no press asked
/// for waits its turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveClass {
    /// The outcome of a press in this window: an assertive live region.
    Told,
    /// A change no press asked for, such as an armed block whose window ran out (issue 710): a
    /// polite live region.
    Ambient,
}

/// A sentence for a window's told line ([`Hub::take_told`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// HOST-SUPPLIED: may quote a host's or `rdx`'s words.
    pub text: String,
    /// Ok or Failure for a press's outcome; Idle where nothing was done and nothing failed.
    pub mark: Mark,
    pub class: LiveClass,
}

impl Toast {
    /// What a press came to: it went well (`ok`), or failed.
    pub fn told(text: String, ok: bool) -> Self {
        Self {
            text,
            mark: if ok { Mark::Ok } else { Mark::Failure },
            class: LiveClass::Told,
        }
    }

    /// Whether it says that something failed.
    pub fn is_failure(&self) -> bool {
        self.mark == Mark::Failure
    }
}

/// The Hosting section's status line: a mark and its words ([`Hub::host_line`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostLine {
    pub mark: Mark,
    pub words: String,
}

/// A restart that Restart Now started, and the start it chose, which Start Hosting Again
/// runs after a start that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RestartRun {
    stage: RunStage,
    start: Act,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RunStage {
    Stopping,
    /// The start was sent as `action`: only the answer to that ends this stage.
    Starting {
        action: HostAction,
    },
    AwaitingHost {
        since: u64,
    },
    Back,
    /// The restart did not go through at `at`, for `reason`; the sentence is made as it is
    /// drawn, from what the last good status says then.
    Failed {
        at: words::RestartStep,
        reason: String,
    },
}

/// What the window runs for a control, off its thread.
#[derive(Clone, PartialEq, Eq)]
pub enum Job {
    Ask(Request),
    /// Asks the host for a pairing code, which is told it was delivered once it is drawn.
    Code,
    Guest {
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        mic: bool,
    },
    /// Turns the guest link off.
    StopGuest,
    /// Puts text on the clipboard.
    Copy(Zeroizing<String>),
    /// Opens a web address in the browser.
    Open(&'static str),
    /// Follows the host and its settings (`Request::WatchStatus`): each read that changed is
    /// [`Outcome::Watched`], and the end, whatever ended it, [`Outcome::WatchEnded`].
    Watch {
        sign_in_startup: SignInStartup,
    },
    /// Shows another page of the window.
    ShowPage(Page),
    /// The Welcome was finished: it is not shown at launch again.
    WelcomeSeen,
}

struct RedactedRequest<'a>(&'a Request);

impl std::fmt::Debug for RedactedRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Request::AccountSignIn { email, .. } => f
                .debug_struct("AccountSignIn")
                .field("email", email)
                .field("code", &"<secret>")
                .finish(),
            other => std::fmt::Debug::fmt(other, f),
        }
    }
}

struct RedactedPairingCode<'a>(&'a PairingCode);

impl std::fmt::Debug for RedactedPairingCode<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingCode")
            .field("code", &"<secret>")
            .field("expires_in_secs", &self.0.expires_in_secs)
            .field(
                "invitation",
                &self.0.invitation.as_ref().map(|_| "<secret>"),
            )
            .field("lines", &self.0.lines)
            .finish()
    }
}

struct RedactedAnswerResult<'a>(&'a Result<Answer, Fault>);

impl std::fmt::Debug for RedactedAnswerResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Ok(Answer::PairingCode(code)) => f
                .debug_tuple("Ok")
                .field(&RedactedPairingCode(code))
                .finish(),
            other => std::fmt::Debug::fmt(other, f),
        }
    }
}

struct RedactedGuestEvent<'a>(&'a GuestEvent);

impl std::fmt::Debug for RedactedGuestEvent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            GuestEvent::Ready { .. } => f.debug_struct("Ready").field("url", &"<secret>").finish(),
            other => std::fmt::Debug::fmt(other, f),
        }
    }
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ask(request) => f
                .debug_tuple("Ask")
                .field(&RedactedRequest(request))
                .finish(),
            Self::Code => f.write_str("Code"),
            Self::Guest {
                seconds,
                input,
                audio,
                mic,
            } => f
                .debug_struct("Guest")
                .field("seconds", seconds)
                .field("input", input)
                .field("audio", audio)
                .field("mic", mic)
                .finish(),
            Self::StopGuest => f.write_str("StopGuest"),
            Self::Copy(_) => f.debug_tuple("Copy").field(&"<secret>").finish(),
            Self::Open(url) => f.debug_tuple("Open").field(url).finish(),
            Self::Watch { sign_in_startup } => f
                .debug_struct("Watch")
                .field("sign_in_startup", sign_in_startup)
                .finish(),
            Self::ShowPage(page) => f.debug_tuple("ShowPage").field(page).finish(),
            Self::WelcomeSeen => f.write_str("WelcomeSeen"),
        }
    }
}

/// What came of a job.
pub enum Outcome {
    Answer(Request, Result<Answer, Fault>),
    /// A status answer from the ask numbered `round`. A smaller round is the follow that
    /// Check Again replaced, and it is dropped.
    StatusRound {
        round: u64,
        request: Request,
        answer: Result<Answer, Fault>,
    },
    /// An account-scoped read (`AccountDeviceList`, `GuestLinks`, `AccountPlan`) from the
    /// account generation `round`. An older generation is dropped so a prior account's answer
    /// cannot repopulate state after sign-out or sign-in.
    AccountRound {
        round: u64,
        request: Request,
        answer: Result<Answer, Fault>,
    },
    Code(Result<Answer, Fault>),
    Guest(GuestEvent),
    /// The guest link could not be started.
    GuestFault(Fault),
    Copied(bool),
    /// The code was drawn but the host had closed it meanwhile: it is dead.
    CodeNotShown,
    /// A read the watch told ([`Job::Watch`]), with the sign-in startup it was asked with.
    Watched {
        sign_in_startup: SignInStartup,
        quick: Box<QuickStatus>,
    },
    /// The watch asked with this sign-in startup ended.
    WatchEnded {
        sign_in_startup: SignInStartup,
    },
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answer(request, answer) => f
                .debug_tuple("Answer")
                .field(&RedactedRequest(request))
                .field(&RedactedAnswerResult(answer))
                .finish(),
            Self::StatusRound {
                round,
                request,
                answer,
            } => f
                .debug_struct("StatusRound")
                .field("round", round)
                .field("request", &RedactedRequest(request))
                .field("answer", &RedactedAnswerResult(answer))
                .finish(),
            Self::AccountRound {
                round,
                request,
                answer,
            } => f
                .debug_struct("AccountRound")
                .field("round", round)
                .field("request", &RedactedRequest(request))
                .field("answer", &RedactedAnswerResult(answer))
                .finish(),
            Self::Code(answer) => f
                .debug_tuple("Code")
                .field(&RedactedAnswerResult(answer))
                .finish(),
            Self::Guest(event) => f
                .debug_tuple("Guest")
                .field(&RedactedGuestEvent(event))
                .finish(),
            Self::GuestFault(fault) => f.debug_tuple("GuestFault").field(fault).finish(),
            Self::Copied(is_copied) => f.debug_tuple("Copied").field(is_copied).finish(),
            Self::CodeNotShown => f.write_str("CodeNotShown"),
            Self::Watched {
                sign_in_startup,
                quick,
            } => f
                .debug_struct("Watched")
                .field("sign_in_startup", sign_in_startup)
                .field("quick", quick)
                .finish(),
            Self::WatchEnded { sign_in_startup } => f
                .debug_struct("WatchEnded")
                .field("sign_in_startup", sign_in_startup)
                .finish(),
        }
    }
}

impl Outcome {
    /// The answer of one ask. A status ask carries [`Hub::status_round`], and an
    /// account-scoped read carries [`Hub::account_gen`], so an older answer cannot land
    /// after Check Again or an account sign-in/sign-out.
    pub fn from_ask(round: Option<u64>, request: Request, answer: Result<Answer, Fault>) -> Self {
        match (round, &request) {
            (
                Some(round),
                Request::AccountDeviceList | Request::GuestLinks | Request::AccountPlan,
            ) => Self::AccountRound {
                round,
                request,
                answer,
            },
            (Some(round), _) => Self::StatusRound {
                round,
                request,
                answer,
            },
            (None, _) => Self::Answer(request, answer),
        }
    }
}

/// Whether the host is watched ([`Job::Watch`]) or read every [`FOLLOW_EVERY_MS`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Watch {
    /// No watch runs: the next follow starts one.
    #[default]
    Off,
    /// A watch runs, asked with `sign_in_startup`; `told` once it gave a read.
    On {
        sign_in_startup: SignInStartup,
        told: bool,
    },
    /// The last watch ended without a read: the host is read every few seconds instead, until
    /// the next full read, after which a watch is tried again.
    Unable,
}

/// What a read gave, or that it is under way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Read<T> {
    #[default]
    Unasked,
    Asking,
    Got(T),
    /// Why the read failed, and the last value when one had arrived.
    Failed {
        sentence: String,
        stale: Option<T>,
    },
}

impl<T> Read<T> {
    fn got(&self) -> Option<&T> {
        match self {
            Read::Got(value) => Some(value),
            _ => None,
        }
    }

    fn shown(&self) -> Option<&T> {
        match self {
            Read::Got(value) => Some(value),
            Read::Failed { stale, .. } => stale.as_ref(),
            Read::Unasked | Read::Asking => None,
        }
    }

    fn fail(&mut self, sentence: String) {
        let stale = match std::mem::replace(self, Read::Unasked) {
            Read::Got(value) => Some(value),
            Read::Failed { stale, .. } => stale,
            Read::Unasked | Read::Asking => None,
        };
        *self = Read::Failed { sentence, stale };
    }
}

/// What a page draws from a read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading<T> {
    /// The wait has not lasted long enough to draw a placeholder.
    Quiet,
    /// Draw the placeholder or the spinner.
    Waiting,
    /// The wait has run for [`crate::list_load::STILL_MS`]. Draw "Still loading…" and Retry.
    Still,
    /// The read's value.
    Got(T),
    /// Why the read failed, and the last value when one had arrived.
    Failed { sentence: String, stale: Option<T> },
}

/// Where the guest link stands.
#[derive(Clone, Default, PartialEq, Eq)]
enum LinkState {
    #[default]
    None,
    Preparing(Vec<String>),
    Live {
        url: Zeroizing<String>,
        lines: Vec<String>,
    },
    Stopping,
    Ended {
        ok: bool,
        line: Option<String>,
    },
}

impl std::fmt::Debug for LinkState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Preparing(lines) => f.debug_tuple("Preparing").field(lines).finish(),
            Self::Live { lines, .. } => f
                .debug_struct("Live")
                .field("url", &"<secret>")
                .field("lines", lines)
                .finish(),
            Self::Stopping => f.write_str("Stopping"),
            Self::Ended { ok, line } => f
                .debug_struct("Ended")
                .field("ok", ok)
                .field("line", line)
                .finish(),
        }
    }
}

/// The account's sign-in, as far as this window took it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum SignIn {
    #[default]
    Email,
    CodeSent(String),
}

/// The Welcome's steps, in the macOS app's order: signing in comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Account,
    Network,
    Tailscale,
    Host,
    Done,
}

impl Step {
    const ORDER: [Step; 5] = [
        Step::Account,
        Step::Network,
        Step::Tailscale,
        Step::Host,
        Step::Done,
    ];

    fn index(self) -> usize {
        Self::ORDER.iter().position(|s| *s == self).unwrap_or(0)
    }

    fn next(self) -> Step {
        Self::ORDER[(self.index() + 1).min(Self::ORDER.len() - 1)]
    }

    fn back(self) -> Step {
        Self::ORDER[self.index().saturating_sub(1)]
    }
}

/// The pages' state.
#[derive(Default)]
pub struct Hub {
    status: Read<Status>,
    pairings: Read<Pairings>,
    links: Read<GuestLinks>,
    plan: Read<AccountPlan>,
    /// A read of the status, the pairings, the guest links and the plan is under way.
    reading: [bool; 4],
    /// The status ask whose answer still counts. An older [`Outcome::StatusRound`] is dropped.
    status_round: u64,
    /// Follows of the status since the last full read.
    quick_reads: u32,
    watch: Watch,
    /// The last read the watch told while a read of the status was out, which is newer than
    /// that read's answer may be: it is laid over that answer.
    heard: Option<QuickStatus>,
    /// The request under way that changes something: its controls wait.
    busy: Option<Act>,
    /// What the last change of the Welcome said, which stands on its step: the Welcome
    /// covers the window, so it keeps its lines in place.
    said: Option<(Page, Vec<String>, bool)>,
    /// What a change of another page said, for the window's toasts, oldest first. A cell, so
    /// that wherever the hub notices an arm ran out, a view included, it is told there.
    told: RefCell<Vec<Toast>>,
    /// The last hosting change, under way or with what came of it.
    change: Option<Change>,
    /// What starts the host again once the stop of Restart Hosting succeeded.
    restart: Option<Act>,
    /// Settings reads and follows the status, for its Hosting section.
    settings_hosting: bool,
    /// The clock of Restart Hosting's first press, while its second may restart.
    /// A cell, so that wherever the hub notices the arm ran out, a view included, it goes.
    armed_at: Cell<Option<u64>>,
    /// The restart Restart Now started, under way or with what came of it.
    run: Option<RestartRun>,
    /// The offer of the host's permission window after Start Hosting (`hub::permissions`).
    offer: Option<permissions::PermissionOffer>,
    /// What the computer list last said of the local network, for a Mac's Welcome.
    network: permissions::NetworkState,
    /// Guest Links asks twice before it creates, turns off or revokes a link.
    guest_arming: bool,
    /// The first press of a guest link's two, while its second may act. A cell, as `armed_at`.
    guest_arm: Cell<Option<guest::GuestArm>>,
    /// This PC and Computers ask twice before they stop hosting, forget a pairing, reset or
    /// update a paired host, or set or remove the connection password.
    host_arming: bool,
    /// The first press of one of those, while its second may act. A cell, as `armed_at`.
    host_arm: Cell<Option<host_arm::HostArmAt>>,
    /// Reset Quality for Every Device asks twice before it resets.
    reset_all_arming: bool,
    /// The clock of its first press, while its second may reset. A cell, as `armed_at`.
    reset_all_arm: Cell<Option<u64>>,
    /// The reset Reset Now sent, under way or with what came of it.
    reset_all: reset_all::ResetAllRun,
    /// A setting's switch under way, which ends in a toast of its title.
    quick: Option<words::Change>,
    code: Option<PairingCode>,
    duration: usize,
    guest_input: bool,
    guest_audio: bool,
    guest_mic: bool,
    link: LinkState,
    sign_in: SignIn,
    /// The connection password's fields are shown.
    editing_password: bool,
    /// The saved pairing whose name field is shown, by its id.
    renaming: Option<String>,
    step: Option<Step>,
    /// The devices the account is signed in on, as the last read found them, shown under
    /// the account until it signs out or in again.
    account_devices: Option<Vec<AccountDevice>>,
    /// A read of signed-in devices is out; independent of `busy` so it neither blocks host
    /// changes nor corrupts an in-flight change card on error.
    account_devices_asking: bool,
    /// Bumped whenever the signed-in account changes (sign-in, sign-out, or a status read
    /// reporting a different account). An older [`Outcome::AccountRound`] is dropped.
    account_gen: u64,
    /// Who this computer's host lets in over Tailscale, once Show Who Has Access asked. Not one
    /// of the followed reads: it is asked again only where it may no longer be what the host
    /// does (a hosting change, a status whose hosting changed, Refresh), and dropped as a page
    /// opens.
    access: Read<AccessList>,
    /// An ask for the access list is out, also one whose list the page dropped since.
    access_out: bool,
    /// The answer of the ask that is out is older than something that may have changed it:
    /// it is not drawn, and the list is asked once more as it lands.
    access_again: bool,
    /// The list being asked was asked by a press of Show Who Has Access or its Retry: its
    /// landing is told (issue 708). An ask the hub makes by itself tells nothing.
    access_pressed: bool,
    /// Whether a host ran, as the last status that said so or the other said it: a status
    /// that says otherwise asks the access list again.
    status_host_runs: Option<bool>,
    /// Milliseconds since the window opened. The shell sets it before it asks what to draw,
    /// and again before a tab, Check Again or the follow read starts a wait.
    clock: Cell<u64>,
    /// Unix seconds of the last successful read of the status, the pairings, the guest
    /// links and the plan, so a failure can say when the value it still shows was read.
    read_at: [Option<u64>; 4],
    tailscale_health: Option<TailscaleHealthInfo>,
    holds: RefCell<Holds>,
}

#[derive(PartialEq, Eq)]
struct VisibleState {
    status: Read<Status>,
    pairings: Read<Pairings>,
    links: Read<GuestLinks>,
    plan: Read<AccountPlan>,
    access: Read<AccessList>,
    tailscale_health: Option<TailscaleHealthInfo>,
    busy: Option<Act>,
    said: Option<(Page, Vec<String>, bool)>,
    told_len: usize,
    change: Option<Change>,
    restart: Option<Act>,
    armed_at: Option<u64>,
    run: Option<RestartRun>,
    offer: Option<permissions::PermissionOffer>,
    guest_arm: Option<guest::GuestArm>,
    host_arm: Option<host_arm::HostArmAt>,
    reset_all_arm: Option<u64>,
    reset_all: reset_all::ResetAllRun,
    code: Option<PairingCode>,
    link: LinkState,
    sign_in: SignIn,
    editing_password: bool,
    renaming: Option<String>,
    step: Option<Step>,
    account_devices: Option<Vec<AccountDevice>>,
    account_devices_asking: bool,
    account_gen: u64,
}

/// One wait for each read the pages draw, so a slow one does not hold the others.
#[derive(Default)]
struct Holds {
    status: Hold,
    pairings: Hold,
    links: Hold,
    plan: Hold,
    stopping: Hold,
    access: Hold,
}

#[derive(Clone, Copy)]
enum Slot {
    Status,
    Pairings,
    Links,
    Plan,
    Stopping,
    Access,
}

/// The reads a page shows. Retry restarts a wait only for one of these that is still out.
fn reads_on(page: Page) -> &'static [usize] {
    match page {
        Page::Devices => &[0, 2, 3],
        Page::ThisPc => &[0, 1],
        Page::GuestLinks => &[0, 2, 3],
        Page::Account => &[0, 3],
        Page::Settings | Page::Welcome => &[0],
    }
}

fn begin_ask<T>(read: &mut Read<T>, keep_bare_failure: bool) -> bool {
    match read {
        Read::Got(_) | Read::Asking => false,
        Read::Failed { stale: Some(_), .. } => false,
        Read::Failed { stale: None, .. } if keep_bare_failure => false,
        Read::Unasked | Read::Failed { .. } => {
            *read = Read::Asking;
            true
        }
    }
}

fn is_pending<T>(read: &Read<T>) -> bool {
    matches!(read, Read::Unasked | Read::Asking)
}

fn live_count(links: &GuestLinks) -> usize {
    links.links.iter().filter(|link| link.is_live).count()
}

fn map_reading<T, U>(reading: Reading<T>, map: impl FnOnce(&T) -> U) -> Reading<U> {
    match reading {
        Reading::Quiet => Reading::Quiet,
        Reading::Waiting => Reading::Waiting,
        Reading::Still => Reading::Still,
        Reading::Got(value) => Reading::Got(map(&value)),
        Reading::Failed { sentence, stale } => Reading::Failed {
            sentence,
            stale: stale.as_ref().map(map),
        },
    }
}

fn project<T>(cue: Cue, read: &Read<T>) -> Reading<&T> {
    match cue {
        Cue::Hidden => Reading::Quiet,
        Cue::Shown => Reading::Waiting,
        Cue::Ready => match read {
            Read::Got(value) => Reading::Got(value),
            Read::Failed { sentence, stale } => Reading::Failed {
                sentence: sentence.clone(),
                stale: stale.as_ref(),
            },
            Read::Unasked | Read::Asking => Reading::Quiet,
        },
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// The failure sentence, and when `updated_unix` is set, the time that value was read.
pub fn failure_text(sentence: &str, updated_unix: Option<u64>) -> String {
    match updated_unix {
        Some(seconds) => format!("{sentence}\n{}", words::last_updated(seconds)),
        None => format!("{sentence}\n{}", words::LAST_UPDATED),
    }
}

fn paragraph_failure_key(block: &Block) -> Option<&str> {
    match block {
        Block::Paragraph {
            text,
            tone: Tone::Failure,
        } => text.lines().next().or(Some(text.as_str())),
        _ => None,
    }
}

fn is_only_check_again(block: &Block) -> bool {
    matches!(
        block,
        Block::Buttons(controls)
            if matches!(
                controls.as_slice(),
                [Control::Button { label, .. }] if label == words::CHECK_AGAIN
            )
    )
}

fn is_only_refresh(block: &Block) -> bool {
    matches!(
        block,
        Block::Buttons(controls)
            if matches!(
                controls.as_slice(),
                [Control::Button { label, act: Act::Refresh, .. }] if label == words::REFRESH
            )
    )
}

fn has_check_again(blocks: &[Block]) -> bool {
    blocks.iter().any(|block| match block {
        Block::Buttons(controls) | Block::Card { controls, .. } | Block::Progress { controls, .. } => {
            controls.iter().any(|control| {
                matches!(control, Control::Button { label, .. } if label == words::CHECK_AGAIN)
            })
        }
        _ => false,
    })
}

/// One sentence of a missing `rdx` is one failure. A later copy is dropped, and the copy
/// that says when the value was read is the one kept. A page Refresh is dropped when
/// Check Again is already there.
fn collapse_repeated_failure(blocks: &mut Vec<Block>) {
    let mut keep: Vec<(String, usize)> = Vec::new();
    let mut remove = vec![false; blocks.len()];
    for index in 0..blocks.len() {
        let Some(key) = paragraph_failure_key(&blocks[index]).map(str::to_owned) else {
            continue;
        };
        if let Some(kept_at) = keep.iter().position(|(kept, _)| kept == &key) {
            let kept_index = keep[kept_at].1;
            let has_time = |at: usize| matches!(&blocks[at], Block::Paragraph { text, .. } if text.contains(words::LAST_UPDATED));
            let drop = if has_time(index) && !has_time(kept_index) {
                keep[kept_at].1 = index;
                kept_index
            } else {
                index
            };
            remove[drop] = true;
            if drop + 1 < blocks.len() && is_only_check_again(&blocks[drop + 1]) {
                remove[drop + 1] = true;
            }
        } else {
            keep.push((key, index));
        }
    }
    let mut next = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.drain(..).enumerate() {
        if !remove[index] {
            next.push(block);
        }
    }
    if has_check_again(&next) {
        next.retain(|block| !is_only_refresh(block));
    }
    *blocks = next;
}

fn failure_blocks(sentence: &str, stale: bool, updated_unix: Option<u64>) -> Vec<Block> {
    let text = if stale {
        failure_text(sentence, updated_unix)
    } else {
        sentence.to_owned()
    };
    vec![
        Block::Paragraph {
            text,
            tone: Tone::Failure,
        },
        Block::Buttons(vec![Control::button(
            Act::Refresh,
            words::CHECK_AGAIN,
            true,
        )]),
    ]
}

impl Hub {
    pub fn new() -> Hub {
        Hub {
            duration: 1,
            ..Hub::default()
        }
    }

    /// A hub whose Settings page reads and follows the host, for its Hosting section, as the
    /// pages that ask `rdx` do. [`Hub::new`]'s Settings asks nothing.
    pub fn with_settings_hosting() -> Hub {
        Hub {
            settings_hosting: true,
            ..Hub::new()
        }
    }

    /// Whether `page` shows what `rdx` says of the host: the pages that ask it, and Settings
    /// where its Hosting section is drawn.
    fn reads_host(&self, page: Page) -> bool {
        page.asks_cli() || (page == Page::Settings && self.settings_hosting)
    }

    /// The shell's clock, in milliseconds since the window opened.
    pub fn set_clock(&self, now_ms: u64) {
        self.clock.set(now_ms);
    }

    /// How soon a placeholder, a spinner, the long-wait sentence, or the wait for a restarted
    /// host would change what it draws. `now` is the window's clock.
    pub fn wake_in(&self, now: u64) -> Option<u64> {
        let restart = self.restart_wake_in(now);
        let holds = self.holds.borrow();
        let pending = [
            (&holds.status, is_pending(&self.status)),
            (&holds.pairings, is_pending(&self.pairings)),
            (&holds.links, is_pending(&self.links)),
            (&holds.plan, is_pending(&self.plan)),
            (&holds.stopping, matches!(self.link, LinkState::Stopping)),
            (&holds.access, matches!(self.access, Read::Asking)),
        ];
        pending
            .into_iter()
            .flat_map(|(hold, waiting)| {
                [hold.due(waiting, now), hold.until(waiting, now, STILL_MS)]
            })
            .flatten()
            .chain(restart)
            .min()
    }

    fn stalled(&self, slot: Slot, waiting: bool) -> bool {
        let now = self.clock.get();
        let holds = self.holds.borrow();
        let hold = match slot {
            Slot::Status => &holds.status,
            Slot::Pairings => &holds.pairings,
            Slot::Links => &holds.links,
            Slot::Plan => &holds.plan,
            Slot::Stopping => &holds.stopping,
            Slot::Access => &holds.access,
        };
        hold.past(waiting, now, STILL_MS)
    }

    /// Working while the wait is young. Still loading, with Retry, once it has run for
    /// [`STILL_MS`]. Nothing while the placeholder is still hidden.
    fn waiting_blocks(&self, slot: Slot, waiting: bool) -> Vec<Block> {
        if self.stalled(slot, waiting) {
            let act = match slot {
                Slot::Stopping => Act::TurnOffLink,
                Slot::Access => Act::ShowAccess,
                Slot::Status | Slot::Pairings | Slot::Links | Slot::Plan => Act::Refresh,
            };
            vec![
                Block::Paragraph {
                    text: words::STILL_LOADING.to_owned(),
                    tone: Tone::Secondary,
                },
                Block::Buttons(vec![Control::button(act, words::RETRY, true)]),
            ]
        } else if self.cue(slot, waiting) == Cue::Shown {
            vec![Block::Loading(words::WORKING.to_owned())]
        } else {
            Vec::new()
        }
    }

    fn cue(&self, slot: Slot, waiting: bool) -> Cue {
        let now = self.clock.get();
        let mut holds = self.holds.borrow_mut();
        let hold = match slot {
            Slot::Status => &mut holds.status,
            Slot::Pairings => &mut holds.pairings,
            Slot::Links => &mut holds.links,
            Slot::Plan => &mut holds.plan,
            Slot::Stopping => &mut holds.stopping,
            Slot::Access => &mut holds.access,
        };
        hold.cue(waiting, now)
    }

    fn status_view(&self) -> Reading<&Status> {
        let waiting = is_pending(&self.status);
        self.viewed(Slot::Status, waiting, &self.status)
    }

    fn pairings_view(&self) -> Reading<&Pairings> {
        let waiting = is_pending(&self.pairings);
        self.viewed(Slot::Pairings, waiting, &self.pairings)
    }

    fn links_view(&self) -> Reading<&GuestLinks> {
        let waiting = is_pending(&self.links);
        self.viewed(Slot::Links, waiting, &self.links)
    }

    fn plan_view(&self) -> Reading<&AccountPlan> {
        let waiting = is_pending(&self.plan);
        self.viewed(Slot::Plan, waiting, &self.plan)
    }

    fn viewed<'a, T>(&'a self, slot: Slot, waiting: bool, read: &'a Read<T>) -> Reading<&'a T> {
        if self.stalled(slot, waiting) {
            return Reading::Still;
        }
        project(self.cue(slot, waiting), read)
    }

    /// The jobs that read what `page` shows: the status, and the page's own list. A page shown
    /// again never shows an access list asked for before.
    pub fn opened(&mut self, page: Page) -> Vec<Job> {
        self.left();
        self.access = Read::Unasked;
        self.access_again = false;
        self.access_pressed = false;
        self.read_page(page)
    }

    fn read_page(&mut self, page: Page) -> Vec<Job> {
        if page == Page::Welcome && self.step.is_none() {
            self.step = Some(Step::Account);
        }
        if page == Page::Devices {
            // The page's block of this computer reads the host and its figures count the
            // open guest links; the list greys what the plan locks, which is asked once, and
            // again as the Account page opens.
            let mut jobs: Vec<Job> = self.read(Request::Status, false).into_iter().collect();
            jobs.extend(self.read(Request::GuestLinks, false));
            if matches!(self.plan, Read::Unasked) {
                jobs.extend(self.read(Request::AccountPlan, false));
            }
            return jobs;
        }
        if !self.reads_host(page) {
            return Vec::new();
        }
        let mut jobs: Vec<Job> = self.read(Request::Status, false).into_iter().collect();
        match page {
            Page::ThisPc => jobs.extend(self.read(Request::Pairings, false)),
            Page::GuestLinks => {
                jobs.extend(self.read(Request::GuestLinks, false));
                jobs.extend(self.read(Request::AccountPlan, false));
            }
            Page::Account => jobs.extend(self.read(Request::AccountPlan, false)),
            _ => {}
        }
        jobs
    }

    /// What keeps `page` up to date, which the window asks every [`FOLLOW_EVERY_MS`] while it
    /// is on screen: a watch of the host and its settings ([`Job::Watch`]), which tells a
    /// change within a fraction of a second, or a quick read each time where a watch could
    /// not be had; a full read once a minute either way, with the pairings while a pairing
    /// code is on screen. No read of the status while one is out, and none for a page that
    /// shows nothing `rdx` says.
    pub fn follow(&mut self, page: Page) -> Vec<Job> {
        if !self.reads_host(page) && page != Page::Devices {
            return Vec::new();
        }
        let Some(sign_in_startup) = self.status.got().map(|status| status.sign_in_startup) else {
            return self
                .read_keeping_bare_failure(Request::Status)
                .into_iter()
                .collect();
        };
        let mut jobs = Vec::new();
        let mut is_full = false;
        if self.quick_reads >= QUICK_READS_PER_FULL {
            if let Some(job) = self.read(Request::Status, false) {
                self.quick_reads = 0;
                is_full = true;
                jobs.push(job);
            }
        } else {
            match self.watch {
                Watch::Off => {
                    self.watch = Watch::On {
                        sign_in_startup,
                        told: false,
                    };
                    self.quick_reads += 1;
                    jobs.push(Job::Watch { sign_in_startup });
                }
                Watch::On { .. } => self.quick_reads += 1,
                Watch::Unable => {
                    if let Some(job) = self.read(Request::QuickStatus { sign_in_startup }, false) {
                        self.quick_reads += 1;
                        jobs.push(job);
                    }
                }
            }
        }
        // The page's own list goes with a full read, and a device that pairs with the code on
        // screen shows at once.
        match page {
            Page::ThisPc if is_full || self.code.is_some() => {
                jobs.extend(self.read(Request::Pairings, false));
            }
            Page::GuestLinks | Page::Devices if is_full => {
                jobs.extend(self.read(Request::GuestLinks, false));
            }
            _ => {}
        }
        jobs
    }

    fn read_keeping_bare_failure(&mut self, request: Request) -> Option<Job> {
        self.read_in(request, false, true)
    }

    /// The job that reads the status, the pairings or the guest links, unless that read is
    /// under way already (`again` asks once more anyway, after a change). What the last read
    /// gave stays on the page until the new one answers.
    fn read(&mut self, request: Request, again: bool) -> Option<Job> {
        self.read_in(request, again, false)
    }

    fn read_in(&mut self, request: Request, again: bool, keep_bare_failure: bool) -> Option<Job> {
        let (slot, is_asking) = match request {
            Request::Status | Request::QuickStatus { .. } => {
                (0, matches!(self.status, Read::Asking))
            }
            Request::Pairings => (1, matches!(self.pairings, Read::Asking)),
            Request::GuestLinks => (2, matches!(self.links, Read::Asking)),
            Request::AccountPlan => (3, matches!(self.plan, Read::Asking)),
            _ => return None,
        };
        if self.reading[slot] && !again {
            return None;
        }
        self.reading[slot] = true;
        if slot == 0 {
            self.heard = None;
        }
        if !is_asking {
            let now = self.clock.get();
            let began = match slot {
                0 => begin_ask(&mut self.status, keep_bare_failure),
                1 => begin_ask(&mut self.pairings, keep_bare_failure),
                2 => begin_ask(&mut self.links, keep_bare_failure),
                3 => begin_ask(&mut self.plan, keep_bare_failure),
                _ => false,
            };
            if began {
                // A new ask drops the previous start. Check Again and the follow read
                // would otherwise still be measured from that start, and Working shows at once.
                let mut holds = self.holds.borrow_mut();
                match slot {
                    0 => holds.status.restart(now),
                    1 => holds.pairings.restart(now),
                    2 => holds.links.restart(now),
                    3 => holds.plan.restart(now),
                    _ => {}
                }
            }
        }
        if matches!(request, Request::Status | Request::QuickStatus { .. }) {
            self.status_round = self.status_round.saturating_add(1);
        }
        Some(Job::Ask(request))
    }

    /// The status ask a window tags onto the answer it is about to run.
    pub fn status_round(&self) -> u64 {
        self.status_round
    }

    /// The account generation a window tags onto account-scoped reads (`AccountDeviceList`,
    /// `GuestLinks`, `AccountPlan`), so a prior account's answer cannot land after sign-in or
    /// sign-out.
    pub fn account_gen(&self) -> u64 {
        self.account_gen
    }

    /// Drops everything cached for the prior account (including stale values on failed reads)
    /// and advances `account_gen` so in-flight account reads from before this transition drop.
    fn clear_account_state(&mut self) {
        self.account_gen = self.account_gen.saturating_add(1);
        self.account_devices = None;
        self.account_devices_asking = false;
        self.links = Read::Unasked;
        self.plan = Read::Unasked;
        self.reading[2] = false;
        self.reading[3] = false;
        self.read_at[2] = None;
        self.read_at[3] = None;
        let mut holds = self.holds.borrow_mut();
        holds.links = Hold::default();
        holds.plan = Hold::default();
    }

    /// Windows: the saved administrator-rights choice (`elevated.saved`), if any.
    fn saved_elevated(&self) -> Option<bool> {
        self.status
            .shown()
            .and_then(|status| status.elevated.as_ref()?.saved)
    }

    /// Signed-in devices: a read that neither waits for a change nor holds one up.
    fn show_account_devices(&mut self) -> Vec<Job> {
        self.ask_account_devices(false).into_iter().collect()
    }

    fn ask_account_devices(&mut self, again: bool) -> Option<Job> {
        if self.account_devices_asking && !again {
            return None;
        }
        self.account_devices_asking = true;
        Some(Job::Ask(Request::AccountDeviceList))
    }

    /// Whether the guest link is up or coming up: the window keeps its bridge.
    pub fn has_link(&self) -> bool {
        matches!(
            self.link,
            LinkState::Preparing(_) | LinkState::Live { .. } | LinkState::Stopping
        )
    }

    /// Whether the guest link was turned off and its bridge has not said so yet.
    pub fn is_stopping_link(&self) -> bool {
        matches!(self.link, LinkState::Stopping)
    }

    /// The pairing code on screen, which the window must have drawn before the host is told.
    pub fn code(&self) -> Option<&PairingCode> {
        self.code.as_ref()
    }

    /// The code was never drawn and its offer is withdrawn: the host closes it, so the page
    /// must not show it later as if it were still open.
    pub fn withdraw_code(&mut self) {
        self.code = None;
    }

    /// One second passed while a code is shown: it counts down, and goes once it ended.
    pub fn tick(&mut self) -> bool {
        let Some(code) = self.code.as_mut() else {
            return false;
        };
        code.expires_in_secs = code.expires_in_secs.saturating_sub(1);
        if code.expires_in_secs == 0 {
            self.code = None;
        }
        true
    }

    /// Whether the account's plan unlocks `feature`: None while the plan is not known, which
    /// greys nothing (the command still answers by its own gate).
    pub fn unlocks(&self, feature: PremiumFeature) -> Option<bool> {
        let plan = self.plan.got()?;
        plan.features
            .iter()
            .find(|access| access.feature == feature)
            .map(|access| access.unlocked)
    }

    fn is_signed_in(&self) -> bool {
        self.status
            .shown()
            .is_some_and(|status| status.account.email.is_some())
    }

    fn is_hosting(&self) -> bool {
        self.status
            .shown()
            .is_some_and(|status| matches!(status.host, HostState::Running(_)))
    }

    /// Whether the loaded host status supports host microphone forwarding.
    fn supports_host_mic(&self) -> bool {
        self.status
            .shown()
            .is_some_and(|status| status.virtual_mic.is_some() || status.host_mic.is_some())
    }

    /// How Restart Hosting starts the host again, as the Mac app does: at sign-in where
    /// sign-in startup is on, else in the background. None unless a host started in the
    /// background runs.
    fn restart_start(&self) -> Option<Act> {
        let status = self.status.got()?;
        let HostState::Running(host) = &status.host else {
            return None;
        };
        (host.start == HostStart::Background).then_some(
            if status.sign_in_startup == SignInStartup::On {
                Act::SignInStartup(true)
            } else {
                Act::StartHosting
            },
        )
    }

    fn start_hosting(&self) -> HostAction {
        let status = self.status.got();
        let elevated = status.and_then(|status| status.elevated.as_ref()?.saved);
        let at_sign_in = status.is_some_and(|status| status.sign_in_startup == SignInStartup::On);
        let flags = StartFlags::default();
        match (elevated, at_sign_in) {
            (Some(true), _) => HostAction::SignInStartup {
                flags,
                elevated: Some(true),
            },
            (Some(false), true) => HostAction::SignInStartup {
                flags,
                elevated: Some(false),
            },
            _ => HostAction::Background { flags },
        }
    }

    /// A control was used. `email` and `code` are what the two fields hold.
    pub fn act(&mut self, page: Page, act: Act, email: &str, code: &str) -> Vec<Job> {
        let is_start = act == Act::StartHosting;
        let jobs = self.act_one(page, act, email, code);
        self.offer_follows_act(is_start, &jobs);
        jobs
    }

    /// What a control asks for. The hub's own follow-ups (Restart Hosting's start) come here
    /// directly, so they arm nothing a press would.
    fn act_one(&mut self, page: Page, act: Act, email: &str, code: &str) -> Vec<Job> {
        // A host act's arm is for a press of its own, as a guest link's is: any other control
        // takes it away, a guest link's, Restart Hosting's and Reset All's among them.
        if !act.is_host_press() {
            self.host_arm.set(None);
        }
        // A guest link's arm is for a press of its own pair: any other control takes it away,
        // Restart Hosting's among them.
        if !act.is_guest_press() {
            self.guest_arm.set(None);
        }
        // Reset All's arm likewise, so arming it also takes a standing Restart, guest or host
        // arm.
        if !matches!(act, Act::ArmResetAll | Act::ConfirmResetAll) {
            self.reset_all_arm.set(None);
        }
        // Restart Hosting's arm is for its own second press: any other control takes it away.
        match act {
            Act::ArmRestart => return self.arm_restart(),
            Act::ConfirmRestart => return self.confirm_restart(page),
            Act::CancelRestart => {
                self.armed_at.set(None);
                return Vec::new();
            }
            _ => self.armed_at.set(None),
        }
        if let Some(jobs) = self.reset_all_act(&act) {
            return jobs;
        }
        if let Some(jobs) = self.guest_act(&act) {
            return jobs;
        }
        if let Some(jobs) = self.host_act(page, &act) {
            return jobs;
        }
        if self.is_one_press_refused(&act) || self.is_host_one_press_refused(&act) {
            return Vec::new();
        }
        self.perform(page, act, email, code)
    }

    /// What `act` asks for, past the arms and the refusals of [`Self::act`]: a second press
    /// that fired reaches its request here.
    fn perform(&mut self, page: Page, act: Act, email: &str, code: &str) -> Vec<Job> {
        if self.busy.is_some() && changes_something(&act) {
            return Vec::new();
        }
        let request = match &act {
            Act::Refresh => return self.refresh(page),
            Act::StartHosting => Request::Host {
                action: self.start_hosting(),
            },
            Act::StopHosting => Request::Host {
                action: HostAction::Stop,
            },
            Act::RestartHosting => {
                let Some(start) = self.restart_start() else {
                    return Vec::new();
                };
                self.restart = Some(start);
                Request::Host {
                    action: HostAction::Stop,
                }
            }
            Act::SignInStartup(true) => Request::Host {
                action: HostAction::SignInStartup {
                    flags: StartFlags::default(),
                    elevated: self.saved_elevated(),
                },
            },
            Act::Elevated(on) => Request::Setting {
                setting: HostSetting::Elevated,
                on: *on,
            },
            Act::SignInStartup(false) => Request::Host {
                action: HostAction::RemoveSignInStartup,
            },
            Act::Lan(on) => Request::Setting {
                setting: HostSetting::Lan,
                on: *on,
            },
            Act::Audio(on) => Request::Setting {
                setting: HostSetting::Audio,
                on: *on,
            },
            Act::Mic(on) => Request::Setting {
                setting: HostSetting::Mic,
                on: *on,
            },
            Act::MediaInside(on) => Request::Setting {
                setting: HostSetting::MediaInsideTailscale,
                on: *on,
            },
            Act::GuestDirectP2p(on) => Request::Setting {
                setting: HostSetting::GuestDirectP2p,
                on: *on,
            },
            Act::Web(on) => Request::Setting {
                setting: HostSetting::Web,
                on: *on,
            },
            Act::EditPassword => {
                self.editing_password = true;
                return Vec::new();
            }
            Act::RenamePairing(id) => {
                self.renaming = Some(id.clone());
                return Vec::new();
            }
            Act::CancelRename => {
                self.renaming = None;
                return Vec::new();
            }
            // The window hands the name field to `set_pairing_name`.
            Act::SaveRename => return Vec::new(),
            Act::CancelPassword => {
                self.editing_password = false;
                return Vec::new();
            }
            // The window hands the two fields to `set_password`.
            Act::SetPassword => return Vec::new(),
            Act::ClearPassword => Request::WebPasswordClear,
            Act::ResetPasswordTries => Request::WebPasswordResetAttempts,
            Act::AllowFirewall => Request::AllowFirewall,
            Act::InstallVirtualMic => Request::InstallVirtualMic,
            Act::UninstallVirtualMic => Request::UninstallVirtualMic,
            Act::ResetAttempts => Request::ResetAttempts,
            Act::PermissionSetup => Request::Host {
                action: HostAction::PermissionSetup,
            },
            // Reads that change nothing: they neither wait for a change nor hold one up.
            Act::ShowAccess => return self.show_access(),
            Act::ShowAccountDevices => return self.show_account_devices(),
            Act::RevokeDevice(id) => Request::AccountRevoke { id: id.clone() },
            Act::SignOutOthers => Request::AccountRevokeOthers,
            Act::CheckHost(machine) => Request::RemoteUpdate {
                machine: machine.clone(),
                check: true,
            },
            Act::UpdateHost(machine) => Request::RemoteUpdate {
                machine: machine.clone(),
                check: false,
            },
            Act::ResetQuality(device) => Request::QualityReset {
                device: device.clone(),
            },
            Act::ResetAllQuality => Request::QualityResetAll,
            Act::CopyAccessSnippet => Request::AccessSnippet {
                devices: Vec::new(),
                all: true,
            },
            Act::CopyDeviceAccessSnippet(device) => Request::AccessSnippet {
                devices: vec![device.clone()],
                all: false,
            },
            Act::Forget(id) => Request::PairingForget { id: id.clone() },
            Act::Revoke(id) => Request::GuestRevoke { id: id.clone() },
            Act::SignOut => Request::AccountSignOut,
            Act::SendCode => {
                let email = email.trim();
                if email.is_empty() {
                    self.say(page, vec![words::ENTER_EMAIL.to_owned()], false);
                    return Vec::new();
                }
                Request::AccountSendCode {
                    email: email.to_owned(),
                }
            }
            Act::ResendCode => {
                let SignIn::CodeSent(email) = &self.sign_in else {
                    return Vec::new();
                };
                Request::AccountSendCode {
                    email: email.clone(),
                }
            }
            Act::SignIn => {
                let SignIn::CodeSent(email) = &self.sign_in else {
                    return Vec::new();
                };
                let code = code.trim();
                if code.is_empty() {
                    self.say(page, vec![words::ENTER_SIGN_IN_CODE.to_owned()], false);
                    return Vec::new();
                }
                Request::AccountSignIn {
                    email: email.clone(),
                    code: code.to_owned(),
                }
            }
            Act::HideCode => {
                // The code goes from the screen; the host closes it when it ends.
                self.code = None;
                return Vec::new();
            }
            Act::ShowCode => {
                self.busy = Some(act);
                self.said = None;
                return vec![Job::Code];
            }
            Act::GuestDuration(index) => {
                self.duration = (*index).min(words::GUEST_DURATIONS.len() - 1);
                return Vec::new();
            }
            Act::GuestControl(on) => {
                self.guest_input = *on && !self.is_host_elevated();
                if !self.guest_input {
                    self.guest_mic = false;
                }
                return Vec::new();
            }
            Act::GuestSound(on) => {
                self.guest_audio = *on;
                return Vec::new();
            }
            Act::GuestMic(on) => {
                self.guest_mic =
                    self.supports_host_mic() && *on && self.guest_input && !self.is_host_elevated();
                return Vec::new();
            }
            Act::CreateLink => return self.start_link(),
            Act::CopyLink => {
                return match &self.link {
                    LinkState::Live { url, .. } => vec![Job::Copy(url.clone())],
                    _ => Vec::new(),
                };
            }
            Act::TurnOffLink => return self.stop_link(),
            Act::OtherEmail => {
                self.sign_in = SignIn::Email;
                return Vec::new();
            }
            Act::GetTailscale => return vec![Job::Open(words::TAILSCALE_DOWNLOAD)],
            Act::OpenTailscaleAcls => return vec![Job::Open(rdx_words::TAILSCALE_ACLS_URL)],
            Act::OpenPrivacy(pane) => return vec![Job::Open(pane.url())],
            Act::OpenNetworkSettings => {
                return vec![Job::Open(rdx_words::WINDOWS_NETWORK_SETTINGS_URL)];
            }
            Act::SeePlans => return vec![Job::Open(words::PRICING_URL)],
            Act::GoToAccount => return vec![Job::ShowPage(Page::Account)],
            Act::GoToThisPc => return vec![Job::ShowPage(Page::ThisPc)],
            Act::WelcomeNext => {
                self.step = Some(self.step.unwrap_or(Step::Account).next());
                self.drop_finished_change();
                self.said = None;
                return self.refresh(page);
            }
            Act::WelcomeBack => {
                self.step = Some(self.step.unwrap_or(Step::Account).back());
                self.drop_finished_change();
                self.said = None;
                return Vec::new();
            }
            Act::DismissChange => {
                self.drop_finished_change();
                return Vec::new();
            }
            Act::WelcomeDone => {
                self.step = Some(Step::Account);
                return vec![Job::WelcomeSeen];
            }
            // Taken before the wait for a change, above.
            Act::ArmRestart
            | Act::ConfirmRestart
            | Act::CancelRestart
            | Act::ArmTurnOff
            | Act::ConfirmTurnOff
            | Act::ArmRevoke(_)
            | Act::ConfirmRevoke(_)
            | Act::CancelGuestArm
            | Act::ArmHost(_)
            | Act::ConfirmHost(_)
            | Act::CancelHostArm
            | Act::ArmResetAll
            | Act::ConfirmResetAll
            | Act::CancelResetAll => return Vec::new(),
            Act::RestartStartAgain => return self.start_again(page),
        };
        if let Some(change) = act.change().filter(|change| change.is_quick()) {
            self.quick = Some(change);
        } else if let Some(change) = act.change() {
            self.change = Some(Change {
                change,
                state: Progress::Working,
                reason: None,
            });
        }
        self.busy = Some(act);
        self.said = None;
        vec![Job::Ask(request)]
    }

    /// Whether the running host is known to run with administrator rights (Windows), so it
    /// refuses guest links that grant pointer and keyboard control.
    pub(super) fn is_host_elevated(&self) -> bool {
        matches!(
            self.status.shown().map(|status| &status.host),
            Some(HostState::Running(host)) if host.elevated == Some(true)
        )
    }

    /// Whether the running host explicitly reports missing Screen Recording permission (macOS),
    /// so any guest link would fail to capture the screen until granted and restarted.
    pub(super) fn lacks_screen_recording(&self) -> bool {
        matches!(
            self.status.shown().map(|status| &status.host),
            Some(HostState::Running(host))
                if host
                    .permissions
                    .as_ref()
                    .is_some_and(|grants| grants.screen_recording == Grant::NotGranted)
        )
    }

    /// Starts a guest link with the duration and switches as they are, unless one is up or
    /// coming up.
    fn start_link(&mut self) -> Vec<Job> {
        if self.has_link() {
            return Vec::new();
        }
        let input = self.guest_input && !self.is_host_elevated();
        self.link = LinkState::Preparing(Vec::new());
        vec![Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[self.duration]),
            input,
            audio: self.guest_audio,
            mic: self.supports_host_mic() && input && self.guest_mic,
        }]
    }

    /// Turns the guest link off, or sends its stop again while it is being turned off.
    fn stop_link(&mut self) -> Vec<Job> {
        if !self.has_link() {
            return Vec::new();
        }
        self.link = LinkState::Stopping;
        self.holds.borrow_mut().stopping.restart(self.clock.get());
        vec![Job::StopGuest]
    }

    /// The connection password was typed twice. Two that differ are said so and nothing is
    /// sent; the length is judged by `rdx`, as `rdx host web password` judges it. The window
    /// empties both fields whatever comes of it. Setting a password acts directly without a
    /// separate confirmation step.
    pub fn set_password(&mut self, page: Page, first: &str, again: &str) -> Vec<Job> {
        self.armed_at.set(None);
        self.guest_arm.set(None);
        self.reset_all_arm.set(None);
        self.host_arm.set(None);
        if self.busy.is_some() || first.is_empty() || again.is_empty() {
            return Vec::new();
        }
        if first != again {
            self.say(page, vec![words::PASSWORD_MISMATCH.to_owned()], false);
            return Vec::new();
        }
        self.editing_password = false;
        self.busy = Some(Act::SetPassword);
        self.said = None;
        vec![Job::Ask(Request::WebPassword {
            password: Secret::new(first),
        })]
    }

    /// Saves the name typed for the pairing being renamed; an empty name clears the one
    /// saved, so the pairing goes by the name its device gave.
    pub fn set_pairing_name(&mut self, name: &str) -> Vec<Job> {
        self.armed_at.set(None);
        self.guest_arm.set(None);
        self.host_arm.set(None);
        self.reset_all_arm.set(None);
        let Some(id) = self.renaming.take() else {
            return Vec::new();
        };
        if self.busy.is_some() {
            return Vec::new();
        }
        let name = name.trim();
        self.busy = Some(Act::SaveRename);
        self.said = None;
        vec![Job::Ask(Request::PairingName {
            id,
            name: (!name.is_empty()).then(|| name.to_owned()),
        })]
    }

    /// Takes a finished hosting change's card away; one under way stays.
    fn drop_finished_change(&mut self) {
        if self
            .change
            .as_ref()
            .is_some_and(|change| change.state != Progress::Working)
        {
            self.change = None;
        }
    }

    /// The word beside the live dot above the lead: while the host runs and is not stopping.
    pub fn hosting_word(&self) -> Option<&'static str> {
        match &self.status.got()?.host {
            HostState::Running(host) if host.start != HostStart::Stopping => Some(words::HOSTING),
            _ => None,
        }
    }

    /// The one inverted block the Computers page opens with: what this computer's host is
    /// doing now and its one action. Quiet, then a placeholder, until the host has been
    /// read. A read that failed keeps the last block when there is one.
    pub fn host_block(&self) -> Reading<HostBlock> {
        map_reading(self.status_view(), |status| self.host_block_of(status))
    }

    /// Start, stop and the host's switches wait while a change is under way, and while the
    /// status read has failed: those controls would act on a host the page could not re-read.
    fn controls_idle(&self) -> bool {
        self.busy.is_none() && !matches!(self.status, Read::Failed { .. })
    }

    fn host_block_of(&self, status: &Status) -> HostBlock {
        let running = match &status.host {
            HostState::Running(host) if host.start != HostStart::Stopping => Some(host),
            _ => None,
        };
        let (lead, note) = host_lead(&status.host);
        HostBlock {
            is_live: running.is_some(),
            label: host_label(crate::words::PLATFORM, running.is_some()),
            lead,
            note,
            control: self.lead_control(status),
        }
    }

    /// The lead's one action, the page's primary one either way: Stop Hosting while a host
    /// runs (its first press in a hub that asks twice), else Start Hosting. This PC, the
    /// Welcome's Host step and Computers' block all take it from here.
    fn lead_control(&self, status: &Status) -> Control {
        let idle = self.controls_idle();
        match &status.host {
            HostState::Running(_) if self.host_arming => {
                self.host_arm_button(HostArm::StopHosting, words::STOP_HOSTING_ARM, true)
            }
            HostState::Running(_) => Control::accent(Act::StopHosting, words::STOP_HOSTING, idle),
            _ => Control::accent(
                Act::StartHosting,
                words::START_HOSTING,
                idle && status.can_host && !matches!(status.host, HostState::Isolated),
            ),
        }
    }

    /// This PC's Restart Hosting: in a hub that asks twice, the first press of Restart
    /// Hosting's own arm, as on Settings; else the one press.
    fn restart_control(&self, idle: bool) -> Control {
        if self.host_arming {
            Control::button(
                Act::ArmRestart,
                words::RESTART_HOSTING_ARM,
                self.can_arm_restart(),
            )
        } else {
            Control::button(Act::RestartHosting, words::RESTART_HOSTING, idle)
        }
    }

    /// The lead of This PC and Computers, and the row of its one action.
    fn lead_blocks(&self, status: &Status) -> Vec<Block> {
        let (lead, note) = host_lead(&status.host);
        vec![
            Block::Hero {
                title: lead,
                body: note.to_owned(),
            },
            Block::Buttons(vec![self.lead_control(status)]),
        ]
    }

    /// How many guest links are live. The cell waits on its own, and a failed read keeps the
    /// last count.
    pub fn live_links(&self) -> Reading<usize> {
        map_reading(self.links_view(), |links| live_count(links))
    }

    /// Whether a hosting change is under way: the window turns its spinner.
    pub fn is_changing(&self) -> bool {
        self.change
            .as_ref()
            .is_some_and(|change| change.state == Progress::Working)
    }

    /// A hosting change ended: its card says so in a short title, with why under a failure.
    /// A page without the card gets the title as a toast; in a hub that asks twice, Computers
    /// keeps the card under its host block ([`Hub::host_blocks`]). Returns whether the answer
    /// was a hosting change's.
    fn finish_change(&mut self, page: Page, reason: Option<String>, ok: bool) -> bool {
        if let Some(quick) = self.quick.take() {
            self.tell(words::change_told(quick, ok, reason.as_deref()), ok);
            return true;
        }
        let Some(change) = self
            .change
            .as_mut()
            .filter(|change| change.state == Progress::Working)
        else {
            return false;
        };
        change.state = if ok { Progress::Done } else { Progress::Failed };
        change.reason = reason;
        let has_card = matches!(page, Page::ThisPc | Page::Welcome)
            || (self.host_arming && page == Page::Devices);
        if !has_card {
            let told = words::change_told(change.change, ok, change.reason.as_deref());
            self.tell(told, ok);
        }
        true
    }

    fn refresh(&mut self, page: Page) -> Vec<Job> {
        let ask_status_again = self.reading[0]
            && matches!(self.status, Read::Failed { stale: None, .. })
            && reads_on(page).contains(&0);
        self.restart_reads_still_out(page);
        if ask_status_again {
            let mut jobs = self
                .read_in(Request::Status, true, true)
                .into_iter()
                .collect::<Vec<_>>();
            jobs.extend(self.read_page(page));
            jobs.extend(self.refresh_access(page));
            return jobs;
        }
        let mut jobs = self.read_page(page);
        jobs.extend(self.refresh_access(page));
        jobs
    }

    /// Refresh on This PC asks again for an access list it shows.
    fn refresh_access(&mut self, page: Page) -> Vec<Job> {
        let is_shown = matches!(self.access, Read::Got(_) | Read::Failed { .. });
        if page == Page::ThisPc && is_shown {
            self.ask_access_again()
        } else {
            Vec::new()
        }
    }

    /// Show Who Has Access, or its Retry: the wait starts again, and the list is asked unless
    /// an ask is out already.
    fn show_access(&mut self) -> Vec<Job> {
        self.holds.borrow_mut().access.restart(self.clock.get());
        self.access_pressed = true;
        if matches!(self.access, Read::Asking) {
            return Vec::new();
        }
        self.access = Read::Asking;
        self.send_access()
    }

    /// The list on the page may no longer be what the host does: it is asked again. One that
    /// is being asked is asked once more after its answer, which is then not drawn.
    fn ask_access_again(&mut self) -> Vec<Job> {
        match self.access {
            Read::Unasked => Vec::new(),
            Read::Asking => {
                self.access_again = true;
                Vec::new()
            }
            Read::Got(_) | Read::Failed { .. } => {
                self.holds.borrow_mut().access.restart(self.clock.get());
                self.access = Read::Asking;
                self.send_access()
            }
        }
    }

    /// One ask out at a time: while one is, the next goes once it answered.
    fn send_access(&mut self) -> Vec<Job> {
        if self.access_out {
            self.access_again = true;
            return Vec::new();
        }
        self.access_out = true;
        vec![Job::Ask(Request::AccessList)]
    }

    /// The access list's answer, or why it failed. It is drawn only where the page still asks
    /// for it and nothing that may have changed it came since it was asked.
    fn access_landed(&mut self, got: Result<AccessList, String>) -> Vec<Job> {
        self.access_out = false;
        if !matches!(self.access, Read::Asking) {
            self.access_again = false;
            return Vec::new();
        }
        if std::mem::take(&mut self.access_again) {
            return self.send_access();
        }
        let is_pressed = std::mem::take(&mut self.access_pressed);
        match got {
            Ok(list) => {
                // Only a list Tailscale was read for is told: one it was not read for says why
                // on the page, and a failure's paragraph is told there already.
                if is_pressed && list.unread.is_none() {
                    let told = words::who_has_access_told(list.devices.len());
                    self.say(Page::ThisPc, vec![told], true);
                }
                self.access = Read::Got(list);
            }
            Err(sentence) => self.access.fail(sentence),
        }
        Vec::new()
    }

    /// A status landed. Where it says a host runs, or that none does, and the last status that
    /// said either said the other, the host started or stopped since the list was asked: the
    /// list is asked again, shown or being asked. The list's own rule is not compared with the
    /// status, which another read gave, so a lasting disagreement does not ask it again and
    /// again. A status that says neither is passed over.
    fn access_follows_status(&mut self) -> Vec<Job> {
        let host_runs = match self.status.got().map(|status| &status.host) {
            Some(HostState::Running(_)) => true,
            Some(HostState::NotRunning) => false,
            Some(HostState::Unreadable | HostState::Isolated) | None => return Vec::new(),
        };
        match self.status_host_runs.replace(host_runs) {
            Some(before) if before != host_runs => self.ask_access_again(),
            _ => Vec::new(),
        }
    }

    /// Restarts the wait of each read that is still out. The ask stays the one already
    /// running, except a bare status failure, which [`Self::refresh`] asks again.
    fn restart_reads_still_out(&mut self, page: Page) {
        let now = self.clock.get();
        let mut holds = self.holds.borrow_mut();
        for &slot in reads_on(page) {
            if !self.reading[slot] {
                continue;
            }
            match slot {
                0 => holds.status.restart(now),
                1 => holds.pairings.restart(now),
                2 => holds.links.restart(now),
                3 => holds.plan.restart(now),
                _ => {}
            }
        }
    }

    /// What came of a job. Returns the jobs that follow: a change is followed by a new read
    /// of the status, so that the page says what the host now says. A guest link's or a host
    /// act's arm whose target this leaves impossible goes.
    pub fn outcome(&mut self, page: Page, outcome: Outcome) -> Vec<Job> {
        let jobs = self.outcome_one(page, outcome);
        self.guest_arm_follows();
        self.host_arm_follows();
        jobs
    }

    pub fn outcome_changed(&mut self, page: Page, outcome: Outcome) -> (Vec<Job>, bool) {
        let before = self.visible_state();
        let jobs = self.outcome(page, outcome);
        let changed = self.visible_state() != before;
        (jobs, changed)
    }

    pub fn set_tailscale_health(&mut self, health: TailscaleHealthInfo) -> bool {
        let next = Some(health);
        if self.tailscale_health == next {
            return false;
        }
        self.tailscale_health = next;
        true
    }

    fn visible_state(&self) -> VisibleState {
        let guest_arm = self.guest_arm.take();
        self.guest_arm.set(guest_arm.clone());
        let host_arm = self.host_arm.take();
        self.host_arm.set(host_arm.clone());
        VisibleState {
            status: self.status.clone(),
            pairings: self.pairings.clone(),
            links: self.links.clone(),
            plan: self.plan.clone(),
            access: self.access.clone(),
            tailscale_health: self.tailscale_health.clone(),
            busy: self.busy.clone(),
            said: self.said.clone(),
            told_len: self.told.borrow().len(),
            change: self.change.clone(),
            restart: self.restart.clone(),
            armed_at: self.armed_at.get(),
            run: self.run.clone(),
            offer: self.offer.clone(),
            guest_arm,
            host_arm,
            reset_all_arm: self.reset_all_arm.get(),
            reset_all: self.reset_all.clone(),
            code: self.code.clone(),
            link: self.link.clone(),
            sign_in: self.sign_in.clone(),
            editing_password: self.editing_password,
            renaming: self.renaming.clone(),
            step: self.step,
            account_devices: self.account_devices.clone(),
            account_devices_asking: self.account_devices_asking,
            account_gen: self.account_gen,
        }
    }

    fn outcome_one(&mut self, page: Page, outcome: Outcome) -> Vec<Job> {
        match outcome {
            Outcome::Answer(request, answer) => self.answered(page, None, request, answer),
            Outcome::StatusRound {
                round,
                request,
                answer,
            } => {
                if round != self.status_round {
                    return Vec::new();
                }
                self.answered(page, Some(round), request, answer)
            }
            Outcome::AccountRound {
                round,
                request,
                answer,
            } => {
                if round != self.account_gen {
                    return Vec::new();
                }
                self.answered(page, None, request, answer)
            }
            Outcome::Watched {
                sign_in_startup,
                quick,
            } => {
                // A watch asked with another sign-in startup words the host's lines by it:
                // its reads are left, and the next follow starts a watch that matches.
                let current = self.status.got().map(|status| status.sign_in_startup);
                if current != Some(sign_in_startup) {
                    if matches!(self.watch, Watch::On { sign_in_startup: asked, .. } if asked == sign_in_startup)
                    {
                        self.watch = Watch::Off;
                    }
                    return Vec::new();
                }
                if let Watch::On {
                    sign_in_startup: asked,
                    ..
                } = self.watch
                {
                    if asked == sign_in_startup {
                        self.watch = Watch::On {
                            sign_in_startup,
                            told: true,
                        };
                    }
                }
                if self.reading[0] {
                    self.heard = Some((*quick).clone());
                }
                if let Read::Got(status) = &mut self.status {
                    status.take_quick(*quick);
                }
                self.restart_status_landed();
                let mut jobs = self.access_follows_status();
                jobs.extend(self.offer_follows_status(None));
                jobs
            }
            Outcome::WatchEnded { sign_in_startup } => {
                // The end of a watch left for another one is not the end of that one.
                if let Watch::On {
                    sign_in_startup: asked,
                    told,
                } = self.watch
                {
                    if asked == sign_in_startup {
                        self.watch = if told { Watch::Off } else { Watch::Unable };
                    }
                }
                Vec::new()
            }
            Outcome::CodeNotShown => {
                self.code = None;
                let sentence = rdx_words::app_bridge::CODE_NOT_SHOWN.to_owned();
                self.say(Page::ThisPc, vec![sentence], false);
                Vec::new()
            }
            Outcome::Code(answer) => {
                self.busy = None;
                match answer {
                    Ok(Answer::PairingCode(code)) => self.code = Some(code),
                    Ok(Answer::Refused { sentence }) => self.say(page, vec![sentence], false),
                    Ok(_) => self.say(page, vec![Fault::Failed.sentence()], false),
                    Err(fault) => self.say(page, vec![fault.sentence()], false),
                }
                Vec::new()
            }
            Outcome::Guest(event) => {
                match event {
                    GuestEvent::Note { line } | GuestEvent::Report { line, .. } => {
                        match &mut self.link {
                            LinkState::Preparing(lines) | LinkState::Live { lines, .. } => {
                                lines.push(line);
                            }
                            _ => {}
                        }
                    }
                    GuestEvent::Ready { url } => {
                        // A link turned off before its address came stays off: the address,
                        // a secret, is wiped as it is dropped.
                        let url = Zeroizing::new(url);
                        if matches!(self.link, LinkState::Stopping) {
                            return Vec::new();
                        }
                        let lines = match std::mem::take(&mut self.link) {
                            LinkState::Preparing(lines) => lines,
                            _ => Vec::new(),
                        };
                        self.link = LinkState::Live { url, lines };
                        // The new link's row, where the list asks twice before it revokes.
                        if self.guest_arming && page == Page::GuestLinks {
                            return self.read(Request::GuestLinks, true).into_iter().collect();
                        }
                    }
                    GuestEvent::Ended { ok, line } => {
                        self.link = LinkState::Ended { ok, line };
                        // The list says how the link ended.
                        if page == Page::GuestLinks {
                            return self.read(Request::GuestLinks, true).into_iter().collect();
                        }
                    }
                }
                Vec::new()
            }
            Outcome::GuestFault(fault) => {
                self.link = LinkState::Ended {
                    ok: false,
                    line: Some(fault.sentence()),
                };
                Vec::new()
            }
            Outcome::Copied(is_copied) => {
                // Only a copy the clipboard took is said; one it refused leaves the page as it
                // was.
                if is_copied {
                    self.say(page, vec![words::COPIED.to_owned()], true);
                }
                Vec::new()
            }
        }
    }

    fn say(&mut self, page: Page, lines: Vec<String>, ok: bool) {
        if page == Page::Welcome {
            self.said = Some((page, lines, ok));
        } else if !lines.is_empty() {
            self.tell(lines.join("\n"), ok);
        }
    }

    /// A press's outcome, for the window's toasts.
    fn tell(&mut self, text: String, ok: bool) {
        self.told.get_mut().push(Toast::told(text, ok));
    }

    /// What changes said since the last call, oldest first: the window shows them as toasts.
    pub fn take_told(&mut self) -> Vec<Toast> {
        std::mem::take(self.told.get_mut())
    }

    /// An answer, then what it says of the access list: any answer to a hosting change, and a
    /// status that landed, may leave the list no longer what the host does. `round` is the
    /// status round a window tagged a status ask with ([`Outcome::StatusRound`]).
    fn answered(
        &mut self,
        page: Page,
        round: Option<u64>,
        request: Request,
        answer: Result<Answer, Fault>,
    ) -> Vec<Job> {
        let is_host_change = matches!(request, Request::Host { .. });
        let is_status = matches!(request, Request::Status | Request::QuickStatus { .. });
        let full_round = match (&request, &answer) {
            (Request::Status, Ok(Answer::Status(_))) => round,
            _ => None,
        };
        let run_step = self.run_step(&request);
        let run_result = run_step.map(|_| hosting_result(&answer));
        if let Request::Host { action } = &request {
            self.offer_answered(action, &hosting_result(&answer));
        }
        let mut jobs = self.answered_one(page, request, answer);
        if let (Some(step), Some(result)) = (run_step, run_result) {
            self.run_answered(step, result, &jobs);
        }
        if is_host_change {
            jobs.extend(self.ask_access_again());
        } else if is_status {
            jobs.extend(self.access_follows_status());
            self.restart_status_landed();
            jobs.extend(self.offer_follows_status(full_round));
        }
        jobs
    }

    fn answered_one(
        &mut self,
        page: Page,
        request: Request,
        answer: Result<Answer, Fault>,
    ) -> Vec<Job> {
        match request {
            Request::Status | Request::QuickStatus { .. } => self.reading[0] = false,
            Request::Pairings => self.reading[1] = false,
            Request::GuestLinks => self.reading[2] = false,
            Request::AccountPlan => self.reading[3] = false,
            _ => {}
        }
        if self.is_reset_all_answer(&request) {
            return self.reset_all_answered(answer);
        }
        if let Request::GuestRevoke { id } = &request {
            return self.revoke_answered(page, id, answer);
        }
        // Restart Hosting's start is armed for the one answer to its own stop: any answer to a
        // hosting change disarms it, so a stop that failed or was refused never leaves it to
        // fire behind a later change that went through.
        let restart = match &request {
            Request::Host { action } => self.restart.take().filter(|_| *action == HostAction::Stop),
            _ => None,
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(fault) => {
                let sentence = fault.sentence();
                match request {
                    Request::Status | Request::QuickStatus { .. } => self.status.fail(sentence),
                    Request::Pairings => self.pairings.fail(sentence),
                    Request::GuestLinks => self.links.fail(sentence),
                    Request::AccountPlan => self.plan.fail(sentence),
                    Request::AccessList => return self.access_landed(Err(sentence)),
                    Request::AccountDeviceList => {
                        if std::mem::take(&mut self.account_devices_asking) {
                            self.say(page, vec![sentence], false);
                        }
                    }
                    _ => {
                        self.busy = None;
                        if !self.finish_change(page, Some(sentence.clone()), false) {
                            self.say(page, vec![sentence], false);
                        }
                    }
                }
                return Vec::new();
            }
        };
        match (request, answer) {
            (Request::Status, Answer::Status(status)) => {
                let mut status = *status;
                if let Some(heard) = self.heard.take() {
                    status.take_quick(heard);
                }
                if self
                    .status
                    .shown()
                    .is_some_and(|prior| prior.account.email != status.account.email)
                {
                    self.clear_account_state();
                }
                self.status = Read::Got(status);
                self.read_at[0] = Some(unix_secs());
                self.quick_reads = 0;
                if self.watch == Watch::Unable {
                    self.watch = Watch::Off;
                }
                Vec::new()
            }
            (Request::QuickStatus { .. }, Answer::QuickStatus(quick)) => {
                match &mut self.status {
                    Read::Got(status) => status.take_quick(*quick),
                    // Nothing full to add it to: the next read is a full one.
                    _ => self.quick_reads = QUICK_READS_PER_FULL,
                }
                Vec::new()
            }
            (Request::Pairings, Answer::Pairings(pairings)) => {
                self.pairings = Read::Got(pairings);
                self.read_at[1] = Some(unix_secs());
                Vec::new()
            }
            (Request::GuestLinks, Answer::GuestLinks(links)) => {
                self.links = Read::Got(links);
                self.read_at[2] = Some(unix_secs());
                Vec::new()
            }
            (Request::AccountPlan, Answer::AccountPlan(plan)) => {
                self.plan = Read::Got(plan);
                self.read_at[3] = Some(unix_secs());
                Vec::new()
            }
            (Request::AccountPlan, answer) => {
                self.plan.fail(match answer {
                    Answer::Refused { sentence } => sentence,
                    _ => Fault::Failed.sentence(),
                });
                Vec::new()
            }
            (Request::Status | Request::QuickStatus { .. }, Answer::Refused { sentence }) => {
                self.status.fail(sentence);
                Vec::new()
            }
            (Request::Pairings, Answer::Refused { sentence }) => {
                self.pairings.fail(sentence);
                Vec::new()
            }
            (Request::GuestLinks, Answer::Refused { sentence }) => {
                self.links.fail(sentence);
                Vec::new()
            }
            (
                request @ (Request::Status
                | Request::QuickStatus { .. }
                | Request::Pairings
                | Request::GuestLinks),
                _,
            ) => {
                let failed = Fault::Failed.sentence();
                match request {
                    Request::Status | Request::QuickStatus { .. } => self.status.fail(failed),
                    Request::Pairings => self.pairings.fail(failed),
                    _ => self.links.fail(failed),
                }
                Vec::new()
            }
            (Request::AccessList, Answer::AccessList(list)) => self.access_landed(Ok(list)),
            (Request::AccessList, answer) => self.access_landed(Err(match answer {
                Answer::Refused { sentence } => sentence,
                _ => Fault::Failed.sentence(),
            })),
            (Request::AccountDeviceList, Answer::AccountDevices(list)) => {
                if std::mem::take(&mut self.account_devices_asking) {
                    self.account_devices = Some(list.devices);
                }
                Vec::new()
            }
            (Request::AccountDeviceList, answer) => {
                if std::mem::take(&mut self.account_devices_asking) {
                    let sentence = match answer {
                        Answer::Refused { sentence } => sentence,
                        _ => Fault::Failed.sentence(),
                    };
                    self.say(page, vec![sentence], false);
                }
                Vec::new()
            }
            // A setting's switch is told in a toast of the app's own words for what the
            // running host did, read from the host's own report.
            (
                Request::Setting { .. },
                answer @ (Answer::Setting { .. } | Answer::NotChanged { .. }),
            ) => {
                self.busy = None;
                let took = match answer {
                    Answer::Setting { took } => Ok(took.into()),
                    Answer::NotChanged { reason } => Err(reason.into()),
                    _ => unreachable!("the arm takes only a setting's answers"),
                };
                if let Some(quick) = self.quick.take() {
                    let ok = took.is_ok();
                    self.tell(words::setting_told(quick, took), ok);
                }
                self.read(Request::Status, true).into_iter().collect()
            }
            // A hosting change is told by why it failed, in the app's words.
            (Request::Host { .. }, Answer::Hosting { fault }) => {
                self.busy = None;
                let reason =
                    fault.map(|fault| rdx_words::app_bridge::host_fault(fault.into()).to_owned());
                let ok = reason.is_none();
                if !self.finish_change(page, reason.clone(), ok) {
                    let said = reason.unwrap_or_else(|| Fault::Failed.sentence());
                    if !ok {
                        self.say(page, vec![said], false);
                    }
                }
                // Restart Hosting's stop went through: the start follows, with its own card.
                let mut jobs = match restart {
                    Some(start) if ok => self.act_one(page, start, "", ""),
                    _ => Vec::new(),
                };
                jobs.extend(self.read(Request::Status, true));
                jobs
            }
            (request, answer) => {
                self.busy = None;
                let (copy_text, lines, ok) = match answer {
                    Answer::Done(done) => {
                        let copy = (matches!(request, Request::AccessSnippet { .. }) && done.ok)
                            .then(|| Zeroizing::new(done.lines.join("\n")));
                        let lines = if copy.is_some() {
                            Vec::new()
                        } else {
                            self.done_words(&request, &done)
                        };
                        (copy, lines, done.ok)
                    }
                    Answer::Refused { sentence } => (None, vec![sentence], false),
                    _ => (None, vec![Fault::Failed.sentence()], false),
                };
                if let (Request::AccountSendCode { email }, true) = (&request, ok) {
                    self.sign_in = SignIn::CodeSent(email.clone());
                }
                let signed_in = matches!(request, Request::AccountSignIn { .. }) && ok;
                let signed_out = matches!(request, Request::AccountSignOut) && ok;
                if signed_in || signed_out {
                    self.sign_in = SignIn::Email;
                    self.clear_account_state();
                }
                let mut jobs = Vec::new();
                if let Some(text) = copy_text {
                    // The snippet is put on the clipboard and not kept on the page.
                    jobs.push(Job::Copy(text));
                    self.said = None;
                } else if !self.finish_change(page, lines.last().cloned(), ok) {
                    self.say(page, lines, ok);
                }
                // What the change did is read again from the host itself.
                jobs.extend(self.read(Request::Status, true));
                if matches!(
                    request,
                    Request::PairingForget { .. } | Request::PairingName { .. }
                ) {
                    jobs.extend(self.read(Request::Pairings, true));
                }
                // The list says who is still signed in.
                let revokes = matches!(
                    request,
                    Request::AccountRevoke { .. } | Request::AccountRevokeOthers
                );
                if revokes && self.account_devices.is_some() {
                    jobs.extend(self.ask_account_devices(true));
                }
                // Another account, or none, has another plan (and another account has its own links).
                if signed_in {
                    jobs.extend(self.read(Request::AccountPlan, true));
                    jobs.extend(self.read(Request::GuestLinks, true));
                } else if signed_out {
                    jobs.extend(self.read(Request::AccountPlan, true));
                }
                jobs
            }
        }
    }

    /// What a `Done` answer tells the person in the app's own words, never raw CLI output.
    /// `AccessSnippet` on success is copied to the clipboard and handled before this runs.
    fn done_words(&self, request: &Request, done: &rdx_control::app_bridge::Done) -> Vec<String> {
        let allow = |allowed: &[&'static str], fallback: &'static str| -> Vec<String> {
            let matched = done
                .lines
                .iter()
                .find_map(|line| allowed.iter().copied().find(|&ok| ok == line.trim()));
            vec![matched.unwrap_or(fallback).to_owned()]
        };
        match request {
            Request::AccountSendCode { .. } if done.ok => Vec::new(),
            Request::AccountSendCode { .. } => {
                use rdx_words::account::sign_in;
                allow(
                    &[
                        sign_in::NOTHING_TYPED,
                        sign_in::NOT_AN_EMAIL,
                        sign_in::NOT_SENT,
                        sign_in::JUST_SENT,
                        sign_in::TOO_MANY,
                        sign_in::UNREACHABLE,
                        sign_in::NO_SERVICE,
                    ],
                    sign_in::NOT_SENT,
                )
            }
            Request::AccountSignIn { .. } if done.ok => vec![words::SIGNED_IN.to_owned()],
            Request::AccountSignIn { .. } => {
                use rdx_words::account::sign_in;
                allow(
                    &[
                        sign_in::NOTHING_TYPED,
                        sign_in::NOT_A_CODE,
                        sign_in::WRONG_CODE,
                        sign_in::TOO_MANY,
                        sign_in::UNREACHABLE,
                        sign_in::NOT_SAVED,
                        sign_in::NO_SERVICE,
                    ],
                    words::SIGN_IN_FAILED,
                )
            }
            Request::AccountSignOut if done.ok => vec![words::SIGNED_OUT.to_owned()],
            Request::AccountSignOut => vec![words::SIGN_OUT_FAILED.to_owned()],
            Request::AccountRevoke { id } if done.ok => {
                let name = self.account_devices.as_deref().and_then(|devices| {
                    devices
                        .iter()
                        .find(|device| device.id == *id)
                        .map(|device| device.name.as_str())
                });
                vec![words::device_signed_out(name)]
            }
            Request::AccountRevoke { .. } => allow(
                &[
                    rdx_words::account::devices::UNREACHABLE,
                    rdx_words::account::devices::BAD_ID,
                ],
                words::DEVICE_SIGN_OUT_FAILED,
            ),
            Request::AccountRevokeOthers if done.ok => {
                vec![words::OTHER_DEVICES_SIGNED_OUT.to_owned()]
            }
            Request::AccountRevokeOthers => allow(
                &[rdx_words::account::devices::UNREACHABLE],
                words::OTHER_DEVICES_SIGN_OUT_FAILED,
            ),
            Request::PairingForget { id } => {
                let name = self.pairings.shown().and_then(|pairings| {
                    pairings
                        .pairings
                        .iter()
                        .find(|pairing| pairing.id == *id)
                        .map(|pairing| unhinted_label(pairing).unwrap_or(&pairing.label))
                });
                if done.ok {
                    vec![words::pairing_forgotten(name)]
                } else {
                    let known = done
                        .lines
                        .iter()
                        .any(|line| line.trim() == rdx_words::app_bridge::PAIRING_GONE);
                    vec![if known {
                        rdx_words::app_bridge::PAIRING_GONE.to_owned()
                    } else {
                        words::pairing_not_forgotten(name)
                    }]
                }
            }
            Request::PairingName { name, .. } if done.ok => vec![if name.is_some() {
                words::PAIRING_RENAMED
            } else {
                words::PAIRING_NAME_CLEARED
            }
            .to_owned()],
            Request::PairingName { .. } => allow(
                &[rdx_words::app_bridge::PAIRING_GONE],
                words::PAIRING_NOT_RENAMED,
            ),
            Request::ResetAttempts if done.ok => vec![words::ATTEMPTS_RESET.to_owned()],
            Request::ResetAttempts => vec![words::ATTEMPTS_NOT_RESET.to_owned()],
            Request::QualityReset { .. } if done.ok => vec![words::QUALITY_RESET_DONE.to_owned()],
            Request::QualityReset { .. } => vec![words::QUALITY_RESET_FAILED.to_owned()],
            Request::QualityResetAll if done.ok => {
                vec![words::RESET_ALL_QUALITY_DONE.to_owned()]
            }
            Request::QualityResetAll => vec![words::RESET_ALL_QUALITY_FAILED.to_owned()],
            Request::WebPassword { .. } if done.ok => vec![words::WEB_PASSWORD_SET.to_owned()],
            Request::WebPassword { .. } => {
                let is_length = done.lines.iter().any(|line| line.contains("8 to 256"));
                vec![if is_length {
                    words::WEB_PASSWORD_LENGTH
                } else {
                    words::WEB_PASSWORD_NOT_SET
                }
                .to_owned()]
            }
            Request::WebPasswordClear if done.ok => vec![words::WEB_PASSWORD_CLEARED.to_owned()],
            Request::WebPasswordClear => vec![words::WEB_PASSWORD_NOT_CLEARED.to_owned()],
            Request::WebPasswordResetAttempts if done.ok => {
                vec![words::WEB_PASSWORD_ATTEMPTS_RESET.to_owned()]
            }
            Request::WebPasswordResetAttempts => {
                vec![words::WEB_PASSWORD_ATTEMPTS_NOT_RESET.to_owned()]
            }
            Request::RemoteUpdate { check: true, .. } if done.ok => {
                let has = |needle: &str| done.lines.iter().any(|line| line.contains(needle));
                let sentence = if has("is out of date.") {
                    words::REMOTE_CHECK_AVAILABLE
                } else if has("cannot be compared")
                    || has("are not compared")
                    || has("published build could not be read")
                    || has("before remote updates")
                {
                    words::REMOTE_CHECK_UNCOMPARABLE
                } else {
                    words::REMOTE_CHECK_UP_TO_DATE
                };
                vec![sentence.to_owned()]
            }
            Request::RemoteUpdate { check: true, .. } => allow(
                &[rdx_words::app_bridge::REMOTE_IS_THIS_COMPUTER],
                words::REMOTE_CHECK_FAILED,
            ),
            Request::RemoteUpdate { check: false, .. } if done.ok => {
                vec![words::REMOTE_UPDATE_DONE.to_owned()]
            }
            Request::RemoteUpdate { check: false, .. } => allow(
                &[rdx_words::app_bridge::REMOTE_IS_THIS_COMPUTER],
                words::REMOTE_UPDATE_FAILED,
            ),
            Request::AllowFirewall if done.ok => Vec::new(),
            Request::AllowFirewall => allow(
                &[rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW],
                words::ALLOW_FIREWALL_FAILED,
            ),
            Request::InstallVirtualMic if done.ok => {
                if done
                    .lines
                    .iter()
                    .any(|line| line.trim() == rdx_words::mic::HOST_MIC_RESTART_NEEDED)
                {
                    vec![rdx_words::mic::HOST_MIC_RESTART_NEEDED.to_owned()]
                } else {
                    Vec::new()
                }
            }
            Request::UninstallVirtualMic if done.ok => {
                if done
                    .lines
                    .iter()
                    .any(|line| line.trim() == rdx_words::mic::HOST_MIC_UNINSTALL_RESTART_NEEDED)
                {
                    vec![rdx_words::mic::HOST_MIC_UNINSTALL_RESTART_NEEDED.to_owned()]
                } else {
                    Vec::new()
                }
            }
            Request::InstallVirtualMic => allow(
                &[
                    rdx_words::mic::HOST_MIC_INSTALL_DECLINED,
                    words::not_changed(words::NotChanged::Isolated),
                    rdx_words::mic::HOST_MIC_INSTALL_FAILED,
                ],
                rdx_words::mic::HOST_MIC_INSTALL_FAILED,
            ),
            Request::UninstallVirtualMic => allow(
                &[
                    rdx_words::mic::HOST_MIC_UNINSTALL_DECLINED,
                    words::not_changed(words::NotChanged::Isolated),
                    rdx_words::mic::HOST_MIC_UNINSTALL_FAILED,
                ],
                rdx_words::mic::HOST_MIC_UNINSTALL_FAILED,
            ),
            Request::AccessSnippet { .. } => vec![words::ACCESS_SNIPPET_FAILED.to_owned()],
            _ if done.ok => Vec::new(),
            _ => vec![Fault::Failed.sentence()],
        }
    }

    // What the pages show.

    pub fn blocks(&self, page: Page) -> Vec<Block> {
        let mut blocks = match page {
            Page::ThisPc => self.this_pc(),
            Page::GuestLinks => self.guest_links(),
            Page::Account => self.account(false),
            Page::Welcome => self.welcome(),
            Page::Devices | Page::Settings => Vec::new(),
        };
        // A hosting change stands under the cards that ask for it: on This PC under the
        // lead's button (or its armed block), on the Welcome above the step's buttons.
        let is_waiting = matches!(blocks.as_slice(), [Block::Loading(_)]);
        if let Some(card) = self
            .change_block()
            .filter(|_| !blocks.is_empty() && !is_waiting)
        {
            let at = match page {
                Page::ThisPc => blocks
                    .iter()
                    .position(|block| matches!(block, Block::Buttons(_) | Block::Armed(_)))
                    .map_or(blocks.len(), |lead| {
                        let next = lead + 1;
                        if matches!(blocks.get(next), Some(Block::Armed(_))) {
                            next + 1
                        } else {
                            next
                        }
                    }),
                Page::Welcome => blocks
                    .iter()
                    .rposition(|block| matches!(block, Block::Buttons(_)))
                    .unwrap_or(blocks.len()),
                _ => usize::MAX,
            };
            if at != usize::MAX {
                blocks.insert(at, card);
            }
        }
        if let Some((on, lines, ok)) = &self.said {
            if *on == page && !lines.is_empty() {
                let tone = if *ok { Tone::Secondary } else { Tone::Failure };
                blocks.insert(
                    0,
                    Block::Paragraph {
                        text: lines.join("\n"),
                        tone,
                    },
                );
            }
        }
        collapse_repeated_failure(&mut blocks);
        blocks
    }

    /// The card of the last hosting change: under way, or what came of it.
    fn change_block(&self) -> Option<Block> {
        let change = self.change.as_ref()?;
        let said = words::change_words(change.change);
        let (title, note) = match change.state {
            Progress::Working => (
                said.working,
                Some(words::change_note(change.change, crate::words::PLATFORM).to_owned()),
            ),
            Progress::Done => (said.done, change.reason.clone()),
            Progress::Failed => (said.failed, change.reason.clone()),
        };
        let mut controls = Vec::new();
        if change.state != Progress::Working {
            controls.push(Control::button(Act::DismissChange, words::DISMISS, true));
        }
        Some(Block::Progress {
            title: title.to_owned(),
            note,
            state: change.state,
            details: Vec::new(),
            expanded: false,
            controls,
        })
    }

    /// The status's failure, or that it is being read, as the page's only block. A failure
    /// that still has the last status lets the page draw that, and say so beside it.
    fn without_status(&self) -> Option<Vec<Block>> {
        match self.status_view() {
            Reading::Got(_) | Reading::Failed { stale: Some(_), .. } => None,
            Reading::Quiet => Some(Vec::new()),
            Reading::Waiting | Reading::Still => Some(self.waiting_blocks(Slot::Status, true)),
            Reading::Failed {
                sentence,
                stale: None,
            } => Some(failure_blocks(&sentence, false, None)),
        }
    }

    fn note_stale_status(&self, blocks: &mut Vec<Block>) {
        if let Read::Failed {
            sentence,
            stale: Some(_),
        } = &self.status
        {
            blocks.extend(failure_blocks(sentence, true, self.read_at[0]));
        }
    }

    fn this_pc(&self) -> Vec<Block> {
        self.this_pc_for(false)
    }

    fn this_pc_for(&self, is_welcome: bool) -> Vec<Block> {
        if let Some(blocks) = self.without_status() {
            return blocks;
        }
        let Some(status) = self.status.shown() else {
            return Vec::new();
        };
        let idle = self.controls_idle();
        let mut blocks = Vec::new();
        let running = match &status.host {
            HostState::Running(host) => Some(host),
            _ => None,
        };
        let mut lead = self.lead_blocks(status);
        if !is_welcome && self.restart_start().is_some() {
            if let Some(Block::Buttons(controls)) = lead.last_mut() {
                controls.insert(0, self.restart_control(idle));
            }
        }
        blocks.extend(lead);
        let setting = |title: &str,
                       note: &str,
                       saved: Option<bool>,
                       unreadable_on: bool,
                       act: fn(bool) -> Act| {
            let on = saved.unwrap_or(unreadable_on);
            Block::Card {
                title: title.to_owned(),
                spoken_title: None,
                // The app's own sentence; an unreadable file says so without raw CLI output.
                note: Some(match saved {
                    Some(_) => note.to_owned(),
                    None => words::SETTING_UNREADABLE.to_owned(),
                }),
                state: None,
                controls: vec![Control::Switch {
                    act: act(on),
                    on,
                    enabled: idle,
                }],
            }
        };
        // The switch cards follow one another, so a shell can draw them as one card.
        blocks.push(setting(
            words::LAN_HOSTING,
            words::LAN_HOSTING_NOTE,
            status.lan.saved,
            false,
            Act::Lan,
        ));
        if let Some(audio) = &status.audio {
            blocks.push(setting(
                words::SHARE_SOUND,
                words::SHARE_SOUND_NOTE,
                audio.saved,
                false,
                Act::Audio,
            ));
        }
        let mic_idle = idle && !matches!(status.host, HostState::Isolated);
        if let Some(virtual_mic) = status.virtual_mic.as_ref().filter(|_| status.can_host) {
            blocks.push(permissions::virtual_mic_card(
                virtual_mic,
                status.host_mic.as_ref(),
                &status.platform,
                idle,
                mic_idle,
                !is_welcome,
            ));
        } else if let Some(mic) = &status.host_mic {
            blocks.push(setting(
                rdx_words::mic::HOST_MIC_SETTING,
                rdx_words::mic::HOST_MIC_SETTING_NOTE,
                mic.saved,
                false,
                Act::Mic,
            ));
        }
        if let Some(media) = &status.media_inside_tailscale {
            // Unreadable media-inside-tailscale fails closed ON in the host (`MediaRoute::Unreadable`).
            blocks.push(setting(
                words::MEDIA_INSIDE_TAILSCALE,
                words::MEDIA_INSIDE_TAILSCALE_NOTE,
                media.saved,
                true,
                Act::MediaInside,
            ));
        }
        if let Some(p2p) = &status.guest_direct_p2p {
            blocks.push(setting(
                words::DIRECT_P2P,
                words::DIRECT_P2P_NOTE,
                p2p.saved,
                false,
                Act::GuestDirectP2p,
            ));
        }
        let startup = match status.sign_in_startup {
            SignInStartup::On => Some(true),
            SignInStartup::Off => Some(false),
            _ => None,
        };
        blocks.push(Block::Card {
            title: words::START_AT_SIGN_IN.to_owned(),
            spoken_title: None,
            note: Some(words::START_AT_SIGN_IN_NOTE.to_owned()),
            state: None,
            controls: vec![Control::Switch {
                act: Act::SignInStartup(startup.unwrap_or(false)),
                on: startup.unwrap_or(false),
                enabled: idle && startup.is_some() && status.can_host,
            }],
        });
        if status.platform == "windows" {
            let saved = status.elevated.as_ref().and_then(|state| state.saved);
            let running_now = running.and_then(|host| host.elevated);
            let on = saved.or(running_now).unwrap_or(false);
            blocks.push(Block::Card {
                title: words::ELEVATED.to_owned(),
                spoken_title: None,
                note: Some(words::ELEVATED_NOTE.to_owned()),
                state: None,
                controls: vec![Control::Switch {
                    act: Act::Elevated(on),
                    on,
                    enabled: idle && status.can_host,
                }],
            });
        }
        if let Some(firewall) = &status.firewall {
            blocks.push(self.firewall_card(firewall));
        }
        // Web Connect: its own group, with the switch that turns it off.
        if let Some(web) = &status.web {
            blocks.push(Block::Heading(words::SECTION_WEB_CONNECT.to_owned()));
            blocks.push(Block::Paragraph {
                text: words::WEB_CONNECT_BLURB.to_owned(),
                tone: Tone::Secondary,
            });
            blocks.push(setting(
                words::RDX_HOSTED,
                words::RDX_HOSTED_NOTE,
                web.saved,
                false,
                Act::Web,
            ));
            if status.account.email.is_none() {
                blocks.push(Block::Card {
                    title: words::NOT_SIGNED_IN.to_owned(),
                    spoken_title: None,
                    note: Some(words::WEB_CONNECT_NEEDS_ACCOUNT.to_owned()),
                    state: None,
                    controls: vec![Control::button(Act::GoToAccount, words::SIGN_IN, true)],
                });
            }
            if let Some(password) = &status.web_password {
                self.password_blocks(&mut blocks, password, idle);
            }
        }
        if status.platform == "macos" && status.can_host {
            // On This PC, Restart Hosting is already in the host banner above; keep it in the
            // permissions section only during Welcome onboarding.
            let perm_restart = if is_welcome {
                Some(self.restart_control(idle))
            } else {
                None
            };
            permission_blocks(&mut blocks, running, idle, perm_restart);
        }
        // Pairing a device.
        blocks.push(Block::Heading(words::SECTION_PAIRING.to_owned()));
        if status
            .firewall
            .as_ref()
            .is_some_and(|firewall| firewall.public_network)
        {
            blocks.push(self.public_network_pairing_card());
        }
        if let Some(code) = &self.code {
            blocks.push(Block::Code {
                code: code.code.clone(),
                note: format!(
                    "{} {}",
                    words::PAIRING_CODE_NOTE,
                    words::code_expires_in(code.expires_in_secs)
                ),
                invitation: code.invitation.clone().map(Zeroizing::new),
            });
        }
        let mut buttons = vec![Control::button(
            Act::ResetAttempts,
            words::RESET_ATTEMPTS,
            idle,
        )];
        if self.code.is_some() {
            buttons.push(Control::button(Act::HideCode, words::DONE, true));
        }
        buttons.push(Control::accent(
            Act::ShowCode,
            if self.code.is_some() {
                words::NEW_CODE
            } else {
                words::SHOW_PAIRING_CODE
            },
            idle && running.is_some(),
        ));
        blocks.push(Block::Buttons(buttons));
        // The saved pairings.
        blocks.push(Block::Heading(words::SECTION_SAVED_PAIRINGS.to_owned()));
        match self.pairings_view() {
            Reading::Got(pairings)
            | Reading::Failed {
                stale: Some(pairings),
                ..
            } => {
                if pairings.pairings.iter().all(|p| p.status == "forgotten") {
                    blocks.push(Block::Paragraph {
                        text: words::NO_PAIRINGS.to_owned(),
                        tone: Tone::Secondary,
                    });
                }
                // `rdx devices` still lists a forgotten pairing, but it is no longer one of
                // this computer's devices, and nothing can be done with it here.
                let listed = pairings.pairings.iter().filter(|p| p.status != "forgotten");
                for pairing in listed {
                    let relationship = if pairing.relationship == "joinable_host" {
                        words::PAIRED_HOST
                    } else {
                        words::PAIRED_VIEWER
                    };
                    let note = if pairing.status == "pending" {
                        format!("{relationship} · {}", words::PAIRING_PENDING)
                    } else {
                        relationship.to_owned()
                    };
                    // Every device's buttons say the same on screen: each is named by its
                    // device to a screen reader, which says the device as its card is said.
                    let device = unhinted_label(pairing).unwrap_or(&pairing.label);
                    let forget = if self.host_arming {
                        let target = HostArm::Forget(pairing.id.clone());
                        self.host_arm_button(target, words::FORGET_ARM, false)
                    } else {
                        Control::button(Act::Forget(pairing.id.clone()), words::FORGET, idle)
                    };
                    blocks.push(Block::Card {
                        title: pairing.label.clone(),
                        spoken_title: unhinted_label(pairing).map(str::to_owned),
                        note: Some(note),
                        state: None,
                        controls: vec![
                            Control::button(
                                Act::RenamePairing(pairing.id.clone()),
                                words::RENAME,
                                idle,
                            )
                            .spoken_as(words::rename_device(device)),
                            forget.spoken_as(words::forget_device(device)),
                        ],
                    });
                    if self.renaming.as_deref() == Some(pairing.id.as_str()) {
                        blocks.push(Block::Paragraph {
                            text: words::PAIRING_NAME_NOTE.to_owned(),
                            tone: Tone::Secondary,
                        });
                        blocks.push(Block::Field {
                            field: Field::PairingName,
                            label: words::RENAME.to_owned(),
                        });
                        blocks.push(Block::Buttons(vec![
                            Control::button(Act::CancelRename, rdx_words::app::CANCEL, true),
                            Control::accent(Act::SaveRename, words::DONE, idle),
                        ]));
                    }
                    // A paired host this computer joins: its rdx and the quality remembered
                    // for it, by its pairing id, never its address, which several pairings can
                    // share.
                    if pairing.relationship == "joinable_host" && pairing.status == "paired" {
                        let id = &pairing.id;
                        let (update, reset) = if self.host_arming {
                            (
                                self.host_arm_button(
                                    HostArm::UpdateHost(id.clone()),
                                    words::UPDATE_THAT_COMPUTER,
                                    false,
                                ),
                                self.host_arm_button(
                                    HostArm::ResetQuality(id.clone()),
                                    words::RESET_QUALITY_ARM,
                                    false,
                                ),
                            )
                        } else {
                            (
                                Control::button(
                                    Act::UpdateHost(id.clone()),
                                    words::UPDATE_THAT_COMPUTER,
                                    idle,
                                ),
                                Control::button(
                                    Act::ResetQuality(id.clone()),
                                    words::RESET_QUALITY,
                                    idle,
                                ),
                            )
                        };
                        blocks.push(Block::Buttons(vec![
                            Control::button(
                                Act::CheckHost(id.clone()),
                                words::CHECK_THAT_COMPUTER,
                                idle,
                            )
                            .spoken_as(words::check_rdx_of(device)),
                            update.spoken_as(words::update_rdx_on(device)),
                            reset.spoken_as(words::reset_quality_for(device)),
                        ]));
                    }
                }
                for line in &pairings.lines {
                    blocks.push(Block::Paragraph {
                        text: line.clone(),
                        tone: Tone::Secondary,
                    });
                }
            }
            Reading::Failed {
                sentence,
                stale: None,
            } => {
                blocks.extend(failure_blocks(&sentence, false, None));
            }
            Reading::Waiting | Reading::Still => {
                blocks.extend(self.waiting_blocks(Slot::Pairings, true));
            }
            Reading::Quiet => {}
        }
        if let Reading::Failed {
            sentence,
            stale: Some(_),
        } = self.pairings_view()
        {
            blocks.extend(failure_blocks(&sentence, true, self.read_at[1]));
        }
        // Tailscale access.
        blocks.push(Block::Heading(words::SECTION_TAILSCALE_ACCESS.to_owned()));
        for line in &status.tailscale.lines {
            blocks.push(Block::Paragraph {
                text: line.clone(),
                tone: Tone::Secondary,
            });
        }
        if let Some(health) = &self.tailscale_health {
            if health.running && health.causes.is_empty() && health.granted_peer_count == Some(0) {
                blocks.push(Block::Paragraph {
                    text: rdx_words::interface::TAILSCALE_GRANTS_MISSING.to_owned(),
                    tone: Tone::Secondary,
                });
            }
            if health.shields_up == Some(true)
                && !status
                    .tailscale
                    .lines
                    .iter()
                    .any(|line| line == rdx_words::TAILSCALE_SHIELDS_UP)
            {
                blocks.push(Block::Paragraph {
                    text: rdx_words::TAILSCALE_SHIELDS_UP.to_owned(),
                    tone: Tone::Secondary,
                });
            }
        }
        blocks.push(Block::Buttons(vec![
            Control::button(Act::CopyAccessSnippet, words::ACCESS_SNIPPET, idle),
            Control::button(
                Act::OpenTailscaleAcls,
                rdx_words::interface::OPEN_TAILSCALE_ACLS,
                true,
            ),
            Control::button(Act::ShowAccess, words::SHOW_ACCESS, idle),
        ]));
        blocks.extend(self.access_blocks(idle));
        blocks.push(Block::Buttons(vec![Control::button(
            Act::Refresh,
            words::REFRESH,
            true,
        )]));
        self.note_stale_status(&mut blocks);
        self.place_armed(&mut blocks);
        blocks
    }

    /// Who has access, once Show Who Has Access asked: the wait, why the ask failed, or the
    /// list in the app's words.
    fn access_blocks(&self, idle: bool) -> Vec<Block> {
        if matches!(self.access, Read::Unasked) {
            return Vec::new();
        }
        let mut blocks = vec![Block::Heading(words::WHO_HAS_ACCESS.to_owned())];
        let waiting = matches!(self.access, Read::Asking);
        match self.viewed(Slot::Access, waiting, &self.access) {
            Reading::Quiet => {}
            Reading::Waiting | Reading::Still => {
                blocks.extend(self.waiting_blocks(Slot::Access, true));
            }
            Reading::Got(list) => access_list_blocks(&mut blocks, list, idle),
            Reading::Failed { sentence, .. } => {
                blocks.push(Block::Paragraph {
                    text: format!("{}\n{sentence}", words::ACCESS_FAILED),
                    tone: Tone::Failure,
                });
                blocks.push(retry_access());
            }
        }
        blocks
    }

    /// The connection password: what `rdx host web` says of it and its buttons, and while
    /// it is being set, the two fields that take it.
    fn password_blocks(&self, blocks: &mut Vec<Block>, password: &WebPasswordState, idle: bool) {
        let mut controls = Vec::new();
        if !self.editing_password {
            if password.set {
                controls.push(Control::button(
                    Act::ResetPasswordTries,
                    words::RESET_PASSWORD_TRIES,
                    idle,
                ));
                controls.push(if self.host_arming {
                    self.host_arm_button(HostArm::RemovePassword, words::REMOVE_PASSWORD_ARM, false)
                } else {
                    Control::button(Act::ClearPassword, words::REMOVE_PASSWORD, idle)
                });
            }
            controls.push(Control::button(
                Act::EditPassword,
                if password.set {
                    words::CHANGE_PASSWORD
                } else {
                    words::SET_PASSWORD
                },
                idle,
            ));
        }
        blocks.push(Block::Card {
            title: words::CONNECTION_PASSWORD.to_owned(),
            spoken_title: None,
            note: Some(password.line.clone()),
            state: None,
            controls,
        });
        if self.editing_password {
            blocks.push(Block::Paragraph {
                text: words::CONNECTION_PASSWORD_NOTE.to_owned(),
                tone: Tone::Secondary,
            });
            blocks.push(Block::Field {
                field: Field::Password,
                label: words::PASSWORD_FIELD.to_owned(),
            });
            blocks.push(Block::Field {
                field: Field::PasswordAgain,
                label: words::PASSWORD_AGAIN_FIELD.to_owned(),
            });
            let set_label = if password.set {
                words::CHANGE_PASSWORD
            } else {
                words::SET_PASSWORD
            };
            let set = Control::accent(Act::SetPassword, set_label, idle);
            blocks.push(Block::Buttons(vec![
                Control::button(Act::CancelPassword, rdx_words::app::CANCEL, true),
                set,
            ]));
        }
    }

    fn firewall_card(&self, firewall: &FirewallState) -> Block {
        if firewall.in_place {
            return Block::Card {
                title: words::FIREWALL.to_owned(),
                spoken_title: None,
                note: Some(words::FIREWALL_IN_PLACE.to_owned()),
                state: None,
                controls: Vec::new(),
            };
        }
        if firewall.public_network {
            let mut controls = vec![Control::accent(
                Act::OpenNetworkSettings,
                rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS,
                true,
            )];
            if firewall.can_allow {
                controls.push(Control::button(
                    Act::AllowFirewall,
                    crate::words::ALLOW,
                    self.busy.is_none(),
                ));
            }
            return Block::Card {
                title: words::FIREWALL_PUBLIC_NETWORK_TITLE.to_owned(),
                spoken_title: None,
                note: Some(
                    firewall
                        .lines
                        .first()
                        .cloned()
                        .unwrap_or_else(|| rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned()),
                ),
                state: Some(CardState::marked(
                    words::FIREWALL_PUBLIC_NETWORK_STATE,
                    Mark::Warning,
                )),
                controls,
            };
        }
        Block::Card {
            title: words::FIREWALL.to_owned(),
            spoken_title: None,
            note: Some(
                firewall
                    .lines
                    .first()
                    .cloned()
                    .unwrap_or_else(|| words::FIREWALL_NOTE.to_owned()),
            ),
            state: None,
            controls: if firewall.can_allow {
                vec![Control::accent(
                    Act::AllowFirewall,
                    crate::words::ALLOW,
                    self.busy.is_none(),
                )]
            } else {
                Vec::new()
            },
        }
    }

    fn public_network_pairing_card(&self) -> Block {
        Block::Card {
            title: words::FIREWALL_PUBLIC_NETWORK_TITLE.to_owned(),
            spoken_title: None,
            note: Some(words::FIREWALL_PAIRING_PUBLIC_NOTE.to_owned()),
            state: Some(CardState::marked(
                words::FIREWALL_PUBLIC_NETWORK_STATE,
                Mark::Warning,
            )),
            controls: vec![Control::accent(
                Act::OpenNetworkSettings,
                rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS,
                true,
            )],
        }
    }

    fn guest_links(&self) -> Vec<Block> {
        if let Some(blocks) = self.without_status() {
            return blocks;
        }
        let Some(status) = self.status.shown() else {
            return Vec::new();
        };
        let mut blocks = vec![Block::Paragraph {
            text: words::GUEST_BLURB.to_owned(),
            tone: Tone::Secondary,
        }];
        let blocked = if !status.can_mint_guest_links {
            Some(rdx_words::app_bridge::NOT_ON_THIS_PLATFORM)
        } else if !self.is_signed_in() {
            Some(words::GUEST_NEEDS_ACCOUNT)
        } else if !self.is_hosting() {
            Some(words::GUEST_NEEDS_HOSTING)
        } else if self.lacks_screen_recording() {
            Some(words::GUEST_NEEDS_SCREEN_RECORDING)
        } else {
            None
        };
        let can_change = !self.has_link();
        blocks.push(Block::Heading(words::GUEST_TITLE.to_owned()));
        blocks.push(Block::Card {
            title: words::GUEST_DURATION.to_owned(),
            spoken_title: None,
            note: None,
            state: None,
            controls: vec![Control::Menu {
                act: Act::GuestDuration(self.duration),
                items: words::GUEST_DURATIONS
                    .iter()
                    .map(|seconds| words::guest_duration(*seconds))
                    .collect(),
                selected: self.duration,
                enabled: can_change,
            }],
        });
        let is_host_elevated = self.is_host_elevated();
        let input_on = self.guest_input && !is_host_elevated;
        blocks.push(Block::Card {
            title: words::GUEST_CONTROL.to_owned(),
            spoken_title: None,
            note: is_host_elevated.then(|| words::GUEST_CONTROL_ELEVATED_NOTE.to_owned()),
            state: None,
            controls: vec![Control::Switch {
                act: Act::GuestControl(input_on),
                on: input_on,
                enabled: can_change && !is_host_elevated,
            }],
        });
        blocks.push(Block::Card {
            title: words::GUEST_SOUND.to_owned(),
            spoken_title: None,
            note: None,
            state: None,
            controls: vec![Control::Switch {
                act: Act::GuestSound(self.guest_audio),
                on: self.guest_audio,
                enabled: can_change,
            }],
        });
        if self.supports_host_mic() {
            let mic_on = input_on && self.guest_mic;
            blocks.push(Block::Card {
                title: rdx_words::mic::GUEST_MIC_LABEL.to_owned(),
                spoken_title: None,
                note: (!input_on).then(|| rdx_words::mic::GUEST_MIC_NOTE.to_owned()),
                state: None,
                controls: vec![Control::Switch {
                    act: Act::GuestMic(mic_on),
                    on: mic_on,
                    enabled: can_change && input_on,
                }],
            });
        }
        if !matches!(self.link, LinkState::Stopping) {
            let _ = self.cue(Slot::Stopping, false);
        }
        match &self.link {
            LinkState::None | LinkState::Ended { .. } => {
                if let LinkState::Ended { ok, line } = &self.link {
                    blocks.push(Block::Paragraph {
                        text: line.clone().unwrap_or_else(|| words::LINK_ENDED.to_owned()),
                        tone: if *ok { Tone::Secondary } else { Tone::Failure },
                    });
                }
                // Why Create Link waits is said on the page, with the button that clears it:
                // signing in first, then the plan, then hosting.
                let signed_in = self.is_signed_in();
                let locked = signed_in && self.unlocks(PremiumFeature::GuestLinks) == Some(false);
                if !signed_in && status.can_mint_guest_links {
                    blocks.push(Block::Card {
                        title: words::NOT_SIGNED_IN.to_owned(),
                        spoken_title: None,
                        note: Some(words::GUEST_NEEDS_ACCOUNT.to_owned()),
                        state: None,
                        controls: vec![Control::accent(Act::GoToAccount, words::SIGN_IN, true)],
                    });
                } else if locked {
                    blocks.push(premium_card(words::GUEST_LINKS_LOCKED_HINT));
                } else if let Some(sentence) = blocked {
                    blocks.push(Block::Paragraph {
                        text: sentence.to_owned(),
                        tone: Tone::Secondary,
                    });
                }
                let mut create = Control::accent(
                    Act::CreateLink,
                    words::CREATE_LINK,
                    blocked.is_none() && !locked,
                );
                if let (Control::Button { hint, .. }, true) = (&mut create, locked) {
                    *hint = Some(words::GUEST_LINKS_LOCKED_HINT.to_owned());
                }
                blocks.push(Block::Buttons(vec![create]));
            }
            LinkState::Preparing(lines) => {
                blocks.push(Block::Paragraph {
                    text: std::iter::once(words::LINK_PREPARING.to_owned())
                        .chain(lines.iter().cloned())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    tone: Tone::Secondary,
                });
                blocks.push(Block::Buttons(vec![Control::button(
                    Act::TurnOffLink,
                    words::TURN_OFF_LINK,
                    true,
                )]));
            }
            LinkState::Live { url, lines } => {
                blocks.push(Block::Card {
                    title: words::LINK_LIVE.to_owned(),
                    spoken_title: None,
                    note: Some(words::GUEST_ADDRESS_NOTE.to_owned()),
                    state: None,
                    controls: Vec::new(),
                });
                blocks.push(Block::Secret(url.clone()));
                if let Some(line) = lines.last() {
                    blocks.push(Block::Paragraph {
                        text: line.clone(),
                        tone: Tone::Secondary,
                    });
                }
                blocks.push(Block::Buttons(vec![
                    Control::button(Act::TurnOffLink, words::TURN_OFF_LINK, true),
                    Control::accent(Act::CopyLink, words::COPY_LINK, true),
                ]));
            }
            LinkState::Stopping => {
                blocks.extend(self.waiting_blocks(Slot::Stopping, true));
            }
        }
        blocks.push(Block::Heading(words::YOUR_LINKS.to_owned()));
        match self.links_view() {
            Reading::Got(links)
            | Reading::Failed {
                stale: Some(links), ..
            } => {
                for link in &links.links {
                    blocks.push(Block::Card {
                        title: link.computer.clone(),
                        spoken_title: None,
                        note: Some(format!(
                            "{} · {} · {}",
                            link.access, link.made, link.expires
                        )),
                        state: Some(CardState::word(link.status.clone())),
                        controls: if link.is_live {
                            vec![Control::button(
                                Act::Revoke(link.id.clone()),
                                words::REVOKE,
                                self.busy.is_none(),
                            )]
                        } else {
                            Vec::new()
                        },
                    });
                }
                for line in &links.lines {
                    blocks.push(Block::Paragraph {
                        text: line.clone(),
                        tone: Tone::Secondary,
                    });
                }
            }
            Reading::Failed {
                sentence,
                stale: None,
            } => {
                blocks.extend(failure_blocks(&sentence, false, None));
            }
            Reading::Waiting | Reading::Still => {
                blocks.extend(self.waiting_blocks(Slot::Links, true))
            }
            Reading::Quiet => {}
        }
        if let Reading::Failed {
            sentence,
            stale: Some(_),
        } = self.links_view()
        {
            blocks.extend(failure_blocks(&sentence, true, self.read_at[2]));
        }
        self.note_stale_status(&mut blocks);
        blocks
    }

    /// The Account page, or the Welcome's account step (`is_step`), which leaves out the
    /// devices and the heading.
    fn account(&self, is_step: bool) -> Vec<Block> {
        if let Some(blocks) = self.without_status() {
            return blocks;
        }
        let Some(status) = self.status.shown() else {
            return Vec::new();
        };
        let idle = self.busy.is_none();
        let mut blocks = Vec::new();
        if !is_step {
            blocks.push(Block::Paragraph {
                text: words::ACCOUNT_BLURB.to_owned(),
                tone: Tone::Secondary,
            });
        }
        if let Some(email) = &status.account.email {
            blocks.push(Block::Card {
                title: words::signed_in_as(email),
                spoken_title: None,
                // `rdx auth status` names the email too; the title already says it.
                note: status
                    .account
                    .lines
                    .iter()
                    .find(|line| !line.contains(email.as_str()))
                    .cloned(),
                state: None,
                controls: vec![Control::button(Act::SignOut, words::SIGN_OUT, idle)],
            });
            if !is_step {
                self.account_device_blocks(&mut blocks, idle);
                self.plan_blocks(&mut blocks);
            }
            return blocks;
        }
        match &self.sign_in {
            SignIn::Email => {
                blocks.push(Block::Field {
                    field: Field::Email,
                    label: words::EMAIL.to_owned(),
                });
                let send_label = if self.busy == Some(Act::SendCode) {
                    rdx_words::interface::SENDING_CODE
                } else {
                    words::SEND_CODE
                };
                blocks.push(Block::Buttons(vec![Control::accent(
                    Act::SendCode,
                    send_label,
                    idle,
                )]));
            }
            SignIn::CodeSent(email) => {
                blocks.push(Block::Paragraph {
                    text: words::code_sent_to(email),
                    tone: Tone::Body,
                });
                blocks.push(Block::Field {
                    field: Field::Code,
                    label: words::SIGN_IN_CODE.to_owned(),
                });
                let resend_label = if self.busy == Some(Act::ResendCode) {
                    rdx_words::interface::SENDING_CODE
                } else {
                    rdx_words::interface::RESEND_CODE
                };
                let sign_in_label = if self.busy == Some(Act::SignIn) {
                    rdx_words::interface::SIGNING_IN
                } else {
                    words::SIGN_IN
                };
                blocks.push(Block::Buttons(vec![
                    Control::button(Act::OtherEmail, words::OTHER_EMAIL, idle),
                    Control::button(Act::ResendCode, resend_label, idle),
                    Control::accent(Act::SignIn, sign_in_label, idle),
                ]));
            }
        }
        self.note_stale_status(&mut blocks);
        blocks
    }

    /// The devices the account is signed in on, asked for by their button: each but this
    /// computer with its own Sign Out, and Sign Out All Others where there are others.
    fn account_device_blocks(&self, blocks: &mut Vec<Block>, idle: bool) {
        let mut buttons = vec![Control::button(
            Act::ShowAccountDevices,
            words::SIGNED_IN_DEVICES,
            !self.account_devices_asking,
        )];
        if let Some(devices) = &self.account_devices {
            blocks.push(Block::Heading(words::SIGNED_IN_DEVICES.to_owned()));
            for device in devices {
                let detail = words::account_device_detail(
                    &device.signed_in,
                    device.last_active.as_deref(),
                    device.ip.as_deref(),
                );
                blocks.push(Block::Card {
                    title: device.name.clone(),
                    spoken_title: None,
                    note: Some(detail),
                    state: device
                        .is_current
                        .then(|| CardState::word(words::SIGNED_IN_HERE)),
                    controls: if device.is_current {
                        Vec::new()
                    } else {
                        vec![Control::button(
                            Act::RevokeDevice(device.id.clone()),
                            words::SIGN_OUT,
                            idle,
                        )]
                    },
                });
            }
            if devices.iter().any(|device| !device.is_current) {
                buttons.push(Control::button(
                    Act::SignOutOthers,
                    words::SIGN_OUT_OTHERS,
                    idle,
                ));
            }
        }
        blocks.push(Block::Buttons(buttons));
    }

    /// The question an act is asked behind, with its accept button's title: the window asks
    /// it first and does the act only on that button.
    pub fn question(act: &Act) -> Option<(String, &'static str)> {
        let (title, body, accept) = match act {
            Act::SignOutOthers => (
                words::SIGN_OUT_OTHERS_TITLE,
                words::SIGN_OUT_OTHERS_BODY,
                words::SIGN_OUT,
            ),
            Act::UpdateHost(_) => (
                rdx_words::update::CONFIRM_TITLE,
                rdx_words::update::CONFIRM_BODY,
                words::UPDATE,
            ),
            Act::ResetAllQuality => (
                words::RESET_ALL_QUALITY_TITLE,
                words::RESET_ALL_QUALITY_BODY,
                words::RESET,
            ),
            _ => return None,
        };
        Some((format!("{title}\n\n{body}"), accept))
    }

    /// The plan, its guest link data and what it includes, under the signed-in account.
    fn plan_blocks(&self, blocks: &mut Vec<Block>) {
        blocks.push(Block::Heading(words::PLAN_TITLE.to_owned()));
        let (plan, stale_sentence) = match self.plan_view() {
            Reading::Got(plan) => (plan, None),
            Reading::Failed {
                sentence,
                stale: Some(plan),
            } => (plan, Some(sentence)),
            Reading::Failed {
                sentence,
                stale: None,
            } => {
                blocks.extend(failure_blocks(&sentence, false, None));
                return;
            }
            Reading::Waiting | Reading::Still => {
                blocks.extend(self.waiting_blocks(Slot::Plan, true));
                return;
            }
            Reading::Quiet => return,
        };
        blocks.push(Block::Card {
            title: tier_word(plan.tier).to_owned(),
            spoken_title: None,
            note: plan.lines.first().cloned(),
            state: None,
            controls: Vec::new(),
        });
        if let Some(usage) = &plan.usage {
            blocks.push(usage_meter(usage));
        }
        for access in &plan.features {
            let (title, hint) = match access.feature {
                PremiumFeature::AppStreaming => {
                    (words::FEATURE_APP_STREAMING, words::PREMIUM_ONLY_HINT)
                }
                PremiumFeature::GuestLinks => {
                    (words::FEATURE_GUEST_LINKS, words::GUEST_LINKS_LOCKED_HINT)
                }
            };
            blocks.push(Block::Feature {
                title: title.to_owned(),
                unlocked: access.unlocked,
                hint: hint.to_owned(),
            });
        }
        if plan.features.iter().any(|access| !access.unlocked) {
            blocks.push(Block::Paragraph {
                text: words::PREMIUM_ONLY_HINT.to_owned(),
                tone: Tone::Secondary,
            });
            blocks.push(Block::Buttons(vec![Control::accent(
                Act::SeePlans,
                words::SEE_PLANS,
                true,
            )]));
        }
        if let Some(sentence) = stale_sentence {
            blocks.extend(failure_blocks(&sentence, true, self.read_at[3]));
        }
    }

    pub fn step(&self) -> Step {
        self.step.unwrap_or(Step::Account)
    }

    fn welcome(&self) -> Vec<Block> {
        let step = self.step();
        let hero = |title: &str, body: &str| Block::Hero {
            title: title.to_owned(),
            body: body.to_owned(),
        };
        let mut blocks = Vec::new();
        match step {
            // A Mac asks this app whether it may look on the network: the step says what the
            // computer list found macOS answered, and nothing of the host.
            Step::Network if matches!(crate::words::PLATFORM, words::Platform::Mac) => {
                blocks.push(hero(
                    words::STEP_NETWORK_TITLE,
                    words::network_note(crate::words::PLATFORM),
                ));
                blocks.push(self.network.card());
            }
            Step::Network => {
                // Windows asks nothing to look on the network; what keeps others from reaching
                // this PC is its firewall. Linux asks nothing at all.
                blocks.push(hero(
                    words::STEP_NETWORK_TITLE,
                    words::network_note(crate::words::PLATFORM),
                ));
                match self.status.shown().and_then(|s| s.firewall.as_ref()) {
                    Some(firewall) => {
                        blocks.push(self.firewall_card(firewall));
                        self.note_stale_status(&mut blocks);
                    }
                    None if self.status.shown().is_some() => self.note_stale_status(&mut blocks),
                    None => blocks.extend(self.without_status().unwrap_or_default()),
                }
            }
            Step::Tailscale => {
                blocks.push(hero(
                    words::STEP_TAILSCALE_TITLE,
                    words::STEP_TAILSCALE_BODY,
                ));
                match self.status.shown() {
                    Some(status) => {
                        let idle = self.busy.is_none();
                        let health = self.tailscale_health.as_ref();
                        let found = health.map_or(status.tailscale.found, |h| h.found);
                        let running = health.map_or(status.tailscale.running, |h| h.running);
                        let ready = found && running;
                        let causes = health.map(|h| h.causes.as_slice()).unwrap_or(&[]);
                        let shields_up = health.and_then(|h| h.shields_up) == Some(true);
                        if !ready {
                            let title = causes
                                .first()
                                .map(|cause| cause.sentence().to_owned())
                                .or_else(|| status.tailscale.lines.first().cloned())
                                .unwrap_or_default();
                            let note = (causes.len() > 1).then(|| {
                                causes[1..]
                                    .iter()
                                    .map(|cause| cause.sentence())
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            });
                            let mut controls = vec![
                                Control::button(Act::Refresh, words::CHECK_AGAIN, true),
                                Control::accent(Act::GetTailscale, words::GET_TAILSCALE, true),
                            ];
                            if causes.contains(&TailscaleCause::WaitingForApproval) {
                                controls.push(Control::button(
                                    Act::OpenTailscaleAcls,
                                    rdx_words::interface::OPEN_TAILSCALE_ACLS,
                                    true,
                                ));
                            }
                            blocks.push(Block::Card {
                                title,
                                spoken_title: None,
                                note,
                                state: None,
                                controls,
                            });
                        } else if !causes.is_empty() || shields_up {
                            let mut issues: Vec<&str> =
                                causes.iter().map(|cause| cause.sentence()).collect();
                            if shields_up {
                                issues.push(rdx_words::TAILSCALE_SHIELDS_UP);
                            }
                            let title = issues
                                .first()
                                .copied()
                                .unwrap_or(words::STEP_TAILSCALE_READY)
                                .to_owned();
                            let note = (issues.len() > 1).then(|| issues[1..].join(" "));
                            let mut controls =
                                vec![Control::button(Act::Refresh, words::CHECK_AGAIN, true)];
                            if causes.iter().any(|cause| {
                                matches!(
                                    cause,
                                    TailscaleCause::Tagged | TailscaleCause::WaitingForApproval
                                )
                            }) {
                                controls.push(Control::button(
                                    Act::OpenTailscaleAcls,
                                    rdx_words::interface::OPEN_TAILSCALE_ACLS,
                                    true,
                                ));
                            }
                            blocks.push(Block::Card {
                                title,
                                spoken_title: None,
                                note,
                                state: Some(CardState::marked("Action needed", Mark::Warning)),
                                controls,
                            });
                        } else if health.and_then(|h| h.granted_peer_count) == Some(0) {
                            blocks.push(Block::Card {
                                title: "Add the RDX access grant".to_owned(),
                                spoken_title: None,
                                note: Some(
                                    rdx_words::interface::TAILSCALE_GRANTS_MISSING.to_owned(),
                                ),
                                state: Some(CardState::marked("Grant needed", Mark::Warning)),
                                controls: vec![
                                    Control::accent(
                                        Act::CopyAccessSnippet,
                                        rdx_words::interface::COPY_JSON_GRANT,
                                        idle,
                                    ),
                                    Control::button(
                                        Act::OpenTailscaleAcls,
                                        rdx_words::interface::OPEN_TAILSCALE_ACLS,
                                        true,
                                    ),
                                ],
                            });
                            blocks.push(Block::Card {
                                title: "Waiting for grant confirmation".to_owned(),
                                spoken_title: None,
                                note: Some(
                                    "After saving the grant in Tailscale Access Controls, RDX checks automatically.".to_owned(),
                                ),
                                state: Some(CardState::marked("Checking", Mark::Progress)),
                                controls: vec![Control::button(
                                    Act::Refresh,
                                    words::CHECK_AGAIN,
                                    true,
                                )],
                            });
                        } else {
                            let granted = health.and_then(|h| h.granted_peer_count);
                            let note = granted.filter(|count| *count > 0).map(|count| {
                                if count == 1 {
                                    "1 device is granted RDX access.".to_owned()
                                } else {
                                    format!("{count} devices are granted RDX access.")
                                }
                            });
                            let state = granted
                                .filter(|count| *count > 0)
                                .map(|_| CardState::marked("Ready", Mark::Ok));
                            blocks.push(Block::Card {
                                title: words::STEP_TAILSCALE_READY.to_owned(),
                                spoken_title: None,
                                note,
                                state,
                                controls: Vec::new(),
                            });
                        }
                        self.note_stale_status(&mut blocks);
                    }
                    None => blocks.extend(self.without_status().unwrap_or_default()),
                }
            }
            Step::Host => {
                blocks.push(hero(words::STEP_HOST_TITLE, words::STEP_HOST_BODY_PLAIN));
                // The hosting card and the sign-in switch, as This PC shows them, and on a Mac
                // its permission section as it stands there.
                let this_pc = self.this_pc_for(true);
                blocks.extend(
                    this_pc
                        .iter()
                        .take_while(|block| !matches!(block, Block::Heading(_)))
                        .cloned(),
                );
                blocks.extend_from_slice(permissions::permission_section(&this_pc));
            }
            Step::Account => {
                blocks.push(hero(words::STEP_ACCOUNT_TITLE, words::STEP_ACCOUNT_BODY));
                blocks.extend(self.account(true));
                // The gains are what signing in adds, so they wait until the host says nobody is.
                if matches!(
                    self.status_view(),
                    Reading::Got(status) if status.account.email.is_none()
                ) {
                    account_gains(&mut blocks);
                }
            }
            Step::Done => {
                blocks.push(hero(words::STEP_DONE_TITLE, words::STEP_DONE_BODY));
                blocks.push(Block::Buttons(vec![
                    Control::button(Act::WelcomeBack, words::BACK, true),
                    Control::accent(Act::WelcomeDone, words::DONE, true),
                ]));
                return blocks;
            }
        }
        // As the macOS app: a step left undone can be put off, and one that is done goes on.
        let next = match step {
            Step::Host if !self.is_hosting() => {
                Control::button(Act::WelcomeNext, words::NEXT, true)
            }
            Step::Account if !self.is_signed_in() => {
                Control::button(Act::WelcomeNext, words::NEXT, true)
            }
            _ => Control::accent(Act::WelcomeNext, words::CONTINUE_LABEL, true),
        };
        let mut buttons = Vec::new();
        if step != Step::Account {
            buttons.push(Control::button(Act::WelcomeBack, words::BACK, true));
        }
        buttons.push(next);
        blocks.push(Block::Buttons(buttons));
        blocks
    }
}

/// The small words over the lead of the inverted block ("This PC \u{b7} hosting").
pub fn host_label(platform: words::Platform, is_live: bool) -> String {
    format!(
        "{} \u{b7} {}",
        words::this_computer(platform),
        if is_live {
            words::HOSTING.to_lowercase()
        } else {
            words::NOT_HOSTING.to_lowercase()
        }
    )
}

/// The Computers page's inverted block ([`Hub::host_block`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostBlock {
    /// The live mark beside the label, while the host runs and is not stopping; the idle
    /// mark otherwise.
    pub is_live: bool,
    /// The small words over the lead ("This PC \u{b7} hosting").
    pub label: String,
    pub lead: String,
    pub note: &'static str,
    /// Start Hosting or Stop Hosting: the block's one action, in the accent. In a hub made
    /// [`Hub::with_host_arming`], Stop Hosting's first press ([`Act::ArmHost`]).
    pub control: Control,
}

/// The lead of This PC and the note under it. A host that names no device in a session says
/// nothing of whether one is in, so the lead then never claims one.
fn host_lead(host: &HostState) -> (String, &'static str) {
    let platform = crate::words::PLATFORM;
    let running = match host {
        HostState::NotRunning => {
            return (words::host_lead_not_hosting(platform), words::HOSTING_BLURB)
        }
        HostState::Unreadable => return (words::HOST_UNREADABLE.to_owned(), words::HOSTING_BLURB),
        HostState::Isolated => return (words::HOST_ISOLATED.to_owned(), words::HOSTING_BLURB),
        HostState::Running(running) => running,
    };
    let note = match running.start {
        HostStart::Foreground => words::IN_A_TERMINAL,
        _ => words::IN_THE_BACKGROUND,
    };
    let lead = match (&running.start, &running.viewer) {
        (HostStart::Stopping, _) => words::STOPPING.to_owned(),
        (_, None) if running.vacant => words::host_lead_ready(platform),
        // The host's own sentence, as a headline: Grid's end without a full stop.
        (_, None) => running.occupancy.trim_end_matches('.').to_owned(),
        (_, Some(viewer)) => match viewer.name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => words::host_lead_viewing(name, platform),
            None => words::host_lead_viewing(
                match viewer.route {
                    ViewerRoute::Tailscale => words::VIEWER_OVER_TAILSCALE,
                    ViewerRoute::Lan => words::VIEWER_ON_THIS_NETWORK,
                },
                platform,
            ),
        },
    };
    (lead, note)
}

/// The Mac's permissions: Screen Recording and Accessibility as the running host reports
/// them, with Allow beside one it lacks (the host's own permission window, where macOS asks),
/// and whose permissions they are. Before a host runs, nothing is said of either, only that
/// hosting shows them (`HostPage.swift`, `permissionsSection`). `restart` is Restart Hosting's
/// control ([`Hub::restart_control`]).
fn permission_blocks(
    blocks: &mut Vec<Block>,
    running: Option<&RunningHost>,
    idle: bool,
    restart: Option<Control>,
) {
    let lacks_one = running
        .and_then(|host| host.permissions)
        .is_some_and(|known| {
            known.screen_recording == Grant::NotGranted || known.accessibility == Grant::NotGranted
        });
    let may_restart = lacks_one && running.is_some_and(|host| host.start == HostStart::Background);
    let permissions = running.and_then(|host| host.permissions);
    blocks.push(Block::Heading(words::SECTION_PERMISSIONS.to_owned()));
    let accessibility = rdx_control::running_control_pane().name();
    let rows = [
        (
            words::SCREEN_RECORDING,
            words::SCREEN_RECORDING_NOTE,
            permissions.map(|known| known.screen_recording),
            PrivacyPane::ScreenRecording,
        ),
        (
            accessibility,
            words::ACCESSIBILITY_NOTE,
            permissions.map(|known| known.accessibility),
            PrivacyPane::Accessibility,
        ),
    ];
    for (title, note, grant, pane) in rows {
        blocks.push(permissions::permission_card(title, note, grant, pane, idle));
    }
    blocks.push(Block::Paragraph {
        text: match permissions {
            Some(_) => words::PERMISSIONS_BELONG_TO_HOST,
            None => words::PERMISSIONS_NEED_HOST,
        }
        .to_owned(),
        tone: Tone::Secondary,
    });
    if may_restart {
        blocks.push(Block::Paragraph {
            text: words::RESTART_HOSTING_NOTE.to_owned(),
            tone: Tone::Secondary,
        });
        if let Some(restart) = restart {
            blocks.push(Block::Buttons(vec![restart]));
        }
    }
}

/// A card that says a feature needs a plan, why, and opens the pricing page.
fn premium_card(hint: &str) -> Block {
    Block::Card {
        title: words::PREMIUM_ONLY.to_owned(),
        spoken_title: None,
        note: Some(hint.to_owned()),
        state: None,
        controls: vec![Control::accent(Act::SeePlans, words::SEE_PLANS, true)],
    }
}

/// What an account adds, under the Welcome's sign-in fields: a heading, one card a gain, and
/// what works without one.
fn account_gains(blocks: &mut Vec<Block>) {
    blocks.push(Block::Heading(words::ACCOUNT_GAINS_TITLE.to_owned()));
    for (title, line) in words::ACCOUNT_GAINS {
        blocks.push(Block::Card {
            title: title.to_owned(),
            spoken_title: None,
            note: Some(line.to_owned()),
            state: None,
            controls: Vec::new(),
        });
    }
    blocks.push(Block::Paragraph {
        text: words::ACCOUNT_GAINS_FREE.to_owned(),
        tone: Tone::Secondary,
    });
}

fn device_snippet_target(name: &str) -> String {
    if let Some((prefix, rest)) = name.split_once(" (") {
        let is_label = !prefix.is_empty()
            && prefix.len() <= 63
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if is_label && rest.ends_with(')') {
            return prefix.to_owned();
        }
    }
    name.to_owned()
}

fn access_row(device: &rdx_control::app_bridge::AccessDevice, idle: bool) -> ListRow {
    let mut notes = Vec::new();
    if device.grant == AccessGrant::NotUnderstood {
        notes.push(words::ACCESS_NOT_UNDERSTOOD.to_owned());
    }
    notes.extend(device.refused_secs_ago.map(words::access_refused));
    let state = match device.grant {
        AccessGrant::Granted => words::GRANTED,
        AccessGrant::NotGranted | AccessGrant::NotUnderstood => words::NOT_GRANTED,
        AccessGrant::Unknown => words::GRANT_UNKNOWN,
    };
    let title = device
        .name
        .clone()
        .unwrap_or_else(|| words::UNNAMED_DEVICE.to_owned());
    let note = (!notes.is_empty()).then(|| notes.join(" · "));
    let spoken = [Some(title.as_str()), Some(state), note.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");
    let controls = device
        .name
        .as_deref()
        .map(|name| {
            vec![Control::button(
                Act::CopyDeviceAccessSnippet(device_snippet_target(name)),
                "Copy Device Grant",
                idle,
            )
            .spoken_as(format!("Copy Device Grant for {title}"))]
        })
        .unwrap_or_default();
    ListRow {
        title,
        note,
        state: Some(CardState::word(state)),
        spoken,
        controls,
    }
}

fn retry_access() -> Block {
    Block::Buttons(vec![Control::button(Act::ShowAccess, words::RETRY, true)])
}

/// The access list in the app's words: what the rule comes to, the allowed devices, then the
/// rest, each group in the bridge's order, and what is said where nothing is allowed. Where
/// Tailscale was not read, why, and nothing of who is allowed.
fn access_list_blocks(blocks: &mut Vec<Block>, list: &AccessList, idle: bool) {
    let rule = words::AccessRule::from(list.rule);
    blocks.push(Block::Paragraph {
        text: words::access_rule_lead(rule).to_owned(),
        tone: Tone::Body,
    });
    let is_granted =
        |device: &&rdx_control::app_bridge::AccessDevice| device.grant == AccessGrant::Granted;
    let granted = list.devices.iter().filter(is_granted);
    let others = list.devices.iter().filter(|device| !is_granted(device));
    let rows: Vec<ListRow> = granted
        .chain(others)
        .map(|device| access_row(device, idle))
        .collect();
    if !rows.is_empty() {
        blocks.push(Block::List {
            name: words::WHO_HAS_ACCESS.to_owned(),
            rows,
        });
    }
    // Only a device known not to hold the grant counts as not allowed: one whose grant is not
    // known may hold it.
    let is_known_not_allowed = |device: &rdx_control::app_bridge::AccessDevice| {
        matches!(
            device.grant,
            AccessGrant::NotGranted | AccessGrant::NotUnderstood
        )
    };
    let empty = if list.devices.is_empty() {
        Some(words::access_no_devices(rule))
    } else if list.devices.iter().all(is_known_not_allowed) {
        Some(words::access_none_allowed(rule))
    } else {
        None
    };
    match list.unread {
        None => blocks.extend(empty.map(|text| Block::Paragraph {
            text: text.to_owned(),
            tone: Tone::Secondary,
        })),
        Some(unread) => {
            blocks.push(Block::Paragraph {
                text: words::access_unread(unread.into()).to_owned(),
                tone: Tone::Failure,
            });
            blocks.push(retry_access());
        }
    }
    if list.refused_unreadable {
        blocks.push(Block::Paragraph {
            text: words::ACCESS_REFUSED_UNREADABLE.to_owned(),
            tone: Tone::Secondary,
        });
    }
}

/// Whether the act asks the `rdx` to change something, so that one waits for the last.
/// The plan's name in the app's words.
fn tier_word(tier: PlanTier) -> &'static str {
    match tier {
        PlanTier::Free => words::PLAN_FREE,
        PlanTier::Standard => words::PLAN_STANDARD,
        PlanTier::Unlimited => words::PLAN_UNLIMITED,
        PlanTier::Unknown => words::PLAN_UNKNOWN,
    }
}

/// The period's guest link data, against its cap where there is one.
fn usage_meter(usage: &GuestUsage) -> Block {
    let per_mille = usage.cap_bytes.filter(|cap| *cap > 0).map(|cap| {
        let share = u128::from(usage.used_bytes) * 1000 / u128::from(cap);
        share.min(1000) as u16
    });
    Block::Meter {
        title: words::GUEST_USAGE_TITLE.to_owned(),
        amount: words::guest_usage(usage.used_bytes, usage.cap_bytes, usage.fair_use),
        per_mille,
        note: Some(format!(
            "{} · {}",
            words::usage_resets(usage.period_ends_at),
            words::passes_left(usage.passes)
        )),
    }
}

fn changes_something(act: &Act) -> bool {
    !matches!(
        act,
        Act::Refresh
            | Act::GuestDuration(_)
            | Act::GuestControl(_)
            | Act::GuestSound(_)
            | Act::GuestMic(_)
            | Act::CopyLink
            | Act::TurnOffLink
            | Act::OtherEmail
            | Act::EditPassword
            | Act::CancelPassword
            | Act::RenamePairing(_)
            | Act::CancelRename
            | Act::GetTailscale
            | Act::OpenTailscaleAcls
            | Act::OpenPrivacy(_)
            | Act::OpenNetworkSettings
            | Act::SeePlans
            | Act::GoToAccount
            | Act::GoToThisPc
            | Act::WelcomeNext
            | Act::WelcomeBack
            | Act::WelcomeDone
            | Act::DismissChange
            | Act::ShowAccess
            | Act::ShowAccountDevices
            | Act::HideCode
            | Act::ArmRestart
            | Act::CancelRestart
            | Act::ArmTurnOff
            | Act::ArmRevoke(_)
            | Act::CancelGuestArm
            | Act::ArmHost(_)
            | Act::CancelHostArm
            | Act::ArmResetAll
            | Act::CancelResetAll
            // Turning a link off never waits for another change, as Turn Off Link does not.
            | Act::ConfirmTurnOff
    )
}

mod guest;
mod host_arm;
mod permissions;
mod reset_all;
mod restart;
use restart::hosting_result;

#[cfg(test)]
mod tests;
