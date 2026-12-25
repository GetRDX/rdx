//! The Mac's permissions as the hub shows them: Screen Recording and Accessibility as the
//! running host reports them, Local Network as macOS answered this app, and the offer of RDX
//! Host's own permission window after Start Hosting.
//!
//! A permission's state is the state of the world, drawn as a status mark and its word, and
//! beside it the one thing the person can do about it. Nothing is said of a permission the
//! host has not reported.
//!
//! **The offer.** A host started in the background keeps its permission window hidden, and
//! without it macOS never asks and System Settings lists no RDX Host. So, as the Mac app does
//! after its Start Hosting (`ShellModel.offerPermissionSetup`):
//!
//! - **What arms it:** Start Hosting pressed ([`Act::StartHosting`] through [`Hub::act`]), as
//!   its ask is sent. Any other hosting change sent through [`Hub::act`] (Stop Hosting, Restart
//!   Hosting, sign-in startup, Allow) takes it away; Restart Hosting's own start, which the hub
//!   sends itself, never arms it.
//! - **What it waits for:** first the start's own answer: one that went through moves it on,
//!   any other (a fault, a refusal, a failed ask) takes it away. The status round at that
//!   answer is kept. Then a status that lands with no change under way decides:
//!   - the first full status read asked after that answer (one whose answer a window tagged
//!     with a later round, [`Outcome::StatusRound`]) decides for good, as the Mac app decides
//!     once on the status right after its start: a host running goes on as below, and no host
//!     running, one stopping, or a status that is not a Mac's takes the offer away with no ask.
//!     So a host that died and is started later outside the app (Terminal, the TUI, a remote
//!     update) is never sent its window unbidden;
//!   - before that, a quick or watched status, or a full one that carries no round (which may
//!     have been asked before the answer), decides only by showing a host running or by not
//!     being a Mac's (which takes the offer away); one that shows no host running yet, or one
//!     stopping, leaves it waiting. A tagged full read asked before the answer never lands
//!     after it: the answer asks a read of its own, and an older round is dropped.
//! - **What it does:** once, where that running host reports Screen Recording or
//!   Accessibility not allowed, the hub asks the host for its permission window exactly as
//!   Allow does ([`HostAction::PermissionSetup`]), and waits for its answer as Allow does.
//!   Otherwise nothing. Either way the offer is gone.

use super::*;

/// A list of System Settings > Privacy & Security, which [`Act::OpenPrivacy`] opens. Opening
/// one changes nothing there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrivacyPane {
    ScreenRecording,
    Accessibility,
    LocalNetwork,
}

impl PrivacyPane {
    pub(super) fn url(self) -> &'static str {
        match self {
            PrivacyPane::ScreenRecording => words::SCREEN_RECORDING_SETTINGS_URL,
            PrivacyPane::Accessibility => words::ACCESSIBILITY_SETTINGS_URL,
            PrivacyPane::LocalNetwork => rdx_words::LOCAL_NETWORK_SETTINGS_URL,
        }
    }

    fn label(self) -> &'static str {
        match self {
            PrivacyPane::ScreenRecording => words::OPEN_SCREEN_RECORDING_SETTINGS,
            // By the name this Mac gives the pane, as the card's title has it.
            PrivacyPane::Accessibility => {
                words::open_control_settings(rdx_control::running_control_pane())
            }
            PrivacyPane::LocalNetwork => rdx_words::OPEN_LOCAL_NETWORK_SETTINGS,
        }
    }

    /// The button that opens this pane: never held up, since it changes nothing.
    fn button(self) -> Control {
        Control::button(Act::OpenPrivacy(self), self.label(), true)
    }
}

/// A permission as the running host reported it, as a mark and its word.
fn grant_state(grant: Grant) -> CardState {
    match grant {
        Grant::Granted => CardState::marked(words::GRANTED, Mark::Ok),
        Grant::NotGranted => CardState::marked(words::NOT_GRANTED, Mark::Warning),
        Grant::Unknown => CardState::marked(words::GRANT_UNKNOWN, Mark::Idle),
    }
}

/// One card of This Mac's permission section. A permission not allowed offers Allow, the
/// host's own permission window where macOS asks (waiting while another change is under way);
/// one the host does not know offers `pane` in System Settings; one not reported, nothing.
pub(super) fn permission_card(
    title: &str,
    note: &str,
    grant: Option<Grant>,
    pane: PrivacyPane,
    idle: bool,
) -> Block {
    let controls = match grant {
        Some(Grant::NotGranted) => vec![Control::button(
            Act::PermissionSetup,
            words::ALLOW_IN_HOST,
            idle,
        )],
        Some(Grant::Unknown) => vec![pane.button()],
        Some(Grant::Granted) | None => Vec::new(),
    };
    Block::Card {
        title: title.to_owned(),
        spoken_title: None,
        note: Some(note.to_owned()),
        state: grant.map(grant_state),
        controls,
    }
}

/// The unified Remote microphone card for This Mac / This PC and Welcome's Host step.
///
/// Reflects the live read-only driver probe (`VirtualMicStatus`) alongside the saved host
/// setting (`host_mic`) in one row right next to Share sound:
/// - When setup is needed (`NotInstalled`, `Outdated`, `NotVerified`, `RestartRequired`, or
///   `Unsupported`), shows the real driver state and one-click setup button without a misleading
///   ON switch.
/// - When `Ready` (or `ThirdPartyAvailable`), shows the live state, the setting switch, and on
///   This Mac / This PC (`allow_remove: true`) the matching `Remove` / `Install` action beside it.
pub(super) fn virtual_mic_card(
    mic: &VirtualMicStatus,
    host_mic: Option<&rdx_control::app_bridge::SettingState>,
    platform: &str,
    idle: bool,
    mic_idle: bool,
    allow_remove: bool,
) -> Block {
    use rdx_control::app_bridge::VirtualMicDoctorState as State;
    use rdx_words::mic as mic_words;

    let switch_control = host_mic.map(|setting| {
        let on = setting.saved.unwrap_or(false);
        Control::Switch {
            act: Act::Mic(on),
            on,
            enabled: idle,
        }
    });
    let setting_note = |fallback: &'static str| match host_mic {
        Some(setting) if setting.saved.is_none() => words::SETTING_UNREADABLE,
        _ => fallback,
    };

    let (note, state, mut controls) = if platform == "linux" {
        match mic.state {
            State::Ready => (
                setting_note(mic_words::HOST_MIC_LINUX_READY_NOTE),
                CardState::marked(mic_words::HOST_MIC_READY, Mark::Ok),
                Vec::new(),
            ),
            State::NotInstalled => (
                mic_words::HOST_MIC_LINUX_UNAVAILABLE_NOTE,
                CardState::marked(mic_words::HOST_MIC_NOT_INSTALLED, Mark::Idle),
                Vec::new(),
            ),
            State::Unsupported => (
                mic_words::doctor::DoctorState::Unsupported.summary(),
                CardState::marked(mic_words::HOST_MIC_UNSUPPORTED_STATE, Mark::Idle),
                Vec::new(),
            ),
            State::RestartRequired => (
                mic_words::HOST_MIC_RESTART_NEEDED,
                CardState::marked(mic_words::HOST_MIC_RESTART_STATE, Mark::Warning),
                Vec::new(),
            ),
            State::Outdated => (
                mic_words::doctor::DoctorState::Outdated.summary(),
                CardState::marked(mic_words::HOST_MIC_OUTDATED, Mark::Warning),
                Vec::new(),
            ),
            State::NotVerified => (
                mic_words::doctor::DoctorState::NotVerified.summary(),
                CardState::marked(mic_words::HOST_MIC_NOT_VERIFIED, Mark::Warning),
                Vec::new(),
            ),
            State::ThirdPartyAvailable => (
                setting_note(mic_words::doctor::DoctorState::ThirdPartyAvailable.summary()),
                CardState::marked(mic_words::HOST_MIC_THIRD_PARTY_STATE, Mark::Idle),
                Vec::new(),
            ),
        }
    } else {
        match mic.state {
            State::NotInstalled => (
                mic_words::HOST_MIC_DRIVER_NOTE,
                CardState::marked(mic_words::HOST_MIC_NOT_INSTALLED, Mark::Warning),
                vec![Control::button(
                    Act::InstallVirtualMic,
                    mic_words::HOST_MIC_INSTALL_ACTION,
                    mic_idle,
                )],
            ),
            State::Outdated => (
                mic_words::doctor::DoctorState::Outdated.summary(),
                CardState::marked(mic_words::HOST_MIC_OUTDATED, Mark::Warning),
                vec![Control::button(
                    Act::InstallVirtualMic,
                    mic_words::HOST_MIC_UPDATE_BUTTON,
                    mic_idle,
                )],
            ),
            State::NotVerified => (
                mic_words::doctor::DoctorState::NotVerified.summary(),
                CardState::marked(mic_words::HOST_MIC_NOT_VERIFIED, Mark::Warning),
                vec![Control::button(
                    Act::InstallVirtualMic,
                    mic_words::HOST_MIC_REINSTALL_BUTTON,
                    mic_idle,
                )],
            ),
            State::RestartRequired => (
                match platform {
                    "macos" => mic_words::HOST_MIC_RESTART_MAC,
                    "windows" => mic_words::HOST_MIC_RESTART_PC,
                    _ => mic_words::HOST_MIC_RESTART_NEEDED,
                },
                CardState::marked(mic_words::HOST_MIC_RESTART_STATE, Mark::Warning),
                Vec::new(),
            ),
            State::Ready => (
                setting_note(mic_words::HOST_MIC_SETTING_NOTE),
                CardState::marked(mic_words::HOST_MIC_READY, Mark::Ok),
                if allow_remove {
                    vec![Control::button(
                        Act::UninstallVirtualMic,
                        mic_words::HOST_MIC_REMOVE_ACTION,
                        mic_idle,
                    )]
                } else {
                    Vec::new()
                },
            ),
            State::ThirdPartyAvailable => (
                setting_note(mic_words::doctor::DoctorState::ThirdPartyAvailable.summary()),
                CardState::marked(mic_words::HOST_MIC_THIRD_PARTY_STATE, Mark::Idle),
                if platform == "windows" {
                    vec![Control::button(
                        Act::InstallVirtualMic,
                        mic_words::HOST_MIC_INSTALL_ACTION,
                        mic_idle,
                    )]
                } else {
                    Vec::new()
                },
            ),
            State::Unsupported => (
                mic_words::doctor::DoctorState::Unsupported.summary(),
                CardState::marked(mic_words::HOST_MIC_UNSUPPORTED_STATE, Mark::Idle),
                Vec::new(),
            ),
        }
    };
    if matches!(mic.state, State::Ready | State::ThirdPartyAvailable) {
        if let Some(switch) = switch_control {
            controls.push(switch);
        }
    }
    Block::Card {
        title: mic_words::HOST_MIC_SETTING.to_owned(),
        spoken_title: None,
        note: Some(note.to_owned()),
        state: Some(state),
        controls,
    }
}

/// The card state of what macOS answered this app's use of the local network: the one mapping,
/// for the Welcome's Network step and the interface's banner alike.
pub fn local_network_state(access: LocalNetworkAccess) -> CardState {
    match access {
        LocalNetworkAccess::Denied => CardState::marked(words::NOT_GRANTED, Mark::Warning),
        LocalNetworkAccess::Unanswered => CardState::marked(words::GRANT_UNKNOWN, Mark::Idle),
    }
}

/// What the Welcome's Network step on a Mac says of the local network, from what the computer
/// list says of it (the Mac app's `WelcomeView.networkState`): allowed only once a pass has
/// read the list and macOS has nothing against it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum NetworkState {
    #[default]
    Waiting,
    Allowed,
    Refused(LocalNetworkAccess),
}

impl NetworkState {
    fn of(read: ListRead, access: Option<LocalNetworkAccess>) -> NetworkState {
        match (access, read) {
            (Some(access), _) => NetworkState::Refused(access),
            (None, ListRead::Read) => NetworkState::Allowed,
            (None, ListRead::Waiting | ListRead::Failed) => NetworkState::Waiting,
        }
    }

    /// The step's one card.
    pub(super) fn card(self) -> Block {
        let (note, state, controls) = match self {
            NetworkState::Waiting => (words::STEP_NETWORK_WAITING, None, Vec::new()),
            NetworkState::Allowed => (
                words::STEP_NETWORK_ALLOWED,
                Some(CardState::marked(words::GRANTED, Mark::Ok)),
                Vec::new(),
            ),
            NetworkState::Refused(access) => (
                match access {
                    LocalNetworkAccess::Denied => rdx_words::LOCAL_NETWORK_DENIED,
                    LocalNetworkAccess::Unanswered => rdx_words::LOCAL_NETWORK_UNANSWERED,
                },
                Some(local_network_state(access)),
                vec![PrivacyPane::LocalNetwork.button()],
            ),
        };
        Block::Card {
            title: rdx_words::LOCAL_NETWORK_ALERT_TITLE.to_owned(),
            spoken_title: None,
            note: Some(note.to_owned()),
            state,
            controls,
        }
    }
}

/// Where the offer of the host's permission window stands ([`Hub`]'s `offer`; the module doc).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PermissionOffer {
    /// Start Hosting was sent as `action`: only the answer to that moves the offer on.
    Answer(HostAction),
    /// The start went through while the status round was `answered_at`: the first full read
    /// asked after that decides, and any status before it only by showing the host running.
    Status { answered_at: u64 },
}

/// This PC's permission section in `blocks`: its heading and every block after it up to the
/// next heading. Empty where there is none.
pub(super) fn permission_section(blocks: &[Block]) -> &[Block] {
    let is_section =
        |block: &Block| matches!(block, Block::Heading(text) if text == words::SECTION_PERMISSIONS);
    let Some(from) = blocks.iter().position(is_section) else {
        return &[];
    };
    let to = blocks[from + 1..]
        .iter()
        .position(|block| matches!(block, Block::Heading(_)))
        .map_or(blocks.len(), |at| from + 1 + at);
    &blocks[from..to]
}

impl Hub {
    /// What the computer list says of the local network: whether a pass has read it, and what
    /// macOS answered where the person has something to do. True where what the Welcome draws
    /// changed: only a Mac's Network step draws it.
    pub fn set_local_network(
        &mut self,
        read: ListRead,
        access: Option<LocalNetworkAccess>,
    ) -> bool {
        let next = NetworkState::of(read, access);
        let changed = std::mem::replace(&mut self.network, next) != next;
        changed && matches!(crate::words::PLATFORM, words::Platform::Mac)
    }

    /// A control's `jobs` were sent: Start Hosting's ask arms the offer, and any other hosting
    /// change takes it away.
    pub(super) fn offer_follows_act(&mut self, is_start: bool, jobs: &[Job]) {
        if let Some(action) = restart::host_action(jobs) {
            self.offer = is_start.then_some(PermissionOffer::Answer(action));
        }
    }

    /// A hosting change sent as `action` answered with `result`: the start's own answer that
    /// went through moves the offer on, and any other answer to it takes it away. Called before
    /// the answer asks its own status read, so that read's round is later than the one kept.
    pub(super) fn offer_answered(&mut self, action: &HostAction, result: &Result<(), String>) {
        if let Some(PermissionOffer::Answer(sent)) = &self.offer {
            if sent == action {
                self.offer = result.is_ok().then_some(PermissionOffer::Status {
                    answered_at: self.status_round,
                });
            }
        }
    }

    /// A full, quick or watched status landed; `full_round` is the round of a full read's
    /// answer that a window tagged with it, None for any other. Where it decides the offer,
    /// the host is asked for its permission window if it lacks one.
    pub(super) fn offer_follows_status(&mut self, full_round: Option<u64>) -> Vec<Job> {
        let Some(PermissionOffer::Status { answered_at }) = self.offer else {
            return Vec::new();
        };
        if self.busy.is_some() {
            return Vec::new();
        }
        let Some(status) = self.status.got() else {
            return Vec::new();
        };
        let is_mac = status.platform == "macos";
        let host = match &status.host {
            HostState::Running(host) if host.start != HostStart::Stopping => Some(host),
            _ => None,
        };
        let is_read_after_answer = full_round.is_some_and(|round| round > answered_at);
        if is_mac && host.is_none() && !is_read_after_answer {
            return Vec::new();
        }
        self.offer = None;
        let lacks_one = host.and_then(|host| host.permissions).is_some_and(|known| {
            known.screen_recording == Grant::NotGranted || known.accessibility == Grant::NotGranted
        });
        if !(is_mac && lacks_one) {
            return Vec::new();
        }
        // As Allow asks it: the ask waits for nothing else and holds other changes meanwhile.
        self.busy = Some(Act::PermissionSetup);
        self.said = None;
        vec![Job::Ask(Request::Host {
            action: HostAction::PermissionSetup,
        })]
    }
}
