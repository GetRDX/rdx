//! The `host-standin` fault's stand-in for the trusted `rdx` (development builds only): the
//! hub's jobs ask it instead, so the Settings page's Restart Hosting, the This PC page, the
//! Guest Links page and the Account page can be shown in every state on a machine whose real
//! host must not be touched. It starts no program and reaches no real `rdx` or host: it keeps a
//! small state of its own and answers from it, in neutral words (no device's name; the one
//! email is `person@example.com`, and every address is of a documentation range).
//!
//! Its host starts in the background, with sign-in startup off, nobody connected, and the
//! account signed out. A stop or a start takes about a second and a half and then goes
//! through, unless the kind chosen makes it fail with a hosting fault. For the Settings page it
//! says this computer decodes H.264 and HEVC, and a reset of every device's quality takes about
//! a second and goes through, saying nothing of its own. Anything it does not act out is
//! refused in one sentence.
//!
//! The account kinds refuse in the real bridge's sentences, so the Account page's told line can
//! be seen: `sign-in-fails` starts signed out and refuses every sign-in as a wrong code;
//! `account-fails` starts signed in, with no guest links, and refuses a sign-out and every
//! revoke of a signed-in device.
//!
//! It acts out what the This PC page shows: LAN hosting, sound, media inside Tailscale and Web
//! Connect as saved settings the running host confirms; sign-in startup; the connection
//! password (nothing of it is kept but that it is set); on Windows the administrator-rights
//! setting and the firewall; on a Mac the permissions the running host reports; Tailscale
//! found and running; three placeholder saved pairings that can be renamed and forgotten, with
//! a quality reset and a remote update for any machine a request names (a Computers row's
//! More… asks for its own machine); an access list; and a pairing code. Each change takes about a second. `needs-permission` has the Mac's host lack
//! Screen Recording, and `pc-fails` refuses every change the page makes, which is what shows its
//! failure lines.
//!
//! The guest kinds start signed in, on a plan with guest links, with placeholder links listed
//! on placeholder computers. A guest link it is asked for says a note, is live about a second
//! later on an address of a reserved domain, and is listed while it is; turned off, it ends and
//! is listed as ended. A revoke takes about a second and lists that link as revoked.
//!
//! The permission kinds report Screen Recording and Accessibility as a Mac's host does, in the
//! full status and the quick one alike. `permissions` reports both not allowed; RDX Host's
//! permission window (Allow) is answered done and changes nothing yet, since macOS applies a
//! grant only once the host starts again, and a start after it reports both allowed. A start
//! RDX Host was not asked before leaves them not allowed. `permissions-unknown` reports both
//! unknown, always.

use super::work::{Bridge, Guest, Offer, Stop, Watch};
use crate::faults::StandIn;
use rdx_control::app_bridge::{
    AccessDevice, AccessGrant, AccessList, AccessRule, AccountDevice, AccountDevices, AccountPlan,
    AccountState, Answer, Done, Fault, FeatureAccess, FirewallState, Grant, GuestEvent,
    GuestLinkRow, GuestLinks, GuestUsage, HostAction, HostFault, HostPermissions, HostSetting,
    HostStart, HostState, HostTook, Pairing, PairingCode, Pairings, PlanTier, PremiumFeature,
    QuickStatus, Request, RunningHost, SettingState, SignInStartup, StartFlags, Status,
    TailscaleState, VirtualMicDoctorState, VirtualMicStatus, WebPasswordState,
};
use rdx_ops::ops_client::{CodeOffer, GuestLink, GuestStop, OpsClient, StatusWatch, WatchStop};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// The one email the stand-in signs in.
const EMAIL: &str = "person@example.com";

/// How long a stop or a start of the stand-in's host takes.
const CHANGE_TAKES: Duration = Duration::from_millis(1_500);

/// How long a guest link takes to be live, and a revoke to be answered.
const LINK_TAKES: Duration = Duration::from_millis(1_000);

/// How long any other change of the This PC page takes.
const PAGE_CHANGE_TAKES: Duration = Duration::from_millis(1_000);

/// The address of every guest link the stand-in makes, on a domain reserved for examples.
const LINK_URL: &str = "https://relay.example.com/g/stand-in";

/// What the stand-in says this computer decodes, bit (id − 1) for each codec: H.264 and HEVC.
const DECODABLE: u32 = 0b011;

/// The placeholder computer this stand-in hosts on.
const THIS_COMPUTER: &str = "Stand-in Mac";

/// The pairing code it offers, in the host's `XXXX-XXXX` form and 32-character alphabet, and
/// how long it lasts.
const PAIRING_CODE: &str = "H7K2-9QX4";
const PAIRING_CODE_LASTS_SECS: u64 = 300;

/// The address of the placeholder host this computer joins, of a documentation range.
const PAIRED_HOST_ADDRESS: &str = "192.0.2.30";

/// The platform the stand-in acts as: the one this build is for, as `rdx` names its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Platform {
    Macos,
    Windows,
    Linux,
}

impl Platform {
    pub(super) const fn this() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
        }
    }

    /// Sound and Web Connect are settings of macOS and Windows hosts; Linux has neither.
    fn has_sound_and_web(self) -> bool {
        self != Self::Linux
    }

    /// Host microphone forwarding is supported on macOS and Linux hosts, not Windows.
    fn has_host_mic(self) -> bool {
        self != Self::Windows
    }
}

/// A saved pairing and the placeholder name it is known by while nobody typed one.
#[derive(Debug)]
struct SavedPairing {
    row: Pairing,
    reported: &'static str,
}

impl SavedPairing {
    fn new(id: &str, reported: &'static str, relationship: &str, status: &str) -> Self {
        let mut pairing = Self {
            row: Pairing {
                id: id.to_owned(),
                relationship: relationship.to_owned(),
                status: status.to_owned(),
                label: String::new(),
                name: None,
                is_typed_name: false,
                address: (relationship == "joinable_host").then(|| PAIRED_HOST_ADDRESS.to_owned()),
            },
            reported,
        };
        pairing.set_name(None);
        pairing
    }

    /// A typed name is the label; without one the placeholder name is, marked as one nobody
    /// typed here.
    fn set_name(&mut self, name: Option<String>) {
        self.row.is_typed_name = name.is_some();
        self.row.label = match &name {
            Some(name) => name.clone(),
            None => format!("~{}", self.reported),
        };
        self.row.name = name;
    }

    fn is_forgotten(&self) -> bool {
        self.row.status == "forgotten"
    }
}

/// The three placeholder pairings: one device that joins this computer, one host this computer
/// joins and one still pending.
fn placeholder_pairings() -> Vec<SavedPairing> {
    let mut phone = SavedPairing::new(
        "stand-in-pairing-1",
        rdx_words::interface::STAND_IN_PAIRING_PHONE,
        "controls_this_computer",
        "paired",
    );
    phone.set_name(Some(
        rdx_words::interface::STAND_IN_PAIRING_PHONE.to_owned(),
    ));
    let mut desktop = SavedPairing::new(
        "stand-in-pairing-2",
        rdx_words::interface::STAND_IN_PAIRING_DESKTOP,
        "joinable_host",
        "paired",
    );
    desktop.set_name(Some(
        rdx_words::interface::STAND_IN_PAIRING_DESKTOP.to_owned(),
    ));
    let laptop = SavedPairing::new(
        "stand-in-pairing-3",
        rdx_words::interface::STAND_IN_PAIRING_LAPTOP,
        "controls_this_computer",
        "pending",
    );
    vec![phone, desktop, laptop]
}

/// What the stand-in's host and account are now.
#[derive(Debug)]
pub(super) struct StandInHost {
    platform: Platform,
    kind: StandIn,
    is_running: bool,
    email: Option<&'static str>,
    /// The account's guest links, newest first, for the guest kinds.
    links: Vec<GuestLinkRow>,
    /// How many guest links it has made, for each one's id.
    made: u32,
    is_sign_in_startup: bool,
    /// The saved settings of the host.
    is_lan: bool,
    is_audio: bool,
    is_mic: bool,
    virtual_mic_state: VirtualMicDoctorState,
    is_media_inside_tailscale: bool,
    is_web: bool,
    is_guest_direct_p2p: bool,
    /// Windows: whether the next start runs with administrator rights, and whether the running
    /// host does (it reads the setting as it starts).
    is_elevated_saved: bool,
    runs_elevated: bool,
    is_firewall_in_place: bool,
    has_password: bool,
    pairings: Vec<SavedPairing>,
    /// What its host reports of Screen Recording and Accessibility, for the permission kinds.
    grant: Option<Grant>,
    /// RDX Host was asked for its permission window since the host last started: macOS applies
    /// what the person allowed in it only as the host starts again.
    has_asked: bool,
}

impl StandInHost {
    pub(super) fn new(kind: StandIn) -> Self {
        Self::on(Platform::this(), kind)
    }

    /// A stand-in of `kind` acting as a host of `platform`.
    pub(super) fn on(platform: Platform, kind: StandIn) -> Self {
        let links = match kind {
            StandIn::Guests | StandIn::GuestFails => placeholder_links(),
            _ => Vec::new(),
        };
        let grant = match kind {
            StandIn::Permissions => Some(Grant::NotGranted),
            StandIn::PermissionsUnknown => Some(Grant::Unknown),
            _ => None,
        };
        Self {
            platform,
            kind,
            is_running: true,
            email: (kind.has_guests() || kind == StandIn::AccountFails).then_some(EMAIL),
            links,
            made: 0,
            is_sign_in_startup: false,
            is_lan: false,
            is_audio: false,
            is_mic: false,
            virtual_mic_state: if platform == Platform::Linux {
                VirtualMicDoctorState::Ready
            } else {
                VirtualMicDoctorState::NotInstalled
            },
            is_media_inside_tailscale: false,
            is_web: false,
            is_guest_direct_p2p: false,
            is_elevated_saved: false,
            runs_elevated: false,
            is_firewall_in_place: false,
            has_password: false,
            pairings: placeholder_pairings(),
            grant,
            has_asked: false,
        }
    }

    /// How long `request` takes before it is answered: a stop or a start of its host, a revoke
    /// or any other change; a read does not wait.
    pub(super) fn takes(request: &Request) -> Duration {
        match request {
            Request::Host {
                action:
                    HostAction::Stop | HostAction::Background { .. } | HostAction::SignInStartup { .. },
            } => CHANGE_TAKES,
            // RDX Host's permission window is answered at once.
            Request::Host {
                action: HostAction::PermissionSetup,
            } => Duration::ZERO,
            Request::GuestRevoke { .. } | Request::QualityResetAll => LINK_TAKES,
            Request::Host { .. } => PAGE_CHANGE_TAKES,
            _ if is_page_change(request) => PAGE_CHANGE_TAKES,
            _ => Duration::ZERO,
        }
    }

    /// The answer to `request`, with what it changed taken in.
    pub(super) fn answer(&mut self, request: &Request) -> Answer {
        if self.kind == StandIn::PcFails && is_page_change(request) {
            return Answer::Refused {
                sentence: rdx_words::interface::STAND_IN_CHANGE_FAILED.to_owned(),
            };
        }
        match request {
            Request::Status => Answer::Status(Box::new(self.status())),
            Request::QuickStatus { .. } => Answer::QuickStatus(Box::new(self.quick())),
            Request::Host { action } => self.host(action),
            Request::Setting { setting, on } => self.setting(*setting, *on),
            Request::WebPassword { .. } => self.set_password(true),
            Request::WebPasswordClear => self.set_password(false),
            Request::WebPasswordResetAttempts if self.platform.has_sound_and_web() => done(),
            Request::AllowFirewall if self.platform == Platform::Windows => {
                self.is_firewall_in_place = true;
                done()
            }
            Request::InstallVirtualMic if self.platform.has_host_mic() => {
                if self.platform != Platform::Linux {
                    self.virtual_mic_state = VirtualMicDoctorState::Ready;
                }
                done()
            }
            Request::UninstallVirtualMic if self.platform.has_host_mic() => {
                if self.platform != Platform::Linux {
                    self.virtual_mic_state = VirtualMicDoctorState::NotInstalled;
                }
                done()
            }
            Request::ResetAttempts => done(),
            Request::Pairings => Answer::Pairings(Pairings {
                pairings: self
                    .pairings
                    .iter()
                    .map(|saved| saved.row.clone())
                    .collect(),
                lines: Vec::new(),
            }),
            Request::PairingForget { id } => self.forget(id),
            Request::PairingName { id, name } => self.rename(id, name.as_deref()),
            Request::QualityReset { .. } => said(rdx_words::interface::STAND_IN_QUALITY_RESET),
            Request::RemoteUpdate { check, .. } => said(if *check {
                rdx_words::interface::STAND_IN_REMOTE_CHECKED
            } else {
                rdx_words::interface::STAND_IN_REMOTE_UPDATED
            }),
            Request::AccessList => Answer::AccessList(self.access_list()),
            Request::AccessSnippet { .. } => Answer::Done(Done {
                ok: true,
                lines: rdx_words::interface::STAND_IN_ACCESS_SNIPPET
                    .map(str::to_owned)
                    .to_vec(),
            }),
            Request::AccountPlan if self.kind.has_guests() => Answer::AccountPlan(guest_plan()),
            Request::AccountPlan => Answer::AccountPlan(free_plan()),
            Request::GuestLinks if self.kind.has_guests() => Answer::GuestLinks(GuestLinks {
                links: self.links.clone(),
                lines: Vec::new(),
            }),
            Request::GuestRevoke { id } if self.kind.has_guests() => self.revoke(id),
            Request::AccountSendCode { .. } => done(),
            Request::AccountSignIn { .. } if self.kind == StandIn::SignInFails => {
                failed(rdx_words::account::sign_in::WRONG_CODE)
            }
            Request::AccountSignIn { .. } => {
                self.email = Some(EMAIL);
                done()
            }
            Request::AccountSignOut if self.kind == StandIn::AccountFails => {
                failed(rdx_words::interface::STAND_IN_SIGN_OUT_FAILED)
            }
            Request::AccountSignOut => {
                self.email = None;
                done()
            }
            Request::AccountRevoke { .. } | Request::AccountRevokeOthers
                if self.kind == StandIn::AccountFails =>
            {
                failed(rdx_words::account::devices::UNREACHABLE)
            }
            Request::AccountDeviceList => Answer::AccountDevices(devices()),
            Request::DecodableCodecs => Answer::DecodableCodecs {
                decodable: DECODABLE,
            },
            // Done with nothing said: the page says it in its own words.
            Request::QualityResetAll => done(),
            _ => refused(),
        }
    }

    /// Turns the saved `setting` and tells what the running host did about it: it follows all
    /// but the administrator rights, which it takes as it starts.
    fn setting(&mut self, setting: HostSetting, on: bool) -> Answer {
        let has_sound_and_web = self.platform.has_sound_and_web();
        let saved = match setting {
            HostSetting::Lan => &mut self.is_lan,
            HostSetting::Mic if self.platform.has_host_mic() => &mut self.is_mic,
            HostSetting::MediaInsideTailscale => &mut self.is_media_inside_tailscale,
            HostSetting::Audio if has_sound_and_web => &mut self.is_audio,
            HostSetting::Web if has_sound_and_web => &mut self.is_web,
            HostSetting::GuestDirectP2p if has_sound_and_web => &mut self.is_guest_direct_p2p,
            HostSetting::Elevated if self.platform == Platform::Windows => {
                &mut self.is_elevated_saved
            }
            _ => return refused(),
        };
        *saved = on;
        let is_followed = setting != HostSetting::Elevated || self.runs_elevated == on;
        let took = match (self.is_running, is_followed) {
            (false, _) => HostTook::NoHost,
            (true, true) => HostTook::Confirmed,
            (true, false) => HostTook::NotFollowed,
        };
        Answer::Setting { took }
    }

    /// Sets or clears the connection password, of which only that it is set is kept.
    fn set_password(&mut self, is_set: bool) -> Answer {
        if !self.platform.has_sound_and_web() {
            return refused();
        }
        self.has_password = is_set;
        done()
    }

    fn pairing_mut(&mut self, id: &str) -> Option<&mut SavedPairing> {
        self.pairings.iter_mut().find(|saved| saved.row.id == id)
    }

    /// Forgets the pairing `id`, which is then listed as forgotten.
    fn forget(&mut self, id: &str) -> Answer {
        match self.pairing_mut(id) {
            None => refused(),
            Some(saved) if saved.is_forgotten() => pairing_gone(),
            Some(saved) => {
                saved.row.status = "forgotten".to_owned();
                done()
            }
        }
    }

    /// Names the pairing `id`; no name restores its placeholder one.
    fn rename(&mut self, id: &str, name: Option<&str>) -> Answer {
        let name = name.map(str::trim);
        if name == Some("") {
            return refused();
        }
        match self.pairing_mut(id) {
            None => refused(),
            Some(saved) if saved.is_forgotten() => pairing_gone(),
            Some(saved) => {
                saved.set_name(name.map(str::to_owned));
                done()
            }
        }
    }

    /// The owner's two placeholder devices, one granted and one refused, under the rule of a
    /// host that runs or of the next one.
    fn access_list(&self) -> AccessList {
        let device = |name: &str, grant, refused_secs_ago| AccessDevice {
            name: Some(name.to_owned()),
            grant,
            refused_secs_ago,
        };
        AccessList {
            rule: if self.is_running {
                AccessRule::GrantedOnly
            } else {
                AccessRule::NoHost
            },
            devices: vec![
                device(
                    rdx_words::interface::STAND_IN_ACCESS_GRANTED,
                    AccessGrant::Granted,
                    None,
                ),
                device(
                    rdx_words::interface::STAND_IN_ACCESS_REFUSED,
                    AccessGrant::NotGranted,
                    Some(90),
                ),
            ],
            unread: None,
            refused_unreadable: false,
        }
    }

    /// A pairing code, while a host runs to give one.
    fn pairing_code(&self) -> Answer {
        if !self.is_running {
            return refused();
        }
        Answer::PairingCode(PairingCode {
            code: PAIRING_CODE.to_owned(),
            expires_in_secs: PAIRING_CODE_LASTS_SECS,
            invitation: None,
            lines: Vec::new(),
        })
    }

    /// Revokes the listed link `id`: it is no longer live.
    fn revoke(&mut self, id: &str) -> Answer {
        match self.links.iter_mut().find(|row| row.id == id) {
            Some(row) => {
                set_status(row, "Revoked");
                done()
            }
            None => refused(),
        }
    }

    /// The first event of a guest link it is asked for: the note of one it makes, or how one
    /// it makes none for ended.
    fn link_begins(&self) -> GuestEvent {
        match self.kind {
            StandIn::Guests | StandIn::NoGuests => GuestEvent::Note {
                line: rdx_words::interface::STAND_IN_GUEST_NOTE.to_owned(),
            },
            StandIn::GuestFails => ended(false, rdx_words::interface::STAND_IN_GUEST_FAILED),
            StandIn::Works
            | StandIn::StopFails
            | StandIn::StartFails
            | StandIn::NeedsPermission
            | StandIn::PcFails
            | StandIn::Permissions
            | StandIn::PermissionsUnknown
            | StandIn::SignInFails
            | StandIn::AccountFails => ended(false, rdx_words::interface::STAND_IN_REFUSED),
        }
    }

    /// A guest link is live: it is listed, newest first, as active. Its id.
    fn link_live(&mut self, input: bool, mic: bool) -> String {
        self.made += 1;
        let id = format!("stand-in-new-{}", self.made);
        let mut row = placeholder(&id, THIS_COMPUTER, "Active", true);
        if input && mic {
            row.access = "View, pointer, and microphone".to_owned();
        } else if input {
            row.access = "View and pointer".to_owned();
        }
        self.links.insert(0, row);
        id
    }

    /// The live link `id` was turned off: it is listed as ended.
    fn link_ended(&mut self, id: &str) {
        if let Some(row) = self
            .links
            .iter_mut()
            .find(|row| row.id == id && row.is_live)
        {
            set_status(row, "Ended");
        }
    }

    fn host(&mut self, action: &HostAction) -> Answer {
        match action {
            HostAction::Stop if self.kind == StandIn::StopFails => {
                hosting_failed(HostFault::StopFailed)
            }
            HostAction::Stop => {
                self.is_running = false;
                hosting_went_through()
            }
            HostAction::Background { flags } => self.start(*flags, None, false),
            HostAction::SignInStartup { flags, elevated } => self.start(*flags, *elevated, true),
            HostAction::RemoveSignInStartup => {
                self.is_sign_in_startup = false;
                hosting_went_through()
            }
            HostAction::PermissionSetup => self.permission_setup(),
            HostAction::Reset => refused(),
        }
    }

    /// Starts the host after saving what the start's flags say, and with `at_sign_in` turns
    /// sign-in startup on.
    fn start(&mut self, flags: StartFlags, elevated: Option<bool>, at_sign_in: bool) -> Answer {
        if self.kind == StandIn::StartFails {
            return hosting_failed(HostFault::StartFailed);
        }
        self.is_lan = flags.lan.unwrap_or(self.is_lan);
        self.is_audio = flags.audio.unwrap_or(self.is_audio);
        self.is_media_inside_tailscale = flags
            .media_inside_tailscale
            .unwrap_or(self.is_media_inside_tailscale);
        if self.platform == Platform::Windows {
            self.is_elevated_saved = elevated.unwrap_or(self.is_elevated_saved);
        }
        self.runs_elevated = self.is_elevated_saved;
        self.apply_asked_grant();
        self.is_running = true;
        self.is_sign_in_startup |= at_sign_in;
        hosting_went_through()
    }

    /// The running host shows its own permission window, where Allow asks macOS. The permission
    /// kinds' host remembers it was asked, and refuses with no host running; for the others it
    /// is a Mac's running host's, and one with no host running fails as a change.
    fn permission_setup(&mut self) -> Answer {
        if self.kind.has_permissions() {
            if !self.is_running {
                return refused();
            }
            self.has_asked = true;
            return hosting_went_through();
        }
        if self.platform != Platform::Macos {
            return refused();
        }
        if self.is_running {
            hosting_went_through()
        } else {
            hosting_failed(HostFault::ChangeFailed)
        }
    }

    /// A host that starts takes what RDX Host's window was asked for: a permission not allowed
    /// is allowed. A grant given stays, and one never asked for is still not allowed.
    fn apply_asked_grant(&mut self) {
        if std::mem::take(&mut self.has_asked) && self.grant == Some(Grant::NotGranted) {
            self.grant = Some(Grant::Granted);
        }
    }

    fn host_state(&self) -> HostState {
        if !self.is_running {
            return HostState::NotRunning;
        }
        HostState::Running(RunningHost {
            start: HostStart::Background,
            occupancy: String::new(),
            vacant: true,
            permissions: self.permissions(),
            elevated: (self.platform == Platform::Windows).then_some(self.runs_elevated),
            guest_links: None,
            viewer: None,
        })
    }

    /// What its running host reports of the two permissions: the permission kinds' grant for
    /// both, else on a Mac both granted, but Screen Recording for `NeedsPermission`.
    fn permissions(&self) -> Option<HostPermissions> {
        if let Some(grant) = self.grant {
            return Some(HostPermissions {
                screen_recording: grant,
                accessibility: grant,
            });
        }
        let screen_recording = if self.kind == StandIn::NeedsPermission {
            Grant::NotGranted
        } else {
            Grant::Granted
        };
        (self.platform == Platform::Macos).then_some(HostPermissions {
            screen_recording,
            accessibility: Grant::Granted,
        })
    }

    fn host_lines(&self) -> Vec<String> {
        if self.is_running {
            vec![rdx_words::interface::STAND_IN_HOST_LINE.to_owned()]
        } else {
            Vec::new()
        }
    }

    /// A setting of macOS and Windows hosts only.
    fn sound_and_web(&self, is_on: bool) -> Option<SettingState> {
        self.platform
            .has_sound_and_web()
            .then(|| saved_setting(is_on))
    }

    fn web_password(&self) -> Option<WebPasswordState> {
        self.platform.has_sound_and_web().then(|| WebPasswordState {
            set: self.has_password,
            line: if self.has_password {
                rdx_words::interface::STAND_IN_PASSWORD_SET
            } else {
                rdx_words::interface::STAND_IN_PASSWORD_NOT_SET
            }
            .to_owned(),
        })
    }

    fn elevated(&self) -> Option<SettingState> {
        (self.platform == Platform::Windows).then(|| saved_setting(self.is_elevated_saved))
    }

    fn firewall(&self) -> Option<FirewallState> {
        (self.platform == Platform::Windows).then(|| FirewallState {
            in_place: self.is_firewall_in_place,
            public_network: false,
            can_allow: !self.is_firewall_in_place,
            lines: if self.is_firewall_in_place {
                Vec::new()
            } else {
                vec![rdx_words::interface::STAND_IN_FIREWALL_MISSING.to_owned()]
            },
        })
    }

    fn virtual_mic(&self) -> Option<VirtualMicStatus> {
        self.platform.has_host_mic().then(|| VirtualMicStatus {
            state: self.virtual_mic_state,
            driver_version: (self.virtual_mic_state == VirtualMicDoctorState::Ready
                && self.platform != Platform::Linux)
                .then(|| env!("CARGO_PKG_VERSION").to_owned()),
            setting_on: Some(self.is_mic),
            active_session: false,
        })
    }

    fn host_mic(&self) -> Option<SettingState> {
        self.platform
            .has_host_mic()
            .then(|| saved_setting(self.is_mic))
    }

    fn status(&self) -> Status {
        Status {
            platform: self.platform.name().to_owned(),
            channel: "development".to_owned(),
            version: format!("rdx {}", env!("CARGO_PKG_VERSION")),
            can_host: true,
            can_mint_guest_links: self.kind.has_guests(),
            host: self.host_state(),
            sign_in_startup: if self.is_sign_in_startup {
                SignInStartup::On
            } else {
                SignInStartup::Off
            },
            host_lines: self.host_lines(),
            lan: saved_setting(self.is_lan),
            audio: self.sound_and_web(self.is_audio),
            host_mic: self.host_mic(),
            virtual_mic: self.virtual_mic(),
            media_inside_tailscale: Some(saved_setting(self.is_media_inside_tailscale)),
            web: self.sound_and_web(self.is_web),
            web_password: self.web_password(),
            guest_direct_p2p: self.sound_and_web(self.is_guest_direct_p2p),
            elevated: self.elevated(),
            tailscale: TailscaleState {
                found: true,
                running: true,
                lines: vec![rdx_words::interface::STAND_IN_TAILSCALE_LINE.to_owned()],
            },
            account: AccountState {
                email: self.email.map(str::to_owned),
                lines: Vec::new(),
            },
            firewall: self.firewall(),
        }
    }

    fn quick(&self) -> QuickStatus {
        QuickStatus {
            host: self.host_state(),
            host_lines: self.host_lines(),
            lan: saved_setting(self.is_lan),
            audio: self.sound_and_web(self.is_audio),
            host_mic: self.host_mic(),
            virtual_mic: self.virtual_mic(),
            media_inside_tailscale: Some(saved_setting(self.is_media_inside_tailscale)),
            web: self.sound_and_web(self.is_web),
            web_password: self.web_password(),
            guest_direct_p2p: self.sound_and_web(self.is_guest_direct_p2p),
            elevated: self.elevated(),
        }
    }
}

/// Whether `request` is a change the This PC page makes, which `pc-fails` refuses and which
/// takes a moment.
fn is_page_change(request: &Request) -> bool {
    matches!(
        request,
        Request::Setting { .. }
            | Request::WebPassword { .. }
            | Request::WebPasswordClear
            | Request::WebPasswordResetAttempts
            | Request::AllowFirewall
            | Request::InstallVirtualMic
            | Request::UninstallVirtualMic
            | Request::PairingForget { .. }
            | Request::PairingName { .. }
            | Request::QualityReset { .. }
            | Request::RemoteUpdate { .. }
            | Request::ResetAttempts
            | Request::AccessSnippet { .. }
    )
}

fn saved_setting(is_on: bool) -> SettingState {
    SettingState {
        saved: Some(is_on),
        lines: Vec::new(),
    }
}

fn hosting_went_through() -> Answer {
    Answer::Hosting { fault: None }
}

fn hosting_failed(fault: HostFault) -> Answer {
    Answer::Hosting { fault: Some(fault) }
}

fn done() -> Answer {
    Answer::Done(Done {
        ok: true,
        lines: Vec::new(),
    })
}

/// A change that went through and says one line of it.
fn said(line: &str) -> Answer {
    Answer::Done(Done {
        ok: true,
        lines: vec![line.to_owned()],
    })
}

/// An act the stand-in refuses with one sentence, as the real bridge answers a failed account
/// act.
fn failed(sentence: &str) -> Answer {
    Answer::Done(Done {
        ok: false,
        lines: vec![sentence.to_owned()],
    })
}

/// A pairing that was forgotten is said so, as the bridge says it.
fn pairing_gone() -> Answer {
    failed(rdx_words::app_bridge::PAIRING_GONE)
}

fn free_plan() -> AccountPlan {
    AccountPlan {
        tier: PlanTier::Free,
        lines: Vec::new(),
        usage: Some(GuestUsage {
            used_bytes: 0,
            cap_bytes: None,
            fair_use: false,
            // 2027-01-15, a fixed end of period.
            period_ends_at: 1_800_000_000,
            passes: 0,
        }),
        features: [PremiumFeature::AppStreaming, PremiumFeature::GuestLinks]
            .into_iter()
            .map(|feature| FeatureAccess {
                feature,
                unlocked: false,
            })
            .collect(),
    }
}

/// A plan with guest links, which the guest kinds are signed in on.
fn guest_plan() -> AccountPlan {
    let mut plan = free_plan();
    plan.tier = PlanTier::Standard;
    for feature in &mut plan.features {
        feature.unlocked = true;
    }
    plan
}

/// A link of the list on a placeholder computer.
fn placeholder(id: &str, computer: &str, status: &str, is_live: bool) -> GuestLinkRow {
    GuestLinkRow {
        id: id.to_owned(),
        computer: computer.to_owned(),
        access: "View only".to_owned(),
        made: "2026-11-07".to_owned(),
        expires: "2026-11-08".to_owned(),
        last_used: "-".to_owned(),
        status: status.to_owned(),
        is_live,
    }
}

/// Three links of the account: one live, one expired and one revoked.
fn placeholder_links() -> Vec<GuestLinkRow> {
    vec![
        placeholder("stand-in-1", THIS_COMPUTER, "Active", true),
        placeholder("stand-in-2", "Stand-in PC", "Expired", false),
        placeholder("stand-in-3", "Stand-in Laptop", "Revoked", false),
    ]
}

/// The link is no longer live, said in billing's word.
fn set_status(row: &mut GuestLinkRow, status: &str) {
    row.status = status.to_owned();
    row.is_live = false;
}

fn ended(ok: bool, line: &str) -> GuestEvent {
    GuestEvent::Ended {
        ok,
        line: Some(line.to_owned()),
    }
}

/// Two placeholder devices, this computer first, named as the account service names a
/// device, on addresses of the documentation ranges.
fn devices() -> AccountDevices {
    let device = |id: &str, name: &str, ip: &str, is_current| AccountDevice {
        id: id.to_owned(),
        name: name.to_owned(),
        signed_in: "2026-11-01".to_owned(),
        last_active: Some("2026-11-07".to_owned()),
        ip: Some(ip.to_owned()),
        is_current,
    };
    AccountDevices {
        devices: vec![
            device("a1b2c3d4", "rdx on macOS", "192.0.2.10", true),
            device("e5f6a7b8", "rdx on Windows", "198.51.100.20", false),
        ],
    }
}

fn refused() -> Answer {
    Answer::Refused {
        sentence: rdx_words::interface::STAND_IN_REFUSED.to_owned(),
    }
}

/// The stand-in as the jobs' threads ask it: one state for every thread, held only while an
/// answer is made, never across the wait for a change.
#[derive(Clone)]
pub(super) struct StandInBridge(Arc<Mutex<StandInHost>>);

/// The stand-in's pairing code, or the refusal of one while no host runs to give it. Nothing
/// is withdrawn when it is dropped: no real host holds it.
pub(super) struct StandInOffer(Answer);

/// The stand-in's watch, which ends at once: the hub then reads the host every few seconds.
pub(super) struct EndedWatch;

/// The stop of a watch that has ended.
pub(super) struct NoStop;

/// A guest link the stand-in acts out: its note, then live a moment later until it is turned
/// off, then its end. It holds the stand-in's state only while it changes the list.
pub(super) struct StandInLink {
    host: Arc<Mutex<StandInHost>>,
    input: bool,
    mic: bool,
    step: LinkStep,
    stop: Option<mpsc::Sender<()>>,
    stopped: mpsc::Receiver<()>,
}

enum LinkStep {
    Begin,
    Preparing,
    /// Live, and listed under this id.
    Live(String),
    Over,
}

/// What turns a stand-in's guest link off: sent, or dropped unused.
pub(super) struct StandInLinkStop(mpsc::Sender<()>);

impl StandInLink {
    fn with_host<T>(&self, change: impl FnOnce(&mut StandInHost) -> T) -> Option<T> {
        self.host.lock().ok().map(|mut host| change(&mut host))
    }

    /// The link was turned off (or its stop let go of): it ends, and a live one is listed as
    /// ended.
    fn turned_off(&mut self, id: Option<&str>) -> GuestEvent {
        if let Some(id) = id {
            let _listed = self.with_host(|host| host.link_ended(id));
        }
        self.step = LinkStep::Over;
        GuestEvent::Ended {
            ok: true,
            line: None,
        }
    }
}

impl Guest for StandInLink {
    type Stop = StandInLinkStop;

    fn next_event(&mut self) -> Option<GuestEvent> {
        match std::mem::replace(&mut self.step, LinkStep::Over) {
            LinkStep::Begin => {
                if self.mic && !self.input {
                    return Some(ended(false, rdx_words::mic::MIC_GUEST_DISALLOWED));
                }
                if self.mic
                    && !self
                        .with_host(|host| host.platform.has_host_mic())
                        .unwrap_or(false)
                {
                    return Some(ended(false, rdx_words::mic::cli::NO_SETTING));
                }
                let begins = self
                    .with_host(|host| host.link_begins())
                    .unwrap_or_else(|| ended(false, rdx_words::interface::STAND_IN_REFUSED));
                if matches!(begins, GuestEvent::Note { .. }) {
                    self.step = LinkStep::Preparing;
                }
                Some(begins)
            }
            LinkStep::Preparing => match self.stopped.recv_timeout(LINK_TAKES) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let (input, mic) = (self.input, self.mic);
                    let Some(id) = self.with_host(|host| host.link_live(input, mic)) else {
                        return Some(self.turned_off(None));
                    };
                    self.step = LinkStep::Live(id);
                    Some(GuestEvent::Ready {
                        url: LINK_URL.to_owned(),
                    })
                }
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => Some(self.turned_off(None)),
            },
            LinkStep::Live(id) => {
                // Turned off, or its stop let go of: either way it ends.
                let _turned_off = self.stopped.recv();
                Some(self.turned_off(Some(&id)))
            }
            LinkStep::Over => None,
        }
    }

    fn stopper(&mut self) -> Option<StandInLinkStop> {
        self.stop.take().map(StandInLinkStop)
    }
}

impl Stop for StandInLinkStop {
    fn stop(self) {
        let _ended_already = self.0.send(());
    }
}

impl Bridge for StandInBridge {
    type Offer = StandInOffer;
    type Watch = EndedWatch;
    type Guest = StandInLink;

    fn ask(&self, request: &Request) -> Result<Answer, Fault> {
        std::thread::sleep(StandInHost::takes(request));
        let mut host = self.0.lock().map_err(|_| Fault::Failed)?;
        Ok(host.answer(request))
    }

    /// Its answers take no longer than [`CHANGE_TAKES`], well inside any limit asked for.
    fn ask_within(&self, request: &Request, _limit: Duration) -> Result<Answer, Fault> {
        self.ask(request)
    }

    fn pairing_code(&self) -> Result<StandInOffer, Fault> {
        let host = self.0.lock().map_err(|_| Fault::Failed)?;
        Ok(StandInOffer(host.pairing_code()))
    }

    fn watch(&self, _sign_in_startup: SignInStartup) -> Result<EndedWatch, Fault> {
        Ok(EndedWatch)
    }

    fn guest(
        &self,
        _seconds: Option<u64>,
        input: bool,
        _audio: bool,
        mic: bool,
    ) -> Result<StandInLink, Fault> {
        let (stop, stopped) = mpsc::channel();
        Ok(StandInLink {
            host: Arc::clone(&self.0),
            input,
            mic,
            step: LinkStep::Begin,
            stop: Some(stop),
            stopped,
        })
    }
}

impl Offer for StandInOffer {
    fn answer(&self) -> &Answer {
        &self.0
    }

    fn shown(self) -> bool {
        matches!(self.0, Answer::PairingCode(_))
    }
}

impl Watch for EndedWatch {
    type Stop = NoStop;

    fn next_read(&mut self) -> Option<QuickStatus> {
        None
    }

    fn stopper(&mut self) -> Option<NoStop> {
        None
    }
}

impl Stop for NoStop {
    fn stop(self) {}
}

/// What a development build's jobs ask: in-process `rdx-ops`, or the stand-in where the launch
/// asked for it. A build without the `development` feature asks `rdx-ops` alone.
pub(super) enum Live {
    Client(OpsClient),
    StandIn(StandInBridge),
}

pub(super) enum LiveOffer {
    Client(CodeOffer),
    StandIn(StandInOffer),
}

pub(super) enum LiveWatch {
    Client(StatusWatch),
    StandIn(EndedWatch),
}

pub(super) enum LiveStop {
    Client(WatchStop),
    StandIn(NoStop),
}

pub(super) enum LiveGuest {
    Client(GuestLink),
    StandIn(StandInLink),
}

pub(super) enum LiveGuestStop {
    Client(GuestStop),
    StandIn(StandInLinkStop),
}

impl Bridge for Live {
    type Offer = LiveOffer;
    type Watch = LiveWatch;
    type Guest = LiveGuest;

    fn ask(&self, request: &Request) -> Result<Answer, Fault> {
        match self {
            Self::Client(client) => Bridge::ask(client, request),
            Self::StandIn(stand_in) => stand_in.ask(request),
        }
    }

    fn ask_status_detailed(
        &self,
    ) -> Result<(Answer, Option<rdx_app_chrome::hub::TailscaleHealthInfo>), Fault> {
        match self {
            Self::Client(client) => Bridge::ask_status_detailed(client),
            Self::StandIn(stand_in) => {
                let answer = stand_in.ask(&Request::Status)?;
                Ok((
                    answer,
                    Some(rdx_app_chrome::hub::TailscaleHealthInfo {
                        found: true,
                        running: true,
                        causes: Vec::new(),
                        shields_up: Some(false),
                        route_all: Some(false),
                        exit_node_active: false,
                        peer_count: Some(2),
                        granted_peer_count: Some(1),
                        delegated_opt_in: false,
                        lines: vec![rdx_words::interface::STAND_IN_TAILSCALE_LINE.to_owned()],
                    }),
                ))
            }
        }
    }

    fn tailscale_health(&self) -> Option<rdx_app_chrome::hub::TailscaleHealthInfo> {
        match self {
            Self::Client(client) => Bridge::tailscale_health(client),
            Self::StandIn(_) => Some(rdx_app_chrome::hub::TailscaleHealthInfo {
                found: true,
                running: true,
                causes: Vec::new(),
                shields_up: Some(false),
                route_all: Some(false),
                exit_node_active: false,
                peer_count: Some(2),
                granted_peer_count: Some(1),
                delegated_opt_in: false,
                lines: vec![rdx_words::interface::STAND_IN_TAILSCALE_LINE.to_owned()],
            }),
        }
    }

    fn ask_within(&self, request: &Request, limit: Duration) -> Result<Answer, Fault> {
        match self {
            Self::Client(client) => Bridge::ask_within(client, request, limit),
            Self::StandIn(stand_in) => stand_in.ask_within(request, limit),
        }
    }

    fn pairing_code(&self) -> Result<LiveOffer, Fault> {
        match self {
            Self::Client(client) => Bridge::pairing_code(client).map(LiveOffer::Client),
            Self::StandIn(stand_in) => stand_in.pairing_code().map(LiveOffer::StandIn),
        }
    }

    fn watch(&self, sign_in_startup: SignInStartup) -> Result<LiveWatch, Fault> {
        match self {
            Self::Client(client) => Bridge::watch(client, sign_in_startup).map(LiveWatch::Client),
            Self::StandIn(stand_in) => stand_in.watch(sign_in_startup).map(LiveWatch::StandIn),
        }
    }

    fn guest(
        &self,
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        mic: bool,
    ) -> Result<LiveGuest, Fault> {
        match self {
            Self::Client(client) => {
                Bridge::guest(client, seconds, input, audio, mic).map(LiveGuest::Client)
            }
            Self::StandIn(stand_in) => stand_in
                .guest(seconds, input, audio, mic)
                .map(LiveGuest::StandIn),
        }
    }
}

impl Guest for LiveGuest {
    type Stop = LiveGuestStop;

    fn next_event(&mut self) -> Option<GuestEvent> {
        match self {
            Self::Client(link) => Guest::next_event(link),
            Self::StandIn(link) => link.next_event(),
        }
    }

    fn stopper(&mut self) -> Option<LiveGuestStop> {
        match self {
            Self::Client(link) => Guest::stopper(link).map(LiveGuestStop::Client),
            Self::StandIn(link) => link.stopper().map(LiveGuestStop::StandIn),
        }
    }
}

impl Stop for LiveGuestStop {
    fn stop(self) {
        match self {
            Self::Client(stop) => Stop::stop(stop),
            Self::StandIn(stop) => stop.stop(),
        }
    }
}

impl Offer for LiveOffer {
    fn answer(&self) -> &Answer {
        match self {
            Self::Client(offer) => Offer::answer(offer),
            Self::StandIn(offer) => offer.answer(),
        }
    }

    fn shown(self) -> bool {
        match self {
            Self::Client(offer) => Offer::shown(offer),
            Self::StandIn(offer) => offer.shown(),
        }
    }
}

impl Watch for LiveWatch {
    type Stop = LiveStop;

    fn next_read(&mut self) -> Option<QuickStatus> {
        match self {
            Self::Client(watch) => Watch::next_read(watch),
            Self::StandIn(watch) => watch.next_read(),
        }
    }

    fn stopper(&mut self) -> Option<LiveStop> {
        match self {
            Self::Client(watch) => Watch::stopper(watch).map(LiveStop::Client),
            Self::StandIn(watch) => watch.stopper().map(LiveStop::StandIn),
        }
    }
}

impl Stop for LiveStop {
    fn stop(self) {
        match self {
            Self::Client(stop) => Stop::stop(stop),
            Self::StandIn(stop) => stop.stop(),
        }
    }
}

/// How a development build's jobs find what they ask: the stand-in of the kind the launch
/// asked for, made once and shared by every job, or else in-process `rdx-ops`.
pub(super) fn find(
    stand_in: Option<StandIn>,
) -> impl Fn() -> Result<Live, Fault> + Clone + Send + Sync + 'static {
    let stand_in = stand_in.map(|kind| StandInBridge(Arc::new(Mutex::new(StandInHost::new(kind)))));
    move || match &stand_in {
        Some(stand_in) => Ok(Live::StandIn(stand_in.clone())),
        None => Ok(Live::Client(OpsClient::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::app_bridge::{
        AccessGrant, AccessRule, Grant, HostPermissions, HostSetting, HostTook, Pairing, Secret,
        StartFlags, WebPasswordState,
    };

    fn host(action: HostAction) -> Request {
        Request::Host { action }
    }

    fn stop() -> Request {
        host(HostAction::Stop)
    }

    fn background() -> Request {
        host(HostAction::Background {
            flags: StartFlags::default(),
        })
    }

    fn status(stand_in: &mut StandInHost) -> Status {
        match stand_in.answer(&Request::Status) {
            Answer::Status(status) => *status,
            other => panic!("not a status: {other:?}"),
        }
    }

    fn quick(stand_in: &mut StandInHost) -> QuickStatus {
        let request = Request::QuickStatus {
            sign_in_startup: SignInStartup::Off,
        };
        match stand_in.answer(&request) {
            Answer::QuickStatus(quick) => *quick,
            other => panic!("not a quick status: {other:?}"),
        }
    }

    fn is_running(host: &HostState) -> bool {
        match host {
            HostState::Running(running) => {
                assert_eq!(running.start, HostStart::Background);
                assert!(running.vacant && running.viewer.is_none(), "{running:?}");
                true
            }
            HostState::NotRunning => false,
            other => panic!("{other:?}"),
        }
    }

    fn done_ok() -> Answer {
        Answer::Done(Done {
            ok: true,
            lines: Vec::new(),
        })
    }

    /// It starts as a host started in the background with nobody in, sign-in startup off and no
    /// one signed in, and its quick read says the same of the host.
    #[test]
    fn the_stand_in_starts_as_a_background_host_with_no_one_signed_in() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let status = status(&mut stand_in);
        assert!(is_running(&status.host));
        assert_eq!(status.sign_in_startup, SignInStartup::Off);
        assert_eq!(status.account.email, None);
        assert_eq!(quick(&mut stand_in).host, status.host);
    }

    /// A stop takes a moment and goes through, after which no host runs; a start then brings it
    /// back. Both the full and the quick read follow it.
    #[test]
    fn a_stop_then_a_start_go_through_after_a_moment() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let start_at_sign_in = host(HostAction::SignInStartup {
            flags: StartFlags::default(),
            elevated: None,
        });
        for change in [stop(), background(), start_at_sign_in.clone()] {
            assert!(
                StandInHost::takes(&change) >= Duration::from_secs(1),
                "{change:?}"
            );
        }
        assert_eq!(StandInHost::takes(&Request::Status), Duration::ZERO);
        let ok = Answer::Hosting { fault: None };
        assert_eq!(stand_in.answer(&stop()), ok);
        assert!(!is_running(&status(&mut stand_in).host));
        assert!(!is_running(&quick(&mut stand_in).host));
        assert_eq!(stand_in.answer(&background()), ok);
        assert!(is_running(&status(&mut stand_in).host));
        assert_eq!(stand_in.answer(&stop()), ok);
        assert_eq!(stand_in.answer(&start_at_sign_in), ok);
        assert!(is_running(&quick(&mut stand_in).host));
    }

    /// The failing kinds answer their change with a hosting fault and leave the host as it was,
    /// so a restart's failed stop and its failed start can both be shown.
    #[test]
    fn a_failing_kind_answers_its_change_with_a_fault_and_changes_nothing() {
        let mut stops_fail = StandInHost::new(StandIn::StopFails);
        assert_eq!(
            stops_fail.answer(&stop()),
            Answer::Hosting {
                fault: Some(HostFault::StopFailed)
            }
        );
        assert!(is_running(&status(&mut stops_fail).host));

        let mut starts_fail = StandInHost::new(StandIn::StartFails);
        assert_eq!(starts_fail.answer(&stop()), Answer::Hosting { fault: None });
        assert_eq!(
            starts_fail.answer(&background()),
            Answer::Hosting {
                fault: Some(HostFault::StartFailed)
            }
        );
        assert!(!is_running(&status(&mut starts_fail).host));
    }

    /// Signing in sends a code and takes any code, after which the account is the stand-in's
    /// one email, whatever was typed; signing out ends it. Its plan is Free, and its devices are
    /// two placeholders on documentation addresses.
    #[test]
    fn the_account_signs_in_as_the_stand_in_email_and_out_again() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let typed = "someone@example.org".to_owned();
        assert_eq!(
            stand_in.answer(&Request::AccountSendCode {
                email: typed.clone()
            }),
            done_ok()
        );
        assert_eq!(status(&mut stand_in).account.email, None);
        assert_eq!(
            stand_in.answer(&Request::AccountSignIn {
                email: typed,
                code: "123456".to_owned()
            }),
            done_ok()
        );
        assert_eq!(status(&mut stand_in).account.email.as_deref(), Some(EMAIL));
        let Answer::AccountPlan(plan) = stand_in.answer(&Request::AccountPlan) else {
            panic!("no plan");
        };
        assert_eq!(plan.tier, PlanTier::Free);
        let Answer::AccountDevices(listed) = stand_in.answer(&Request::AccountDeviceList) else {
            panic!("no devices");
        };
        assert_eq!(listed.devices.len(), 2);
        for device in &listed.devices {
            let ip = device.ip.as_deref().unwrap_or_default();
            assert!(
                ip.starts_with("192.0.2.") || ip.starts_with("198.51.100."),
                "{ip}"
            );
        }
        assert_eq!(stand_in.answer(&Request::AccountSignOut), done_ok());
        assert_eq!(status(&mut stand_in).account.email, None);
    }

    /// The account kinds refuse in the sentences the real bridge uses and change nothing: a wrong
    /// code leaves the account signed out, and a failed sign-out or revoke leaves it signed in.
    #[test]
    fn the_account_kinds_refuse_what_they_are_for_and_change_nothing() {
        let sign_in = Request::AccountSignIn {
            email: "someone@example.org".to_owned(),
            code: "123456".to_owned(),
        };
        let wrong_code = Answer::Done(Done {
            ok: false,
            lines: vec![rdx_words::account::sign_in::WRONG_CODE.to_owned()],
        });
        let mut signs_in_fail = StandInHost::new(StandIn::SignInFails);
        assert_eq!(status(&mut signs_in_fail).account.email, None);
        assert_eq!(signs_in_fail.answer(&sign_in), wrong_code);
        assert_eq!(status(&mut signs_in_fail).account.email, None);

        let mut account_fails = StandInHost::new(StandIn::AccountFails);
        assert_eq!(
            status(&mut account_fails).account.email.as_deref(),
            Some(EMAIL)
        );
        let sign_out_failed = Answer::Done(Done {
            ok: false,
            lines: vec![rdx_words::interface::STAND_IN_SIGN_OUT_FAILED.to_owned()],
        });
        assert_eq!(
            account_fails.answer(&Request::AccountSignOut),
            sign_out_failed
        );
        let unreachable = Answer::Done(Done {
            ok: false,
            lines: vec![rdx_words::account::devices::UNREACHABLE.to_owned()],
        });
        for revoke in [
            Request::AccountRevoke {
                id: "e5f6a7b8".to_owned(),
            },
            Request::AccountRevokeOthers,
        ] {
            assert_eq!(account_fails.answer(&revoke), unreachable, "{revoke:?}");
        }
        assert_eq!(
            status(&mut account_fails).account.email.as_deref(),
            Some(EMAIL)
        );
        assert!(!status(&mut account_fails).can_mint_guest_links);
        let Answer::AccountDevices(listed) = account_fails.answer(&Request::AccountDeviceList)
        else {
            panic!("no devices");
        };
        assert_eq!(listed.devices.len(), 2);
    }

    /// Whatever it does not act out is refused in its own sentence, and changes nothing.
    #[test]
    fn anything_else_is_refused_and_changes_nothing() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        for request in [
            host(HostAction::Reset),
            Request::AccountRevokeOthers,
            Request::GuestLinks,
            Request::UpdateCheck,
        ] {
            assert_eq!(stand_in.answer(&request), refused(), "{request:?}");
        }
        assert!(is_running(&status(&mut stand_in).host));
    }

    fn on(platform: Platform, kind: StandIn) -> StandInHost {
        StandInHost::on(platform, kind)
    }

    fn setting(setting: HostSetting, on: bool) -> Request {
        Request::Setting { setting, on }
    }

    fn saved(state: &Option<SettingState>) -> Option<bool> {
        state.as_ref().and_then(|state| state.saved)
    }

    fn took(stand_in: &mut StandInHost, request: Request) -> HostTook {
        match stand_in.answer(&request) {
            Answer::Setting { took } => took,
            other => panic!("{request:?} was not taken: {other:?}"),
        }
    }

    /// LAN hosting, sound, media inside Tailscale and Web Connect start off and are turned by a
    /// setting, which the full and the quick read both show, and which the running host
    /// confirms; with no host running the next one reads it.
    #[test]
    fn a_setting_is_turned_and_confirmed_by_the_running_host() {
        let mut stand_in = on(Platform::Macos, StandIn::Works);
        let first = status(&mut stand_in);
        assert_eq!(first.lan.saved, Some(false));
        for state in [
            &first.audio,
            &first.media_inside_tailscale,
            &first.web,
            &first.guest_direct_p2p,
        ] {
            assert_eq!(saved(state), Some(false));
        }
        for which in [
            HostSetting::Lan,
            HostSetting::Audio,
            HostSetting::MediaInsideTailscale,
            HostSetting::Web,
            HostSetting::GuestDirectP2p,
        ] {
            assert_eq!(
                took(&mut stand_in, setting(which, true)),
                HostTook::Confirmed
            );
        }
        let (full, quick) = (status(&mut stand_in), quick(&mut stand_in));
        assert_eq!(full.lan.saved, Some(true));
        assert_eq!(quick.lan.saved, Some(true));
        assert_eq!(saved(&full.audio), Some(true));
        assert_eq!(saved(&quick.media_inside_tailscale), Some(true));
        assert_eq!(saved(&quick.web), Some(true));
        assert_eq!(saved(&quick.guest_direct_p2p), Some(true));
        assert_eq!(
            took(&mut stand_in, setting(HostSetting::Lan, false)),
            HostTook::Confirmed
        );
        assert_eq!(status(&mut stand_in).lan.saved, Some(false));

        assert_eq!(stand_in.answer(&stop()), Answer::Hosting { fault: None });
        assert_eq!(
            took(&mut stand_in, setting(HostSetting::Audio, false)),
            HostTook::NoHost
        );
        assert_eq!(saved(&status(&mut stand_in).audio), Some(false));
    }

    /// A start's flags are saved before the host runs, as a start saves them.
    #[test]
    fn a_start_saves_its_flags_first() {
        let mut stand_in = on(Platform::Macos, StandIn::Works);
        stand_in.answer(&stop());
        let flags = StartFlags {
            lan: Some(true),
            audio: Some(true),
            media_inside_tailscale: None,
        };
        stand_in.answer(&host(HostAction::Background { flags }));
        let status = status(&mut stand_in);
        assert_eq!(status.lan.saved, Some(true));
        assert_eq!(saved(&status.audio), Some(true));
        assert_eq!(saved(&status.media_inside_tailscale), Some(false));
    }

    /// Sound and Web Connect are settings of macOS and Windows hosts: Linux has neither, and
    /// refuses them, as it does what only Windows has.
    #[test]
    fn linux_has_neither_sound_nor_web_connect() {
        let mut stand_in = on(Platform::Linux, StandIn::Works);
        let status = status(&mut stand_in);
        assert_eq!(status.platform, "linux");
        assert!(
            status.audio.is_none()
                && status.web.is_none()
                && status.web_password.is_none()
                && status.guest_direct_p2p.is_none()
        );
        assert!(status.media_inside_tailscale.is_some());
        for request in [
            setting(HostSetting::Audio, true),
            setting(HostSetting::Web, true),
            setting(HostSetting::GuestDirectP2p, true),
            setting(HostSetting::Elevated, true),
            Request::WebPasswordClear,
            Request::AllowFirewall,
        ] {
            assert_eq!(stand_in.answer(&request), refused(), "{request:?}");
        }
    }

    fn startup(stand_in: &mut StandInHost) -> SignInStartup {
        status(stand_in).sign_in_startup
    }

    /// Sign-in startup turns on with a start of the host, which it brings back if none runs,
    /// and turns off leaving the host as it is.
    #[test]
    fn sign_in_startup_starts_the_host_and_is_removed_without_stopping_it() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let ok = Answer::Hosting { fault: None };
        assert_eq!(stand_in.answer(&stop()), ok);
        let turn_on = host(HostAction::SignInStartup {
            flags: StartFlags::default(),
            elevated: None,
        });
        assert_eq!(stand_in.answer(&turn_on), ok);
        assert_eq!(startup(&mut stand_in), SignInStartup::On);
        assert!(is_running(&status(&mut stand_in).host));
        assert_eq!(stand_in.answer(&host(HostAction::RemoveSignInStartup)), ok);
        assert_eq!(startup(&mut stand_in), SignInStartup::Off);
        assert!(is_running(&status(&mut stand_in).host));
    }

    fn password(stand_in: &mut StandInHost) -> WebPasswordState {
        status(stand_in).web_password.expect("a password state")
    }

    /// No connection password is set at first; setting one keeps nothing of it but that it is
    /// set, clearing it unsets it, and a reset of its tries is answered.
    #[test]
    fn the_connection_password_is_set_cleared_and_its_tries_reset() {
        let mut stand_in = on(Platform::Windows, StandIn::Works);
        let unset = password(&mut stand_in);
        assert!(!unset.set && !unset.line.is_empty());
        let set = Request::WebPassword {
            password: Secret::new("typed-secret"),
        };
        assert_eq!(stand_in.answer(&set), done_ok());
        let now = password(&mut stand_in);
        assert!(now.set && now.line != unset.line);
        assert!(!format!("{:?}", status(&mut stand_in)).contains("typed-secret"));
        assert_eq!(quick(&mut stand_in).web_password, Some(now));
        assert_eq!(
            stand_in.answer(&Request::WebPasswordResetAttempts),
            done_ok()
        );
        assert_eq!(stand_in.answer(&Request::WebPasswordClear), done_ok());
        assert_eq!(password(&mut stand_in), unset);
    }

    /// Windows runs with administrator rights saved off, turned by a setting that a running host
    /// does not follow until it starts again, and with its firewall rules not yet in place until
    /// they are allowed; the other platforms have neither.
    #[test]
    fn windows_has_elevation_and_a_firewall_the_others_lack() {
        let mut stand_in = on(Platform::Windows, StandIn::Works);
        let first = status(&mut stand_in);
        assert_eq!(saved(&first.elevated), Some(false));
        let firewall = first.firewall.expect("a firewall state");
        assert!(!firewall.in_place && firewall.lines.len() == 1);
        assert_eq!(
            took(&mut stand_in, setting(HostSetting::Elevated, true)),
            HostTook::NotFollowed
        );
        assert_eq!(saved(&quick(&mut stand_in).elevated), Some(true));
        stand_in.answer(&stop());
        stand_in.answer(&background());
        assert_eq!(
            took(&mut stand_in, setting(HostSetting::Elevated, true)),
            HostTook::Confirmed
        );
        assert_eq!(stand_in.answer(&Request::AllowFirewall), done_ok());
        assert!(status(&mut stand_in).firewall.expect("a firewall").in_place);

        for platform in [Platform::Macos, Platform::Linux] {
            let other = status(&mut on(platform, StandIn::Works));
            assert!(other.elevated.is_none() && other.firewall.is_none());
        }
    }

    fn permissions(stand_in: &mut StandInHost) -> Option<HostPermissions> {
        match status(stand_in).host {
            HostState::Running(running) => running.permissions,
            other => panic!("{other:?}"),
        }
    }

    /// A Mac's running host reports Screen Recording and Accessibility granted, and
    /// `needs-permission` reports Screen Recording not granted; Allow is answered as the bridge
    /// answers a host that showed its window, and only a Mac with a running host has one to show.
    /// A host of another platform reports no permissions and refuses Allow.
    #[test]
    fn a_mac_host_reports_its_permissions() {
        let mut granted = on(Platform::Macos, StandIn::Works);
        assert_eq!(
            permissions(&mut granted),
            Some(HostPermissions {
                screen_recording: Grant::Granted,
                accessibility: Grant::Granted
            })
        );
        let mut lacking = on(Platform::Macos, StandIn::NeedsPermission);
        let lacks = permissions(&mut lacking).expect("permissions");
        assert_eq!(lacks.screen_recording, Grant::NotGranted);
        assert_eq!(lacks.accessibility, Grant::Granted);
        let setup = host(HostAction::PermissionSetup);
        assert_eq!(lacking.answer(&setup), Answer::Hosting { fault: None });
        lacking.answer(&stop());
        assert_eq!(
            lacking.answer(&setup),
            Answer::Hosting {
                fault: Some(HostFault::ChangeFailed)
            }
        );
        for platform in [Platform::Windows, Platform::Linux] {
            for kind in [StandIn::Works, StandIn::NeedsPermission] {
                let mut other = on(platform, kind);
                assert_eq!(permissions(&mut other), None, "{platform:?} {kind:?}");
                assert_eq!(other.answer(&setup), refused(), "{platform:?} {kind:?}");
            }
        }
    }

    /// While it hosts, one line says so and one says Tailscale runs; stopped, the host's is
    /// gone.
    #[test]
    fn one_line_says_the_host_is_hosting_and_one_says_tailscale_runs() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let hosting = status(&mut stand_in);
        assert_eq!(hosting.host_lines.len(), 1);
        assert_eq!(quick(&mut stand_in).host_lines, hosting.host_lines);
        assert!(hosting.tailscale.found && hosting.tailscale.running);
        assert_eq!(hosting.tailscale.lines.len(), 1);
        stand_in.answer(&stop());
        assert!(status(&mut stand_in).host_lines.is_empty());
    }

    fn pairings(stand_in: &mut StandInHost) -> Vec<Pairing> {
        match stand_in.answer(&Request::Pairings) {
            Answer::Pairings(list) => list.pairings,
            other => panic!("not pairings: {other:?}"),
        }
    }

    fn by_status<'a>(rows: &'a [Pairing], status: &str) -> Vec<&'a Pairing> {
        rows.iter().filter(|row| row.status == status).collect()
    }

    fn joinable_host(rows: &[Pairing]) -> String {
        rows.iter()
            .find(|row| row.relationship == "joinable_host")
            .expect("a host this computer joins")
            .id
            .clone()
    }

    /// Three placeholder pairings are saved: a device that joins this computer, a host this
    /// computer joins and one still pending, on documentation addresses where they have one.
    #[test]
    fn three_placeholder_pairings_are_saved() {
        let rows = pairings(&mut StandInHost::new(StandIn::Works));
        assert_eq!(rows.len(), 3);
        let hosts: Vec<_> = rows
            .iter()
            .filter(|row| row.relationship == "joinable_host")
            .collect();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].status, "paired");
        assert_eq!(by_status(&rows, "pending").len(), 1);
        assert!(
            rows.iter()
                .filter(|row| row.relationship == "controls_this_computer")
                .any(|row| row.status == "paired")
        );
        for row in &rows {
            assert!(row.label.contains("Placeholder"), "{row:?}");
            if let Some(address) = &row.address {
                assert!(address.starts_with("192.0.2."), "{address}");
            }
        }
    }

    /// Forgetting a pairing lists it as forgotten, which the hub hides; forgetting it again says
    /// it is gone, and one that was never saved is refused.
    #[test]
    fn a_forgotten_pairing_is_listed_as_forgotten_and_cannot_be_forgotten_again() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let id = pairings(&mut stand_in)[0].id.clone();
        let forget = |id: &str| Request::PairingForget { id: id.to_owned() };
        assert_eq!(stand_in.answer(&forget(&id)), done_ok());
        let rows = pairings(&mut stand_in);
        assert_eq!(by_status(&rows, "forgotten").len(), 1);
        assert_eq!(by_status(&rows, "forgotten")[0].id, id);
        assert_eq!(
            stand_in.answer(&forget(&id)),
            Answer::Done(Done {
                ok: false,
                lines: vec![rdx_words::app_bridge::PAIRING_GONE.to_owned()]
            })
        );
        assert_eq!(stand_in.answer(&forget("elsewhere")), refused());
    }

    /// A name typed for a pairing is its label; clearing it restores the placeholder name,
    /// marked as one nobody typed here. A blank name, and one for an unknown pairing, are
    /// refused.
    #[test]
    fn a_pairing_is_renamed_and_its_placeholder_name_restored() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let first = pairings(&mut stand_in)[0].clone();
        let name = |name: Option<&str>, id: &str| Request::PairingName {
            id: id.to_owned(),
            name: name.map(str::to_owned),
        };
        assert_eq!(
            stand_in.answer(&name(Some("Typed name"), &first.id)),
            done_ok()
        );
        let renamed = pairings(&mut stand_in)[0].clone();
        assert_eq!(renamed.label, "Typed name");
        assert_eq!(renamed.name.as_deref(), Some("Typed name"));
        assert!(renamed.is_typed_name);
        assert_eq!(stand_in.answer(&name(None, &first.id)), done_ok());
        let restored = pairings(&mut stand_in)[0].clone();
        assert!(restored.name.is_none() && !restored.is_typed_name);
        assert!(restored.label.starts_with('~') && restored.label.contains("Placeholder"));
        assert_eq!(stand_in.answer(&name(Some("  "), &first.id)), refused());
        assert_eq!(
            stand_in.answer(&name(Some("Typed"), "elsewhere")),
            refused()
        );
    }

    /// A machine's quality can be reset and its RDX checked or updated, each answered in one
    /// line of its own and the same whichever machine the request names (a Computers row's
    /// machine is not one of the placeholder pairings).
    #[test]
    fn any_machine_can_be_reset_checked_and_updated() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let rows = pairings(&mut stand_in);
        let one_line = |answer: Answer| match answer {
            Answer::Done(Done { ok: true, lines }) if lines.len() == 1 => lines[0].clone(),
            other => panic!("not one line: {other:?}"),
        };
        let mut machines = vec!["elsewhere".to_owned()];
        machines.extend(rows.iter().map(|row| row.id.clone()));
        let (mut resets, mut checks, mut updates) = (Vec::new(), Vec::new(), Vec::new());
        for machine in machines {
            resets.push(one_line(stand_in.answer(&Request::QualityReset {
                device: machine.clone(),
            })));
            checks.push(one_line(stand_in.answer(&Request::RemoteUpdate {
                machine: machine.clone(),
                check: true,
            })));
            updates.push(one_line(stand_in.answer(&Request::RemoteUpdate {
                machine,
                check: false,
            })));
        }
        for (reset, (check, update)) in resets.iter().zip(checks.iter().zip(&updates)) {
            assert!(reset != check && check != update && reset != update);
        }
        assert!(resets.iter().all(|line| line == &resets[0]));
        assert!(checks.iter().all(|line| line == &checks[0]));
        assert!(updates.iter().all(|line| line == &updates[0]));
    }

    /// The access list names a neutral rule and two placeholder devices, one granted and one
    /// not, the rule following whether a host runs; its snippet and a reset of the pairing
    /// attempts are answered.
    #[test]
    fn the_access_list_has_a_granted_and_a_refused_device() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        let list = |stand_in: &mut StandInHost| match stand_in.answer(&Request::AccessList) {
            Answer::AccessList(list) => list,
            other => panic!("not an access list: {other:?}"),
        };
        let running = list(&mut stand_in);
        assert_eq!(running.rule, AccessRule::GrantedOnly);
        assert!(running.unread.is_none() && !running.refused_unreadable);
        let grants: Vec<_> = running.devices.iter().map(|device| device.grant).collect();
        assert_eq!(grants, [AccessGrant::Granted, AccessGrant::NotGranted]);
        for device in &running.devices {
            let name = device.name.as_deref().unwrap_or_default();
            assert!(name.contains("Placeholder"), "{name}");
        }
        stand_in.answer(&stop());
        assert_eq!(list(&mut stand_in).rule, AccessRule::NoHost);
        let snippet = stand_in.answer(&Request::AccessSnippet {
            devices: Vec::new(),
            all: false,
        });
        match snippet {
            Answer::Done(Done { ok: true, lines }) => assert!(lines.len() >= 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(stand_in.answer(&Request::ResetAttempts), done_ok());
    }

    /// `pc-fails` refuses every change the This PC page makes, in a sentence of its own that
    /// changes nothing, while the status and the lists still read.
    #[test]
    fn pc_fails_refuses_every_change_of_the_page_and_still_reads() {
        let mut stand_in = on(Platform::Windows, StandIn::PcFails);
        let rows = pairings(&mut stand_in);
        let (id, host_id) = (rows[0].id.clone(), joinable_host(&rows));
        let failed = Answer::Refused {
            sentence: rdx_words::interface::STAND_IN_CHANGE_FAILED.to_owned(),
        };
        let before = status(&mut stand_in);
        for request in [
            setting(HostSetting::Lan, true),
            setting(HostSetting::Audio, true),
            setting(HostSetting::MediaInsideTailscale, true),
            setting(HostSetting::Web, true),
            setting(HostSetting::GuestDirectP2p, true),
            setting(HostSetting::Elevated, true),
            Request::WebPassword {
                password: Secret::new("typed-secret"),
            },
            Request::WebPasswordClear,
            Request::WebPasswordResetAttempts,
            Request::AllowFirewall,
            Request::InstallVirtualMic,
            Request::UninstallVirtualMic,
            Request::PairingForget { id: id.clone() },
            Request::PairingName {
                id,
                name: Some("Typed".to_owned()),
            },
            Request::QualityReset {
                device: host_id.clone(),
            },
            Request::RemoteUpdate {
                machine: host_id,
                check: false,
            },
            Request::ResetAttempts,
            Request::AccessSnippet {
                devices: Vec::new(),
                all: true,
            },
        ] {
            assert_eq!(stand_in.answer(&request), failed, "{request:?}");
        }
        assert_eq!(status(&mut stand_in), before);
        let after = pairings(&mut stand_in);
        assert_eq!(after.len(), 3);
        assert!(by_status(&after, "forgotten").is_empty());
        assert!(matches!(
            stand_in.answer(&Request::AccessList),
            Answer::AccessList(_)
        ));
    }

    /// Every change of the page takes about a second, so its progress can be seen; the reads,
    /// and RDX Host's permission window, do not wait.
    #[test]
    fn a_change_of_the_page_takes_a_moment_and_a_read_does_not() {
        let changes = [
            setting(HostSetting::Lan, true),
            Request::WebPassword {
                password: Secret::new("typed-secret"),
            },
            Request::WebPasswordClear,
            Request::WebPasswordResetAttempts,
            Request::AllowFirewall,
            Request::InstallVirtualMic,
            Request::UninstallVirtualMic,
            Request::PairingForget { id: "x".to_owned() },
            Request::PairingName {
                id: "x".to_owned(),
                name: None,
            },
            Request::QualityReset {
                device: "x".to_owned(),
            },
            Request::RemoteUpdate {
                machine: "x".to_owned(),
                check: true,
            },
            Request::ResetAttempts,
            Request::AccessSnippet {
                devices: Vec::new(),
                all: false,
            },
            host(HostAction::RemoveSignInStartup),
        ];
        for change in changes {
            assert!(
                StandInHost::takes(&change) >= Duration::from_secs(1),
                "{change:?}"
            );
        }
        for read in [
            Request::Pairings,
            Request::AccessList,
            Request::QuickStatus {
                sign_in_startup: SignInStartup::Off,
            },
            host(HostAction::PermissionSetup),
        ] {
            assert_eq!(StandInHost::takes(&read), Duration::ZERO, "{read:?}");
        }
    }

    /// A pairing code is offered while the host runs, in the host's `XXXX-XXXX` form and its
    /// alphabet, and counts as shown; with no host running it is refused.
    #[test]
    fn a_pairing_code_is_offered_while_the_host_runs() {
        let bridge = bridge(StandIn::Works);
        let offer = bridge.pairing_code().expect("an offer");
        let Answer::PairingCode(code) = offer.answer().clone() else {
            panic!("no code: {:?}", offer.answer());
        };
        let (front, back) = code.code.split_once('-').expect("a hyphen");
        assert_eq!((front.len(), back.len()), (4, 4));
        assert!(
            front
                .bytes()
                .chain(back.bytes())
                .all(|byte| rdx_devices::code_entry::ALPHABET.contains(&byte)),
            "{}",
            code.code
        );
        assert!(code.expires_in_secs > 0 && code.invitation.is_none());
        assert!(offer.shown());

        bridge.0.lock().unwrap().answer(&stop());
        let none = bridge.pairing_code().expect("an offer");
        assert_eq!(none.answer(), &refused());
        assert!(!none.shown());
    }

    /// The Settings page's two asks are acted out: this computer decodes H.264 and HEVC, and a
    /// reset of every device's quality goes through, a moment later, saying nothing of its own.
    #[test]
    fn the_settings_asks_are_answered() {
        let mut stand_in = StandInHost::new(StandIn::Works);
        assert_eq!(
            stand_in.answer(&Request::DecodableCodecs),
            Answer::DecodableCodecs { decodable: 0b011 }
        );
        assert_eq!(stand_in.answer(&Request::QualityResetAll), done_ok());
        assert_eq!(StandInHost::takes(&Request::QualityResetAll), LINK_TAKES);
    }

    fn listed(stand_in: &mut StandInHost) -> Vec<GuestLinkRow> {
        match stand_in.answer(&Request::GuestLinks) {
            Answer::GuestLinks(links) => links.links,
            other => panic!("not a list: {other:?}"),
        }
    }

    fn bridge(kind: StandIn) -> StandInBridge {
        StandInBridge(Arc::new(Mutex::new(StandInHost::new(kind))))
    }

    fn rows_of(bridge: &StandInBridge) -> Vec<(String, String, bool)> {
        let mut host = bridge.0.lock().unwrap();
        listed(&mut host)
            .into_iter()
            .map(|row| (row.computer, row.status, row.is_live))
            .collect()
    }

    /// The guest kinds start signed in as the stand-in's email, on a host that may mint links
    /// and a plan that has them; `guests` lists one live link and two that are not, on
    /// placeholder computers, and `no-guests` lists none.
    #[test]
    fn the_guest_kinds_start_signed_in_with_their_links() {
        let mut guests = StandInHost::new(StandIn::Guests);
        let status = status(&mut guests);
        assert_eq!(status.account.email.as_deref(), Some(EMAIL));
        assert!(status.can_mint_guest_links);
        let Answer::AccountPlan(plan) = guests.answer(&Request::AccountPlan) else {
            panic!("no plan");
        };
        assert!(
            plan.features.iter().any(|feature| {
                feature.feature == PremiumFeature::GuestLinks && feature.unlocked
            })
        );
        let rows = listed(&mut guests);
        let words: Vec<(&str, bool)> = rows
            .iter()
            .map(|row| (row.status.as_str(), row.is_live))
            .collect();
        assert_eq!(
            words,
            [("Active", true), ("Expired", false), ("Revoked", false)]
        );
        assert!(rows.iter().all(|row| row.computer.starts_with("Stand-in ")));
        assert!(listed(&mut StandInHost::new(StandIn::NoGuests)).is_empty());
        assert!(!status_of(StandIn::Works).can_mint_guest_links);
    }

    fn status_of(kind: StandIn) -> Status {
        status(&mut StandInHost::new(kind))
    }

    /// A guest link says its note, is live a moment later on the stand-in's address and listed
    /// as active, and once turned off ends well and is listed as ended.
    #[test]
    fn a_link_is_live_after_its_note_and_listed_as_ended_once_turned_off() {
        let bridge = bridge(StandIn::NoGuests);
        let mut link = bridge
            .guest(Some(3_600), true, false, false)
            .expect("a link");
        let stop = link.stopper().expect("its stop");
        assert!(matches!(link.next_event(), Some(GuestEvent::Note { .. })));
        assert_eq!(
            link.next_event(),
            Some(GuestEvent::Ready {
                url: LINK_URL.to_owned()
            })
        );
        assert!(LINK_URL.starts_with("https://relay.example.com/"));
        assert_eq!(
            rows_of(&bridge),
            [(THIS_COMPUTER.to_owned(), "Active".to_owned(), true)]
        );
        stop.stop();
        assert_eq!(
            link.next_event(),
            Some(GuestEvent::Ended {
                ok: true,
                line: None
            })
        );
        assert_eq!(link.next_event(), None);
        assert_eq!(
            rows_of(&bridge),
            [(THIS_COMPUTER.to_owned(), "Ended".to_owned(), false)]
        );
    }

    /// A revoke takes a moment and lists that link as revoked; one of a link it does not list
    /// is refused.
    #[test]
    fn a_revoke_lists_the_link_as_revoked() {
        let mut guests = StandInHost::new(StandIn::Guests);
        let revoke = |id: &str| Request::GuestRevoke { id: id.to_owned() };
        assert!(StandInHost::takes(&revoke("stand-in-1")) >= Duration::from_secs(1));
        assert_eq!(guests.answer(&revoke("stand-in-1")), done_ok());
        let first = &listed(&mut guests)[0];
        assert_eq!((first.status.as_str(), first.is_live), ("Revoked", false));
        assert_eq!(guests.answer(&revoke("elsewhere")), refused());
    }

    /// What the stand-in's host reports of the two permissions, by the full read and by the
    /// quick one, which must say the same.
    fn reported(stand_in: &mut StandInHost) -> Option<HostPermissions> {
        let running = |host: HostState| match host {
            HostState::Running(running) => running.permissions,
            other => panic!("not running: {other:?}"),
        };
        let full = running(status(stand_in).host);
        assert_eq!(running(quick(stand_in).host), full);
        full
    }

    fn both(grant: Grant) -> Option<HostPermissions> {
        Some(HostPermissions {
            screen_recording: grant,
            accessibility: grant,
        })
    }

    fn permission_setup() -> Request {
        host(HostAction::PermissionSetup)
    }

    /// `permissions` runs a host that reports both permissions not allowed. RDX Host's window
    /// (Allow) is answered done and changes nothing yet; macOS applies the grant only once the
    /// host starts again, so a restart after it reports both allowed and a restart without it
    /// reports them not allowed.
    #[test]
    fn a_grant_shows_only_once_the_host_starts_again_after_rdx_host_asked() {
        let ok = Answer::Hosting { fault: None };
        let mut asked = StandInHost::new(StandIn::Permissions);
        assert_eq!(reported(&mut asked), both(Grant::NotGranted));
        assert_eq!(asked.answer(&permission_setup()), ok);
        assert_eq!(reported(&mut asked), both(Grant::NotGranted));
        assert_eq!(asked.answer(&stop()), ok);
        assert_eq!(asked.answer(&background()), ok);
        assert_eq!(reported(&mut asked), both(Grant::Granted));

        let mut not_asked = StandInHost::new(StandIn::Permissions);
        assert_eq!(not_asked.answer(&stop()), ok);
        assert_eq!(not_asked.answer(&background()), ok);
        assert_eq!(reported(&mut not_asked), both(Grant::NotGranted));
    }

    /// `permissions-unknown` runs a host that reports both permissions unknown, whatever is
    /// asked of it. (What the other kinds report is `a_mac_host_reports_its_permissions`'.)
    #[test]
    fn permissions_unknown_reports_both_unknown_whatever_is_asked() {
        let mut unknown = StandInHost::new(StandIn::PermissionsUnknown);
        assert_eq!(reported(&mut unknown), both(Grant::Unknown));
        assert_eq!(
            unknown.answer(&permission_setup()),
            Answer::Hosting { fault: None }
        );
        unknown.answer(&stop());
        unknown.answer(&background());
        assert_eq!(reported(&mut unknown), both(Grant::Unknown));
    }

    /// `guest-fails` ends every link as it starts, in its own sentence; a kind without guest
    /// links refuses them in the stand-in's.
    #[test]
    fn a_link_the_stand_in_cannot_make_ends_as_it_starts() {
        for (kind, line) in [
            (
                StandIn::GuestFails,
                rdx_words::interface::STAND_IN_GUEST_FAILED,
            ),
            (StandIn::Works, rdx_words::interface::STAND_IN_REFUSED),
        ] {
            let mut link = bridge(kind)
                .guest(None, false, false, false)
                .expect("a link");
            assert_eq!(link.next_event(), Some(ended(false, line)), "{kind:?}");
            assert_eq!(link.next_event(), None, "{kind:?}");
        }
    }

    /// Stand-in Remote Microphone install/remove take a moment (so live progress renders), flip
    /// driver state between NotInstalled and Ready on macOS (while Linux starts Ready and Windows
    /// omits host microphone support), toggle HostSetting::Mic, and refuse guest links requesting
    /// mic without control.
    #[test]
    fn virtual_mic_install_remove_host_toggle_and_guest_mic_guard() {
        assert!(StandInHost::takes(&Request::InstallVirtualMic) >= Duration::from_secs(1));
        assert!(StandInHost::takes(&Request::UninstallVirtualMic) >= Duration::from_secs(1));

        let mut mac = on(Platform::Macos, StandIn::Works);
        assert_eq!(
            status(&mut mac).virtual_mic.map(|m| m.state),
            Some(VirtualMicDoctorState::NotInstalled)
        );
        assert_eq!(mac.answer(&Request::InstallVirtualMic), done_ok());
        assert_eq!(
            status(&mut mac).virtual_mic.map(|m| m.state),
            Some(VirtualMicDoctorState::Ready)
        );
        assert_eq!(
            quick(&mut mac).virtual_mic.map(|m| m.state),
            Some(VirtualMicDoctorState::Ready)
        );
        assert_eq!(mac.answer(&Request::UninstallVirtualMic), done_ok());
        assert_eq!(
            status(&mut mac).virtual_mic.map(|m| m.state),
            Some(VirtualMicDoctorState::NotInstalled)
        );

        assert_eq!(
            took(&mut mac, setting(HostSetting::Mic, true)),
            HostTook::Confirmed
        );
        assert_eq!(saved(&status(&mut mac).host_mic), Some(true));
        assert_eq!(saved(&quick(&mut mac).host_mic), Some(true));
        assert_eq!(
            status(&mut mac).virtual_mic.and_then(|m| m.setting_on),
            Some(true)
        );

        let mut linux = on(Platform::Linux, StandIn::Works);
        assert_eq!(
            status(&mut linux).virtual_mic.map(|m| m.state),
            Some(VirtualMicDoctorState::Ready)
        );

        let mut windows = on(Platform::Windows, StandIn::Works);
        assert_eq!(status(&mut windows).virtual_mic, None);
        assert_eq!(status(&mut windows).host_mic, None);
        assert_eq!(quick(&mut windows).virtual_mic, None);
        assert_eq!(quick(&mut windows).host_mic, None);
        for request in [
            Request::InstallVirtualMic,
            Request::UninstallVirtualMic,
            setting(HostSetting::Mic, true),
        ] {
            assert_eq!(windows.answer(&request), refused(), "{request:?}");
        }

        let guests = bridge(StandIn::NoGuests);
        let mut refused_link = guests.guest(Some(600), false, false, true).expect("a link");
        assert_eq!(
            refused_link.next_event(),
            Some(ended(false, rdx_words::mic::MIC_GUEST_DISALLOWED))
        );
        assert_eq!(refused_link.next_event(), None);
    }
}
