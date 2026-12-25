//! Development faults: `--fault <kind>`, taken only by a build with the `development` feature, so
//! the real skeleton, Still Loading, a failed list, an empty list, a join that could not start,
//! a join whose helper stopped unsaid, the hub's pages waiting, failing or finding no `rdx`, the
//! ask for a pairing code waiting or failing alone, the pairing sheet's Working face, a pairing
//! that could not begin, a preference or a viewer setting that could not be saved, a copy with
//! no viewer settings folder, every state of the Settings page's Restart Hosting and of the Guest
//! Links page (on a stand-in host), the Mac's permission states (on a stand-in host) and macOS's
//! Local Network answer, a device sheet's app browser (on stand-in apps), a name that could
//! not be saved, how the hand-off of a pasted guest link ends, the updater's checks, update
//! and timer, and a launch that crashes before any window (the RDX app's launch alert, issue
//! #722) can be seen and walked through on purpose (`apps/interface/README.md`). A build
//! without the feature has no fault:
//! every question here answers "none", and `--fault` is an unknown argument.

use rdx_viewer_core::facade::{HostAppList, LocalNetworkAccess};

/// The faults a launch asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    #[cfg(feature = "development")]
    list_slow_ms: Option<u64>,
    #[cfg(feature = "development")]
    is_list_failed: bool,
    #[cfg(feature = "development")]
    is_list_empty: bool,
    #[cfg(feature = "development")]
    is_connect_spawn: bool,
    #[cfg(feature = "development")]
    is_connect_bridge: bool,
    #[cfg(feature = "development")]
    hub_slow_ms: Option<u64>,
    #[cfg(feature = "development")]
    is_hub_failed: bool,
    #[cfg(feature = "development")]
    hub_code_slow_ms: Option<u64>,
    #[cfg(feature = "development")]
    is_hub_code_failed: bool,
    #[cfg(feature = "development")]
    pairing_hold_ms: Option<u64>,
    #[cfg(feature = "development")]
    is_pairing_not_started: bool,
    #[cfg(feature = "development")]
    is_prefs_save_failed: bool,
    #[cfg(feature = "development")]
    is_viewer_settings_save_failed: bool,
    #[cfg(feature = "development")]
    is_viewer_settings_none: bool,
    #[cfg(feature = "development")]
    host_standin: Option<StandIn>,
    #[cfg(feature = "development")]
    local_network: Option<LocalNetworkAccess>,
    #[cfg(feature = "development")]
    apps_standin: Option<AppsStandIn>,
    #[cfg(feature = "development")]
    is_rename_failed: bool,
    #[cfg(feature = "development")]
    guest_open: Option<GuestOpenOutcome>,
    #[cfg(feature = "development")]
    update_check: Option<UpdateCheckOutcome>,
    #[cfg(feature = "development")]
    update_install: Option<UpdateInstallFault>,
    #[cfg(feature = "development")]
    update_timer: Option<(u64, u64)>,
    #[cfg(feature = "development")]
    is_launch_panic: bool,
}

/// `update-check:<outcome>` (`available`, `up-to-date`, `failed`): what every check
/// for a newer build answers, about 1.5 s after it starts, in place of running the updater.
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    /// A newer build is published.
    Available,
    /// Nothing newer.
    UpToDate,
    /// The check could not complete.
    Failed,
}

/// `update-install:<outcome>` (`updated`, `failed`): what the update answers, about 1.5 s after
/// it starts, in place of asking `rdx`. (`update-install:real` asks `rdx` after all.)
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateInstallOutcome {
    Updated,
    Failed,
}

/// What `update-install:` names: a stand-in's outcome, or `real`, the one way the update asks
/// the trusted `rdx` while a stand-in check made the offer.
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateInstallFault {
    StandIn(UpdateInstallOutcome),
    Real,
}

/// `apps-standin[:none|:more]`: what a device sheet's app browser is answered in place of the
/// host, which is not asked.
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppsStandIn {
    /// A few placeholder apps, running and installed.
    Listed,
    /// No app, with the core's sentence for a host that lists none.
    None,
    /// The placeholder apps, and the host has more than it listed.
    More,
}

/// `guest-open:<outcome>` (`handed`, `app-missing`, `not-handed`): how the hand-off of
/// a pasted guest link ends, about 1.5 s after an accepted link is pasted, in place of running
/// the hand-off. The clipboard read and the core's check of the link stay real.
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestOpenOutcome {
    /// The RDX app took the link.
    Handed,
    /// No RDX app that opens a guest link can be had.
    AppMissing,
    /// The app was found and the link could not be handed to it.
    NotHanded,
}

/// `host-standin[:<kind>]` (`stop-fails`, `start-fails`, `guests`, `no-guests`, `guest-fails`,
/// `needs-permission`, `pc-fails`, `permissions`, `permissions-unknown`, `sign-in-fails`,
/// `account-fails`): the hub's pages ask a stand-in host instead of `rdx`, which starts no
/// program and reaches no real host (`crate::hub`'s stand-in).
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandIn {
    /// Every hosting change it acts out goes through.
    Works,
    /// Its stop answers with a hosting fault, and its host keeps running.
    StopFails,
    /// Its start answers with a hosting fault, and its host stays stopped.
    StartFails,
    /// Signed in, on a plan with guest links, with three links listed (one live), and a guest
    /// link it acts out.
    Guests,
    /// The same with no link listed.
    NoGuests,
    /// The same as `Guests`, but every guest link it is asked for fails as it starts.
    GuestFails,
    /// A Mac's running host reports Screen Recording as not granted, so the This PC page shows
    /// Allow and Restart Hosting.
    NeedsPermission,
    /// Every change the This PC page makes (a setting, the connection password, the firewall,
    /// a pairing, a quality reset, a remote update, the pairing attempts, the access snippet)
    /// is refused in one sentence; the status and the lists still read.
    PcFails,
    /// Its host reports Screen Recording and Accessibility not allowed until RDX Host has been
    /// asked for its permission window and the host starts again.
    Permissions,
    /// Its host reports both permissions unknown.
    PermissionsUnknown,
    /// Signed out, and a sign-in is refused as a wrong code, so the account stays signed out.
    SignInFails,
    /// Signed in, and a sign-out or a revoke of a signed-in device is refused, so the account
    /// stays signed in with its devices.
    AccountFails,
}

#[cfg(feature = "development")]
impl StandIn {
    /// Whether the stand-in acts out guest links, signed in on a plan that has them.
    pub fn has_guests(self) -> bool {
        matches!(self, Self::Guests | Self::NoGuests | Self::GuestFails)
    }

    /// Whether it is one of the permission kinds, whose host reports both permissions alike,
    /// as RDX Host's window and a start again leave them (the other kinds report a Mac's host
    /// as granted, or `NeedsPermission`'s as lacking Screen Recording).
    pub fn has_permissions(self) -> bool {
        matches!(self, Self::Permissions | Self::PermissionsUnknown)
    }
}

#[cfg(feature = "development")]
impl Faults {
    /// `list-slow:<ms>`: the directory's wakes are not read until this long after launch.
    pub fn list_slow_ms(&self) -> Option<u64> {
        self.list_slow_ms
    }

    /// `list-failed`: every read of the directory counts as failed, with no rows.
    pub fn is_list_failed(&self) -> bool {
        self.is_list_failed
    }

    /// `list-empty`: a read that finished counts as having found nothing.
    pub fn is_list_empty(&self) -> bool {
        self.is_list_empty
    }

    /// `connect-spawn`: every connect asks for a program that cannot exist, so the part that
    /// connects cannot be started. It wins over `connect-bridge`.
    pub fn is_connect_spawn(&self) -> bool {
        self.is_connect_spawn
    }

    /// `connect-bridge`: every connect asks the interface's own program, which starts and ends
    /// having said nothing, as a part that connects and stops before it says how it went.
    pub fn is_connect_bridge(&self) -> bool {
        self.is_connect_bridge
    }

    /// `hub-slow:<ms>`: each job of the hub's pages that asks `rdx` waits this long first.
    pub fn hub_slow_ms(&self) -> Option<u64> {
        self.hub_slow_ms
    }

    /// `hub-failed`: every job of the hub's pages answers as a failed operational call.
    pub fn is_hub_failed(&self) -> bool {
        self.is_hub_failed
    }

    /// `hub-code-slow:<ms>`: the ask for a pairing code waits this long first, after any
    /// `hub-slow`. The status read and every other job are not slowed.
    pub fn hub_code_slow_ms(&self) -> Option<u64> {
        self.hub_code_slow_ms
    }

    /// `hub-code-failed`: the ask for a pairing code answers as a bridge that failed, so no
    /// code is made. The status read and every other job are asked as usual.
    pub fn is_hub_code_failed(&self) -> bool {
        self.is_hub_code_failed
    }

    /// `pairing-hold:<ms>`: the pairing sheet shows Pairing for at least this long after the
    /// core says it, then what the core said meanwhile, in order.
    pub fn pairing_hold_ms(&self) -> Option<u64> {
        self.pairing_hold_ms
    }

    /// `pairing-not-started`: every pairing is refused as it begins, as one the core could
    /// not begin, without asking the core.
    pub fn is_pairing_not_started(&self) -> bool {
        self.is_pairing_not_started
    }

    /// `prefs-save-failed`: every preference save is reported failed, and none touches the
    /// store, so the Settings page's "couldn't be saved" line can be seen.
    pub fn is_prefs_save_failed(&self) -> bool {
        self.is_prefs_save_failed
    }

    /// `viewer-settings-save-failed`: every save of the viewer's settings answers not saved and
    /// writes nothing, so the Settings page's "not saved" line can be seen.
    pub fn is_viewer_settings_save_failed(&self) -> bool {
        self.is_viewer_settings_save_failed
    }

    /// `viewer-settings-none`: the Settings page finds no settings folder, as under
    /// `RDX_STATE_DIR`, and says the viewer's settings can't be changed.
    pub fn is_viewer_settings_none(&self) -> bool {
        self.is_viewer_settings_none
    }

    /// `host-standin`: the hub's pages ask the stand-in host of this kind, never `rdx`.
    pub fn host_standin(&self) -> Option<StandIn> {
        self.host_standin
    }

    /// `local-network:<denied|unanswered>`: the directory's alert is macOS's answer, in the
    /// core's words, so the banner and the Welcome's Network step show it without changing
    /// macOS.
    pub fn local_network(&self) -> Option<LocalNetworkAccess> {
        self.local_network
    }

    /// `apps-standin`: the fixed answer a device sheet's app browser takes in place of asking
    /// the host. Its apps are made up (`com.example.*`), so streaming one is refused at the row
    /// unless `connect-spawn` or `connect-bridge` keeps the join from any host.
    pub fn apps_standin(&self) -> Option<HostAppList> {
        self.apps_standin.map(standin_apps)
    }

    /// `rename-fails`: every save of a name given on this computer (Done, Reset Name) is
    /// refused with the core's not-saved sentence, and nothing is written.
    pub fn is_rename_failed(&self) -> bool {
        self.is_rename_failed
    }

    /// `guest-open:<outcome>`: Paste Guest Link's hand-off of an accepted link answers as that
    /// outcome would, without asking `rdx`.
    pub fn guest_open(&self) -> Option<GuestOpenOutcome> {
        self.guest_open
    }

    /// `update-check:<outcome>`: every check for a newer build answers as that outcome would,
    /// without asking `rdx`.
    pub fn update_check(&self) -> Option<UpdateCheckOutcome> {
        self.update_check
    }

    /// What the update answers in place of asking `rdx`: `update-install`'s outcome, else
    /// `updated` while `update-check` is given, so an offer a stand-in made never runs a real
    /// update on this computer. None for `update-install:real`, which asks `rdx`.
    pub fn update_install_stand_in(&self) -> Option<UpdateInstallOutcome> {
        match self.update_install {
            Some(UpdateInstallFault::StandIn(outcome)) => Some(outcome),
            Some(UpdateInstallFault::Real) => None,
            None => self.update_check.map(|_| UpdateInstallOutcome::Updated),
        }
    }

    /// `update-timer:<first_ms>:<every_ms>`: the timed checks' first wait and their period.
    pub fn update_timer(&self) -> Option<(u64, u64)> {
        self.update_timer
    }

    /// `launch-panic`: the launch panics before it claims the slot, so no window opens, as an
    /// interface that crashes as it starts. The RDX app's launcher passes it in a development
    /// build whose `RDX_DEVELOPMENT_INTERFACE_FAULT` is `launch-panic`.
    pub fn is_launch_panic(&self) -> bool {
        self.is_launch_panic
    }

    /// Adds the fault `kind` names. A kind given twice, or one this build does not know, is
    /// refused.
    pub fn add(&mut self, kind: &str) -> Result<(), FaultError> {
        let (name, value) = match kind.split_once(':') {
            Some((name, value)) => (name, Some(value)),
            None => (kind, None),
        };
        match (name, value) {
            ("list-slow", Some(ms)) => set_once(&mut self.list_slow_ms, parse_ms(ms)?),
            ("list-failed", None) => set_flag(&mut self.is_list_failed),
            ("list-empty", None) => set_flag(&mut self.is_list_empty),
            ("connect-spawn", None) => set_flag(&mut self.is_connect_spawn),
            ("connect-bridge", None) => set_flag(&mut self.is_connect_bridge),
            ("hub-slow", Some(ms)) => set_once(&mut self.hub_slow_ms, parse_ms(ms)?),
            ("hub-failed", None) => set_flag(&mut self.is_hub_failed),
            ("hub-code-slow", Some(ms)) => set_once(&mut self.hub_code_slow_ms, parse_ms(ms)?),
            ("hub-code-failed", None) => set_flag(&mut self.is_hub_code_failed),
            ("pairing-hold", Some(ms)) => set_once(&mut self.pairing_hold_ms, parse_ms(ms)?),
            ("pairing-not-started", None) => set_flag(&mut self.is_pairing_not_started),
            ("prefs-save-failed", None) => set_flag(&mut self.is_prefs_save_failed),
            ("viewer-settings-save-failed", None) => {
                set_flag(&mut self.is_viewer_settings_save_failed)
            }
            ("viewer-settings-none", None) => set_flag(&mut self.is_viewer_settings_none),
            ("host-standin", value) => set_once(&mut self.host_standin, stand_in(value)?),
            ("local-network", Some(state)) => {
                set_once(&mut self.local_network, local_network(state)?)
            }
            ("apps-standin", value) => set_once(&mut self.apps_standin, apps_stand_in(value)?),
            ("rename-fails", None) => set_flag(&mut self.is_rename_failed),
            ("guest-open", Some(outcome)) => set_once(&mut self.guest_open, guest_open(outcome)?),
            ("update-check", Some(outcome)) => {
                set_once(&mut self.update_check, update_check(outcome)?)
            }
            ("update-install", Some(outcome)) => {
                set_once(&mut self.update_install, update_install(outcome)?)
            }
            ("update-timer", Some(times)) => set_once(&mut self.update_timer, update_timer(times)?),
            ("launch-panic", None) => set_flag(&mut self.is_launch_panic),
            _ => Err(FaultError::Unknown),
        }
    }
}

#[cfg(not(feature = "development"))]
impl Faults {
    pub fn list_slow_ms(&self) -> Option<u64> {
        None
    }

    pub fn is_list_failed(&self) -> bool {
        false
    }

    pub fn is_list_empty(&self) -> bool {
        false
    }

    pub fn is_connect_spawn(&self) -> bool {
        false
    }

    pub fn is_connect_bridge(&self) -> bool {
        false
    }

    pub fn hub_slow_ms(&self) -> Option<u64> {
        None
    }

    pub fn is_hub_failed(&self) -> bool {
        false
    }

    pub fn hub_code_slow_ms(&self) -> Option<u64> {
        None
    }

    pub fn is_hub_code_failed(&self) -> bool {
        false
    }

    pub fn pairing_hold_ms(&self) -> Option<u64> {
        None
    }

    pub fn is_pairing_not_started(&self) -> bool {
        false
    }

    pub fn is_prefs_save_failed(&self) -> bool {
        false
    }

    pub fn is_viewer_settings_save_failed(&self) -> bool {
        false
    }

    pub fn is_viewer_settings_none(&self) -> bool {
        false
    }

    pub fn local_network(&self) -> Option<LocalNetworkAccess> {
        None
    }

    pub fn apps_standin(&self) -> Option<HostAppList> {
        None
    }

    pub fn is_rename_failed(&self) -> bool {
        false
    }

    pub fn update_timer(&self) -> Option<(u64, u64)> {
        None
    }

    pub fn is_launch_panic(&self) -> bool {
        false
    }
}

/// Why a fault was refused.
#[cfg(feature = "development")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultError {
    Unknown,
    Duplicate,
}

#[cfg(feature = "development")]
fn set_once<T>(slot: &mut Option<T>, value: T) -> Result<(), FaultError> {
    if slot.is_some() {
        return Err(FaultError::Duplicate);
    }
    *slot = Some(value);
    Ok(())
}

#[cfg(feature = "development")]
fn set_flag(flag: &mut bool) -> Result<(), FaultError> {
    if *flag {
        return Err(FaultError::Duplicate);
    }
    *flag = true;
    Ok(())
}

/// The stand-in host's kind, from what follows `host-standin`.
#[cfg(feature = "development")]
fn stand_in(value: Option<&str>) -> Result<StandIn, FaultError> {
    match value {
        None => Ok(StandIn::Works),
        Some("stop-fails") => Ok(StandIn::StopFails),
        Some("start-fails") => Ok(StandIn::StartFails),
        Some("guests") => Ok(StandIn::Guests),
        Some("no-guests") => Ok(StandIn::NoGuests),
        Some("guest-fails") => Ok(StandIn::GuestFails),
        Some("needs-permission") => Ok(StandIn::NeedsPermission),
        Some("pc-fails") => Ok(StandIn::PcFails),
        Some("permissions") => Ok(StandIn::Permissions),
        Some("permissions-unknown") => Ok(StandIn::PermissionsUnknown),
        Some("sign-in-fails") => Ok(StandIn::SignInFails),
        Some("account-fails") => Ok(StandIn::AccountFails),
        Some(_) => Err(FaultError::Unknown),
    }
}

/// The app browser's stand-in kind, from what follows `apps-standin`.
#[cfg(feature = "development")]
fn apps_stand_in(value: Option<&str>) -> Result<AppsStandIn, FaultError> {
    match value {
        None => Ok(AppsStandIn::Listed),
        Some("none") => Ok(AppsStandIn::None),
        Some("more") => Ok(AppsStandIn::More),
        Some(_) => Err(FaultError::Unknown),
    }
}

/// The stand-in's answer: made-up apps on reserved names, never a real host's.
#[cfg(feature = "development")]
fn standin_apps(kind: AppsStandIn) -> HostAppList {
    use rdx_viewer_core::facade::HostAppEntry;
    let app = |id: &str, name: &str, is_running| HostAppEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        is_running,
    };
    let apps = vec![
        app("com.example.Notes", "Notes", true),
        app("com.example.Mail", "Mail", true),
        app("com.example.Maps", "Maps", false),
        app("com.example.Photos", "Photos", false),
        app("com.example.Sketch", "Sketch", false),
    ];
    match kind {
        AppsStandIn::Listed => HostAppList {
            apps,
            has_more: false,
            sentence: None,
        },
        AppsStandIn::None => HostAppList {
            apps: Vec::new(),
            has_more: false,
            sentence: Some(rdx_words::stream::NO_APPS.to_owned()),
        },
        AppsStandIn::More => HostAppList {
            apps,
            has_more: true,
            sentence: None,
        },
    }
}

/// The state macOS answered, from what follows `local-network:`.
#[cfg(feature = "development")]
fn local_network(state: &str) -> Result<LocalNetworkAccess, FaultError> {
    match state {
        "denied" => Ok(LocalNetworkAccess::Denied),
        "unanswered" => Ok(LocalNetworkAccess::Unanswered),
        _ => Err(FaultError::Unknown),
    }
}

/// The outcome of the hand-off, from what follows `guest-open:`.
#[cfg(feature = "development")]
fn guest_open(outcome: &str) -> Result<GuestOpenOutcome, FaultError> {
    match outcome {
        "handed" => Ok(GuestOpenOutcome::Handed),
        "app-missing" => Ok(GuestOpenOutcome::AppMissing),
        "not-handed" => Ok(GuestOpenOutcome::NotHanded),
        _ => Err(FaultError::Unknown),
    }
}

/// The outcome of every update check, from what follows `update-check:`.
#[cfg(feature = "development")]
fn update_check(outcome: &str) -> Result<UpdateCheckOutcome, FaultError> {
    match outcome {
        "available" => Ok(UpdateCheckOutcome::Available),
        "up-to-date" => Ok(UpdateCheckOutcome::UpToDate),
        "failed" => Ok(UpdateCheckOutcome::Failed),
        _ => Err(FaultError::Unknown),
    }
}

/// The outcome of the update, from what follows `update-install:`.
#[cfg(feature = "development")]
fn update_install(outcome: &str) -> Result<UpdateInstallFault, FaultError> {
    match outcome {
        "updated" => Ok(UpdateInstallFault::StandIn(UpdateInstallOutcome::Updated)),
        "failed" => Ok(UpdateInstallFault::StandIn(UpdateInstallOutcome::Failed)),
        "real" => Ok(UpdateInstallFault::Real),
        _ => Err(FaultError::Unknown),
    }
}

/// The timed checks' first wait and period, from what follows `update-timer:`: two numbers of
/// milliseconds, neither zero (a period of zero would check without end).
#[cfg(feature = "development")]
fn update_timer(times: &str) -> Result<(u64, u64), FaultError> {
    let (first, every) = times.split_once(':').ok_or(FaultError::Unknown)?;
    match (parse_ms(first)?, parse_ms(every)?) {
        (0, _) | (_, 0) => Err(FaultError::Unknown),
        pair => Ok(pair),
    }
}

/// Plain digits only: no sign, no space, no unit.
#[cfg(feature = "development")]
fn parse_ms(text: &str) -> Result<u64, FaultError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(FaultError::Unknown);
    }
    text.parse().map_err(|_| FaultError::Unknown)
}
