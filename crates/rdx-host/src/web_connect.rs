//! Web Connect in a running Mac or Windows host (`docs/web-connect.md`): what
//! `rdx_guest_link::web_runner` is given here. "RDX Hosted" and the identity are the installed
//! channel's files (`rdx_session::access::web`), the account is the one this computer signed in
//! to with `rdx auth login` or the app, in the same channel folder, and the report is the host's
//! own (`host-access-report.json`, `web_hosting`).

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::SystemTime,
};

use rdx_account::{Account, Lock, WebHostError, WebHostRegistration};
use rdx_control::HostInstance;
use rdx_guest_link::{
    control::OnWeb,
    web_runner::{AccountFault, Live, Registration, WebEnv, WebIdentity, WebRunner, WebStanding},
    WebConfig, WebEvent, WebPasswordState, WebPasswords, WebTry,
};
use rdx_session::access::{self, web, web_password, WebState};

/// Where Web Connect stands for the host's status: whether a browser's session is open now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WebPresence {
    pub(crate) session: bool,
}

pub(crate) type Serve = Box<dyn Fn(Option<(WebConfig, OnWeb)>) + Send>;
pub(crate) type OnPresence = Box<dyn Fn(WebPresence) + Send>;

struct HostEnv {
    instance: HostInstance,
    serve: Serve,
    name: Box<dyn Fn() -> Option<String> + Send>,
    on_presence: OnPresence,
    presence: Mutex<WebPresence>,
}

/// Starts keeping Web Connect going for the host with `instance`. `serve` starts and stops the
/// standby on the host's guest-link host, `name` is the name the computer shares (None while it
/// shares none), and `on_presence` is told when a browser's session opens and ends.
pub(crate) fn start(
    instance: HostInstance,
    serve: Serve,
    name: Box<dyn Fn() -> Option<String> + Send>,
    on_presence: OnPresence,
) -> Option<WebRunner> {
    let env = HostEnv {
        instance,
        serve,
        name,
        on_presence,
        presence: Mutex::default(),
    };
    WebRunner::start(env).ok()
}

fn account() -> Result<Account, Lock> {
    let folder = channel_folder().ok_or(Lock::SignedOut)?;
    Account::built_in(folder)
}

/// The installed channel's folder, which keeps the account's sign-in beside the LAN store.
fn channel_folder() -> Option<PathBuf> {
    let store = rdx_control::installed_lan_root().ok()?;
    store.parent().map(PathBuf::from)
}

const PLATFORM: &str = if cfg!(target_os = "macos") {
    "macos"
} else if cfg!(target_os = "windows") {
    "windows"
} else {
    "linux"
};

fn fault(lock: Lock) -> AccountFault {
    match lock {
        Lock::SignedOut | Lock::SignInEnded => AccountFault::SignedOut,
        Lock::NoService => AccountFault::NoService,
        Lock::NoPlan | Lock::Unreachable | Lock::Unchecked => AccountFault::Failed,
    }
}

impl WebEnv for HostEnv {
    fn setting(&self) -> bool {
        web::installed().stands_by()
    }

    fn live(&self) -> Live {
        Arc::new(|holder| {
            web::installed().stands_by()
                && account().and_then(|account| account.holder()).ok() == Some(*holder)
        })
    }

    fn build(&self) -> Option<(rdx_guest_link::web_runner::GrantKey, String)> {
        let key = rdx_guest_link::built_in_grant_key().ok()?;
        Some((key, rdx_guest_link::built_in_web_relay()?))
    }

    fn holder(&self) -> Result<[u8; 16], AccountFault> {
        account()
            .and_then(|account| account.holder())
            .map_err(fault)
    }

    fn identity(&self) -> Option<WebIdentity> {
        let identity = web::installed_identity().ok()?;
        Some(WebIdentity {
            host_id: identity.host_id,
            key: identity.key,
        })
    }

    fn register(&self, registration: &Registration<'_>) -> Result<String, AccountFault> {
        let account = account().map_err(fault)?;
        let host = web::uuid_text(registration.host_id);
        let name = (self.name)();
        let registration = WebHostRegistration {
            host: &host,
            key: registration.key,
            name: name.as_deref(),
            platform: PLATFORM,
            password: web_password::is_set(),
            enabled: registration.enabled,
        };
        match account.register_web_host(&registration, SystemTime::now()) {
            Ok(seat) => Ok(seat),
            Err(WebHostError::Account(lock)) => Err(fault(lock)),
            Err(WebHostError::TooMany) => Err(AccountFault::TooMany),
            Err(WebHostError::Refused) => Err(AccountFault::Failed),
        }
    }

    fn report(&self, standing: WebStanding) -> bool {
        let state = match standing {
            WebStanding::On => WebState::On,
            WebStanding::Off => WebState::Off,
            WebStanding::SignedOut => WebState::SignedOut,
            WebStanding::Unavailable => WebState::Unavailable,
        };
        access::report_web_hosting(&self.instance, state)
    }

    fn passwords(&self) -> Arc<dyn WebPasswords> {
        Arc::new(InstalledPasswords)
    }

    fn has_password(&self) -> Option<bool> {
        Some(web_password::is_set())
    }

    fn sound(&self) -> bool {
        shares_audio()
    }

    fn live_sound(&self) -> Option<rdx_guest_link::WebGate> {
        Some(Arc::new(shares_audio))
    }

    fn serve(&self, web: Option<(WebConfig, OnWeb)>) {
        (self.serve)(web);
    }

    fn heard(&self, event: WebEvent) {
        let session = match event {
            WebEvent::Admitted => true,
            WebEvent::SessionEnded(_) | WebEvent::Stopped => false,
            _ => return,
        };
        let mut presence = self.presence.lock().unwrap_or_else(PoisonError::into_inner);
        if presence.session != session {
            presence.session = session;
            (self.on_presence)(*presence);
        }
    }
}

/// The installed channel's audio-sharing setting, read live when each Web Connect session starts.
fn shares_audio() -> bool {
    cfg!(feature = "direct-audio") && access::audio::installed().shares()
}

/// The installed channel's connection password and its count of wrong tries
/// (`rdx_session::access::web_password`).
struct InstalledPasswords;

impl WebPasswords for InstalledPasswords {
    fn current(&self) -> WebPasswordState {
        match web_password::installed() {
            web_password::PasswordSetting::None => WebPasswordState::None,
            web_password::PasswordSetting::Set(saved) => {
                match rdx_guest_link::WebPasswordFile::from_bytes(&saved.setup, &saved.record) {
                    Ok(file) => WebPasswordState::Set(Box::new(file)),
                    Err(_) => WebPasswordState::Unreadable,
                }
            }
            web_password::PasswordSetting::Unreadable => WebPasswordState::Unreadable,
        }
    }

    fn begin(&self, now: SystemTime) -> WebTry {
        match web_password::begin_try(now) {
            Ok(web_password::TryVerdict::Counted) => WebTry::Counted,
            Ok(web_password::TryVerdict::Paused(_)) => WebTry::Paused,
            Err(_) => WebTry::Uncounted,
        }
    }

    fn failed(&self, now: SystemTime) {
        let _ = web_password::try_failed(now);
    }

    fn succeeded(&self) {
        let _ = web_password::try_succeeded();
    }
}
