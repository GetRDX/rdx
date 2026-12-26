//! In-process host, account, Tailscale, and settings status readers for [`super::OpsClient`].

use rdx_control::app_bridge::{
    AccountState, FirewallState, Grant, HostPermissions, HostStart, HostState, QuickStatus,
    RunningHost, SettingState, SignInStartup, Status, TailscaleState, VirtualMicStatus,
};
use rdx_session::access::Report;
use rdx_session::lan::hosting::LanHosting;

use crate::host_access::rule::{Running, Standing};
use crate::own_host::{self, Elevation, Run, SignIn, Start};

/// In-process cache reused across `watch_status` ticks so repeated 500 ms reads avoid
/// re-running expensive driver signature and host-bundle verification while disk fingerprints
/// remain unchanged.
#[derive(Default)]
pub struct QuickCache {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    virtual_mic: crate::host_mic::VirtualMicWatchCache,
}

struct HostSnapshot {
    run: Run,
    running: Running,
    report: Report,
    lan_saved: LanHosting,
    lan_line: String,
}

impl HostSnapshot {
    fn read() -> Self {
        let run = own_host::poll_run();
        let running = run.to_running();
        let (_, report) = Standing::read_with_report(&running);
        let lan_saved = rdx_session::lan::hosting::installed();
        let lan_line = crate::host_lan::current_line_with(lan_saved, &running, &report);
        Self {
            run,
            running,
            report,
            lan_saved,
            lan_line,
        }
    }

    fn into_quick(self, sign_in: SignIn, virtual_mic: Option<VirtualMicStatus>) -> QuickStatus {
        let host = host_state(&self.run);
        let host_lines = own_host::lines(
            &own_host::Facts {
                run: self.run,
                sign_in,
                lan: self.lan_line.clone(),
            },
            rdx_control::running_control_pane(),
        );
        settings_from_snapshot(
            host,
            host_lines,
            &self.running,
            &self.report,
            self.lan_saved,
            self.lan_line,
            virtual_mic,
        )
    }
}

fn build_status(
    quick: QuickStatus,
    sign_in_startup: SignInStartup,
    tailscale: TailscaleState,
    account: AccountState,
    firewall: Option<FirewallState>,
) -> Status {
    let mut status = Status {
        platform: std::env::consts::OS.to_owned(),
        channel: rdx_control::CHANNEL.to_owned(),
        version: crate::version_line(env!("CARGO_PKG_VERSION"), crate::SOURCE_REVISION),
        can_host: super::CAN_HOST,
        can_mint_guest_links: true,
        host: HostState::NotRunning,
        sign_in_startup,
        host_lines: Vec::new(),
        lan: SettingState {
            saved: None,
            lines: Vec::new(),
        },
        audio: None,
        host_mic: None,
        virtual_mic: None,
        media_inside_tailscale: None,
        web: None,
        web_password: None,
        guest_direct_p2p: None,
        elevated: None,
        tailscale,
        account,
        firewall,
    };
    status.take_quick(quick);
    status
}

fn isolated_quick(host: HostState, host_lines: Vec<String>) -> QuickStatus {
    QuickStatus {
        host,
        host_lines,
        lan: SettingState {
            saved: None,
            lines: Vec::new(),
        },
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

fn isolated_quick_if_overridden() -> Option<QuickStatus> {
    crate::discovery::state_dir_override()?;
    let mut lines = Vec::new();
    let _ = own_host::write(true, &mut lines);
    Some(isolated_quick(
        HostState::Isolated,
        super::text_lines(&lines),
    ))
}

/// Full status snapshot for Host, Account, and onboarding screens.
pub fn read() -> Status {
    if let Some(quick) = isolated_quick_if_overridden() {
        let (tailscale, account) = std::thread::scope(|scope| {
            let account = scope.spawn(account_state);
            let tailscale = tailscale_state();
            let account = account.join().unwrap_or_else(|_| account_state());
            (tailscale, account)
        });
        return build_status(quick, SignInStartup::NotRead, tailscale, account, None);
    }

    let (sign_in_raw, virtual_mic, tailscale, account, snapshot, firewall) =
        std::thread::scope(|scope| {
            let sign_in = scope.spawn(own_host::sign_in);
            let virtual_mic = crate::host_mic::IS_SUPPORTED
                .then(|| scope.spawn(crate::host_mic::probe_virtual_mic_status));
            let tailscale = scope.spawn(tailscale_state);
            let account = scope.spawn(account_state);

            let snapshot = HostSnapshot::read();
            let firewall = firewall();

            (
                sign_in.join().unwrap_or_else(|_| own_host::sign_in()),
                virtual_mic.map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| crate::host_mic::probe_virtual_mic_status())
                }),
                tailscale.join().unwrap_or_else(|_| tailscale_state()),
                account.join().unwrap_or_else(|_| account_state()),
                snapshot,
                firewall,
            )
        });

    let quick = snapshot.into_quick(sign_in_raw, virtual_mic);
    build_status(quick, sign_in(sign_in_raw), tailscale, account, firewall)
}

/// Cheap host + settings snapshot with sign-in startup carried from the last full read.
pub fn quick(sign_in_startup: SignInStartup) -> QuickStatus {
    quick_with_cache(sign_in_startup, &mut QuickCache::default())
}

/// Same cheap read as [`quick`], reusing `cache` across watch ticks.
pub fn quick_with_cache(sign_in_startup: SignInStartup, cache: &mut QuickCache) -> QuickStatus {
    if let Some(quick) = isolated_quick_if_overridden() {
        return quick;
    }
    let snapshot = HostSnapshot::read();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let virtual_mic = Some(crate::host_mic::probe_virtual_mic_status_cached(
        &mut cache.virtual_mic,
    ));
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let virtual_mic = {
        let _ = cache;
        None
    };
    snapshot.into_quick(sign_in_from(sign_in_startup), virtual_mic)
}

/// What `rdx auth status` says, and the email signed in.
pub fn account_state() -> AccountState {
    let email = crate::local_settings::folder()
        .ok()
        .and_then(|dir| rdx_account::signed_in_as(&dir).ok().flatten());
    let lines = match crate::auth_cmd::who_for_app() {
        Ok(lines) => lines,
        Err(sentence) => vec![sentence],
    };
    AccountState { email, lines }
}

/// Local Tailscale state in `rdx doctor`'s words.
pub fn tailscale_state() -> TailscaleState {
    use rdx_devices::discovery::TailscaleState as Read;
    let report = crate::discovery::tailscale_state();
    let mut lines: Vec<String> = report
        .no_program
        .as_ref()
        .map(|none| none.lines().into_iter().map(str::to_owned).collect())
        .unwrap_or_default();
    if let Some(facts) = &report.facts {
        lines.extend(facts.causes.iter().map(|cause| cause.line().to_owned()));
    }
    TailscaleState {
        found: !matches!(
            report.state,
            Read::NotFound | Read::Refused | Read::EndpointRefused
        ),
        running: report.state == Read::Running,
        lines,
    }
}

fn settings_from_snapshot(
    host: HostState,
    host_lines: Vec<String>,
    running: &Running,
    report: &Report,
    lan_saved: LanHosting,
    lan_line: String,
    virtual_mic: Option<VirtualMicStatus>,
) -> QuickStatus {
    if matches!(host, HostState::Isolated) {
        return isolated_quick(host, host_lines);
    }
    let virtual_mic = virtual_mic.filter(|_| crate::host_mic::IS_SUPPORTED);
    let host_mic = virtual_mic.as_ref().map(|mic| SettingState {
        saved: mic.setting_on,
        lines: Vec::new(),
    });
    QuickStatus {
        host,
        host_lines,
        lan: SettingState {
            saved: lan_saved_bool(lan_saved),
            lines: vec![lan_line],
        },
        audio: audio(running, report),
        host_mic,
        virtual_mic,
        media_inside_tailscale: media(running, report),
        web: web(running, report),
        web_password: web_password(),
        guest_direct_p2p: guest_direct_p2p(running, report),
        elevated: elevation_setting(),
    }
}

fn host_state(run: &Run) -> HostState {
    match run {
        Run::No => HostState::NotRunning,
        Run::Unreadable => HostState::Unreadable,
        Run::Yes(detail) => HostState::Running(RunningHost {
            start: match detail.start {
                Start::Foreground => HostStart::Foreground,
                Start::Background => HostStart::Background,
                Start::Stopping => HostStart::Stopping,
                Start::Unknown => HostStart::Unknown,
            },
            occupancy: crate::own_host::viewer_line(&detail.occupancy).to_owned(),
            vacant: detail.occupancy == "vacant",
            permissions: detail
                .permissions
                .as_ref()
                .map(|[screen, input]| HostPermissions {
                    screen_recording: grant(screen),
                    accessibility: grant(input),
                }),
            elevated: detail.elevation.and_then(|elevation| match elevation {
                Elevation::Elevated => Some(true),
                Elevation::NotElevated => Some(false),
                Elevation::Unread => None,
            }),
            viewer: viewer(&detail.instance, &detail.occupancy, detail.session),
            guest_links: detail.guest_links,
        }),
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn viewer(
    instance: &str,
    occupancy: &str,
    session: Option<u64>,
) -> Option<rdx_control::app_bridge::HostViewer> {
    crate::host_peer::installed_viewer(instance, occupancy, session)
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
)))]
fn viewer(
    _instance: &str,
    _occupancy: &str,
    _session: Option<u64>,
) -> Option<rdx_control::app_bridge::HostViewer> {
    None
}

fn grant(word: &str) -> Grant {
    match word {
        "granted" => Grant::Granted,
        "not_granted" => Grant::NotGranted,
        _ => Grant::Unknown,
    }
}

fn sign_in_from(startup: SignInStartup) -> SignIn {
    match startup {
        SignInStartup::On => SignIn::On,
        SignInStartup::Off => SignIn::Off,
        SignInStartup::NeedsApproval => SignIn::NeedsApproval,
        SignInStartup::Unread => SignIn::Unread,
        SignInStartup::NotRead => SignIn::NotRead,
    }
}

fn sign_in(sign_in: SignIn) -> SignInStartup {
    match sign_in {
        SignIn::On => SignInStartup::On,
        SignIn::Off => SignInStartup::Off,
        SignIn::NeedsApproval => SignInStartup::NeedsApproval,
        SignIn::Unread => SignInStartup::Unread,
        SignIn::NotRead => SignInStartup::NotRead,
    }
}

fn lan_saved_bool(saved: LanHosting) -> Option<bool> {
    match saved {
        LanHosting::Enabled => Some(true),
        LanHosting::Disabled => Some(false),
        LanHosting::Unreadable(_) | LanHosting::Invalid(_) => None,
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn audio(running: &Running, report: &Report) -> Option<SettingState> {
    use rdx_session::access::audio::{self, AudioSetting};
    let installed = audio::installed();
    let saved = match installed {
        AudioSetting::On => Some(true),
        AudioSetting::Off => Some(false),
        AudioSetting::Unreadable => None,
    };
    Some(SettingState {
        saved,
        lines: vec![crate::host_audio::status_line_with(
            installed, running, report,
        )],
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn audio(_running: &Running, _report: &Report) -> Option<SettingState> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn media(running: &Running, report: &Report) -> Option<SettingState> {
    use rdx_session::access::media::{self, MediaRoute};
    let installed = media::installed();
    let saved = match installed {
        MediaRoute::Any => Some(false),
        MediaRoute::InsideTailscale => Some(true),
        MediaRoute::Unreadable => None,
    };
    Some(SettingState {
        saved,
        lines: vec![crate::host_media::status_line_with(
            installed, running, report,
        )],
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn media(_running: &Running, _report: &Report) -> Option<SettingState> {
    None
}

#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn firewall() -> Option<FirewallState> {
    let report = crate::windows_firewall::status();
    Some(FirewallState {
        in_place: report.in_place,
        public_network: report.public_network,
        can_allow: report.can_allow,
        lines: report.lines,
    })
}

#[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
fn firewall() -> Option<FirewallState> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn web(running: &Running, report: &Report) -> Option<SettingState> {
    use rdx_session::access::web::{self, WebSetting};
    let installed = web::installed();
    let saved = match installed {
        WebSetting::On => Some(true),
        WebSetting::Off => Some(false),
        WebSetting::Unreadable => None,
    };
    Some(SettingState {
        saved,
        lines: crate::host_web::status_lines_with(installed, running, report),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn web(_running: &Running, _report: &Report) -> Option<SettingState> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn guest_direct_p2p(running: &Running, report: &Report) -> Option<SettingState> {
    use rdx_session::access::guest_p2p::{self, GuestDirectP2pSetting};
    let installed = guest_p2p::installed();
    let saved = match installed {
        GuestDirectP2pSetting::On => Some(true),
        GuestDirectP2pSetting::Off => Some(false),
        GuestDirectP2pSetting::Unreadable => None,
    };
    Some(SettingState {
        saved,
        lines: vec![crate::host_p2p::status_line_with(
            installed, running, report,
        )],
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn guest_direct_p2p(_running: &Running, _report: &Report) -> Option<SettingState> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn web_password() -> Option<rdx_control::app_bridge::WebPasswordState> {
    Some(rdx_control::app_bridge::WebPasswordState {
        set: rdx_session::access::web_password::is_set(),
        line: crate::host_web_password::app_line(),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn web_password() -> Option<rdx_control::app_bridge::WebPasswordState> {
    None
}

#[cfg(target_os = "windows")]
fn elevation_setting() -> Option<SettingState> {
    use rdx_session::access::elevation::{self, ElevationSetting};
    let saved = match elevation::installed() {
        ElevationSetting::On => Some(true),
        ElevationSetting::Off => Some(false),
        ElevationSetting::Absent | ElevationSetting::Unreadable => None,
    };
    Some(SettingState {
        saved,
        lines: Vec::new(),
    })
}

#[cfg(not(target_os = "windows"))]
fn elevation_setting() -> Option<SettingState> {
    None
}
