//! Direct in-process operational client ([`OpsClient`]) replacing the `rdx app-bridge`
//! subprocess protocol.
//!
//! Handles all 32 `rdx_control::app_bridge::Request` variants directly in-process via `rdx-ops`
//! Rust functions — zero subprocess double-spawning, zero JSON stdin/stdout round-trips, zero
//! `app-cli.json` lookup, and zero `Fault::NoCli`.

pub mod code;
pub mod guest;
pub mod guest_open;
pub mod host;
pub mod join;
pub mod pairings;
pub mod plan;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod status;
pub mod update;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod watch;

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use crate::installed_viewer::{JoinFailureDetail, TailscaleFailureKind};
pub use code::CodeOffer;
pub use guest::{GuestLink, GuestStop};
pub use join::{DetailedJoinEvent, JoinStop, JoinStream};
pub use rdx_words::TAILSCALE_ACLS_URL;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use status::{OpsStatus, TailscaleHealth, TailscaleRefusalKind};
pub use update::UpdateOutcome;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use watch::{StatusWatch, WatchStop};

use rdx_control::app_bridge::{
    AccountDevices, Answer, AppId, Done, JoinTarget, Request, SignInStartup,
};
use rdx_words::app_bridge as words;
use std::time::Duration;

/// Whether this build hosts at all: a Windows build without `windows-host-catalog` does not.
pub const CAN_HOST: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
));

/// In-process operational client used by `apps/interface` and `crates/rdx-app`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OpsClient;

impl OpsClient {
    pub fn new() -> Self {
        Self
    }

    /// Executes any single-response [`Request`] directly in-process and returns its [`Answer`].
    ///
    /// Streaming requests (`WatchStatus`, `PairingCode`, `GuestCreate`, `Join`) should use their
    /// dedicated typed methods ([`Self::watch_status`], [`Self::pairing_code`],
    /// [`Self::guest_create`], [`Self::join`]).
    pub fn call(&self, request: &Request) -> Answer {
        dispatch(request)
    }

    /// Executes a single-response [`Request`] on a worker thread bounded by `limit`, returning
    /// `None` if it did not complete in time.
    pub fn call_within(&self, request: &Request, limit: Duration) -> Option<Answer> {
        let request = request.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("rdx-ops-call".into())
            .spawn(move || {
                let _ = tx.send(dispatch(&request));
            })
            .ok()?;
        rx.recv_timeout(limit).ok()
    }

    /// Watches host and settings changes in-process, emitting an initial [`QuickStatus`] and
    /// subsequent reads only when changed.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn watch_status(&self, sign_in_startup: SignInStartup) -> StatusWatch {
        StatusWatch::start(sign_in_startup)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn status_detailed(&self) -> OpsStatus {
        status::read_detailed()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn tailscale_health(&self) -> TailscaleHealth {
        status::tailscale_health()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn access_snippet_json(&self, devices: &[String], all: bool) -> Result<String, String> {
        if !all && (devices.is_empty() || devices.iter().any(|d| not_a_flag(d).is_none())) {
            return Err(words::UNREADABLE_NAME.to_owned());
        }
        crate::host_access::read_pure_json_for_devices(devices, all)
            .map(|lines| lines.join("\n"))
            .map_err(|refusal| refusal.reason())
    }

    pub fn admin_acls_url() -> &'static str {
        TAILSCALE_ACLS_URL
    }

    /// Requests a fresh LAN pairing code from the running background host in-process.
    pub fn pairing_code(&self) -> CodeOffer {
        code::issue()
    }

    /// Mints a guest link with the signed-in account's plan and streams events in-process.
    pub fn guest_create(
        &self,
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        mic: bool,
    ) -> GuestLink {
        guest::create(seconds, input, audio, mic)
    }

    /// Joins `target` (on `display` or streaming `app`) in-process and streams [`JoinEvent`]s.
    pub fn join(
        &self,
        target: &JoinTarget,
        display: Option<u8>,
        app: Option<&AppId>,
    ) -> Result<JoinStream, String> {
        join::start(target, display, app)
    }

    /// Runs a whole-app self-update in-process, returning both the GUI-safe [`Done`] and whether
    /// the calling GUI should immediately quit to complete the swap/relaunch.
    pub fn update_app(&self, app_pid: Option<u32>) -> UpdateOutcome {
        update::install(app_pid)
    }

    /// Reinstalls the RDX app in-process for `app_pid`, returning whether the repair succeeded.
    pub fn repair_app(&self, app_pid: Option<u32>) -> bool {
        update::repair_app(app_pid)
    }

    /// Whether this app installation can self-update in place (`true` on macOS/Windows; writable
    /// enclosing app directory check on Linux).
    pub fn can_update_app() -> bool {
        crate::update::can_update_app()
    }
}

fn dispatch(request: &Request) -> Answer {
    match request {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Request::Status => Answer::Status(Box::new(status::read())),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Request::QuickStatus { sign_in_startup } => {
            Answer::QuickStatus(Box::new(status::quick(*sign_in_startup)))
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Request::AccessList => Answer::AccessList(crate::host_access::for_app()),
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Request::Status | Request::QuickStatus { .. } | Request::AccessList => Answer::Refused {
            sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
        },

        // Streaming / multi-step operations have dedicated methods on `OpsClient`.
        Request::WatchStatus { .. }
        | Request::PairingCode
        | Request::CodeShown
        | Request::GuestCreate { .. }
        | Request::Join { .. } => Answer::Refused {
            sentence: words::UNREADABLE_REQUEST.to_owned(),
        },

        Request::Host { action } => host::run(action),

        Request::Setting { setting, on } => match crate::ops::setting::set(*setting, *on) {
            Ok(took) => Answer::Setting { took },
            Err(Some(reason)) => Answer::NotChanged { reason },
            Err(None) => Answer::Refused {
                sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
            },
        },

        Request::ResetAttempts => {
            let mut out = Vec::new();
            let res = crate::host_lan::run(crate::host_lan::Command::ResetAttempts, &mut out);
            Answer::Done(done_from_run(res, out))
        }

        Request::Access => {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            {
                let mut out = Vec::new();
                let res = crate::host_access::run(crate::host_access::Command::Show, &mut out);
                Answer::Done(done_from_run(res, out))
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            Answer::Refused {
                sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
            }
        }

        Request::AccessSnippet { devices, all } => access_snippet(devices, *all),

        Request::Pairings => pairings::list(),
        Request::PairingName { id, name } => pairings::rename(id, name.as_deref()),
        Request::PairingForget { id } => pairings::forget(id),

        Request::AccountSendCode { email } => {
            Answer::Done(match crate::auth_cmd::send_code(email) {
                Ok(()) => Done {
                    ok: true,
                    lines: Vec::new(),
                },
                Err(sentence) => Done {
                    ok: false,
                    lines: vec![sentence],
                },
            })
        }
        Request::AccountSignIn { email, code } => {
            let code = zeroize::Zeroizing::new(code.clone());
            Answer::Done(match crate::auth_cmd::sign_in_for_app(email, &code) {
                Ok(lines) => Done { ok: true, lines },
                Err(sentence) => Done {
                    ok: false,
                    lines: vec![sentence],
                },
            })
        }
        Request::AccountSignOut => {
            let mut out = Vec::new();
            let res = crate::auth_cmd::run(crate::auth_cmd::Command::Logout, &mut out);
            Answer::Done(done_from_run(res, out))
        }
        Request::AccountDevices => {
            let mut out = Vec::new();
            let res = crate::auth_cmd::run(crate::auth_cmd::Command::Devices, &mut out);
            Answer::Done(done_from_run(res, out))
        }
        Request::AccountDeviceList => match crate::auth_cmd::device_rows() {
            Ok(devices) => Answer::AccountDevices(AccountDevices { devices }),
            Err(sentence) => Answer::Refused { sentence },
        },
        Request::AccountRevoke { id } => account_revoke(id),
        Request::AccountRevokeOthers => {
            let mut out = Vec::new();
            let res = crate::auth_cmd::run(
                crate::auth_cmd::Command::Revoke(crate::auth_cmd::Revoke::Others),
                &mut out,
            );
            Answer::Done(done_from_run(res, out))
        }
        Request::AccountPlan => Answer::AccountPlan(plan::read()),

        Request::WebPassword { password } => {
            let saved = crate::host_web_password::save(password.expose());
            Answer::Done(Done {
                ok: saved.is_ok(),
                lines: vec![saved.map_or_else(|failure| failure, str::to_owned)],
            })
        }
        Request::WebPasswordClear => {
            let mut out = Vec::new();
            let res =
                crate::host_web_password::run(crate::host_web_password::Command::Clear, &mut out);
            Answer::Done(done_from_run(res, out))
        }
        Request::WebPasswordResetAttempts => {
            let mut out = Vec::new();
            let res = crate::host_web_password::run(
                crate::host_web_password::Command::ResetAttempts,
                &mut out,
            );
            Answer::Done(done_from_run(res, out))
        }

        Request::GuestLinks => guest::links(),
        Request::GuestRevoke { id } => guest::revoke(id),
        Request::GuestOpen { link } => guest_open::open(link),

        Request::AllowFirewall => allow_firewall(),
        Request::InstallVirtualMic => Answer::Done(install_virtual_mic()),
        Request::UninstallVirtualMic => Answer::Done(uninstall_virtual_mic()),
        Request::DecodableCodecs => Answer::DecodableCodecs {
            decodable: crate::hardware_codecs::decodable(),
        },

        Request::QualityReset { device } => quality_reset(device),
        Request::QualityResetAll => {
            let mut out = Vec::new();
            let res = crate::quality_cmd::run(
                crate::quality_cmd::Command::Reset(crate::quality_cmd::Target::All),
                &mut out,
            );
            Answer::Done(done_from_run(res, out))
        }

        Request::UpdateCheck => update::check(),
        Request::Update { app_pid } => Answer::Done(update::install(*app_pid).done),
        Request::Repair { app_pid } => Answer::Done(update::repair(*app_pid)),
        Request::RemoteUpdate { machine, check } => update::remote(machine, *check),
    }
}

fn access_snippet(devices: &[String], all: bool) -> Answer {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        if !all {
            if devices.is_empty() {
                return Answer::Refused {
                    sentence: words::UNREADABLE_NAME.to_owned(),
                };
            }
            for device in devices {
                if not_a_flag(device).is_none() {
                    return Answer::Refused {
                        sentence: words::UNREADABLE_NAME.to_owned(),
                    };
                }
            }
        }
        match crate::host_access::read_pure_json_for_devices(devices, all) {
            Ok(lines) => Answer::Done(Done { ok: true, lines }),
            Err(refusal) => Answer::Done(Done {
                ok: false,
                lines: vec![refusal.reason()],
            }),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (devices, all);
        Answer::Refused {
            sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
        }
    }
}

fn account_revoke(id: &str) -> Answer {
    let Some(id) = not_a_flag(id) else {
        return Answer::Refused {
            sentence: words::UNREADABLE_NAME.to_owned(),
        };
    };
    let cmd = match crate::auth_cmd::parse(&["revoke", id]) {
        Ok(cmd) => cmd,
        Err(sentence) => {
            return Answer::Done(Done {
                ok: false,
                lines: vec![sentence.to_owned()],
            });
        }
    };
    let mut out = Vec::new();
    let res = crate::auth_cmd::run(cmd, &mut out);
    Answer::Done(done_from_run(res, out))
}

fn quality_reset(device: &str) -> Answer {
    let Some(device) = not_a_flag(device) else {
        return Answer::Refused {
            sentence: words::UNREADABLE_NAME.to_owned(),
        };
    };
    let cmd = match crate::quality_cmd::parse(&["reset", device]) {
        Ok(cmd) => cmd,
        Err(sentence) => {
            return Answer::Done(Done {
                ok: false,
                lines: vec![sentence.to_owned()],
            });
        }
    };
    let mut out = Vec::new();
    let res = crate::quality_cmd::run(cmd, &mut out);
    Answer::Done(done_from_run(res, out))
}

fn allow_firewall() -> Answer {
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    {
        let mut out = Vec::new();
        let res = crate::windows_firewall::allow(&mut out).map_err(|e| e.to_string());
        Answer::Done(done_from_run(res, out))
    }
    #[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
    {
        Answer::Refused {
            sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
        }
    }
}

fn install_virtual_mic() -> Done {
    if !crate::host_mic::IS_SUPPORTED {
        return Done {
            ok: false,
            lines: vec![rdx_words::mic::cli::NO_SETTING.to_owned()],
        };
    }
    virtual_mic_done(
        crate::host_mic::install_for_app(),
        rdx_words::mic::HOST_MIC_RESTART_NEEDED,
        rdx_words::mic::HOST_MIC_INSTALL_DECLINED,
        rdx_words::mic::HOST_MIC_INSTALL_FAILED,
    )
}

fn uninstall_virtual_mic() -> Done {
    if !crate::host_mic::IS_SUPPORTED {
        return Done {
            ok: false,
            lines: vec![rdx_words::mic::cli::NO_SETTING.to_owned()],
        };
    }
    virtual_mic_done(
        crate::host_mic::uninstall_for_app(),
        rdx_words::mic::HOST_MIC_UNINSTALL_RESTART_NEEDED,
        rdx_words::mic::HOST_MIC_UNINSTALL_DECLINED,
        rdx_words::mic::HOST_MIC_UNINSTALL_FAILED,
    )
}

fn virtual_mic_done(
    outcome: crate::host_mic::DriverOpOutcome,
    restart_needed: &'static str,
    declined: &'static str,
    failed: &'static str,
) -> Done {
    use crate::host_mic::DriverOpOutcome as Outcome;
    match outcome {
        Outcome::Ready | Outcome::Removed | Outcome::AlreadyNotInstalled => Done {
            ok: true,
            lines: Vec::new(),
        },
        Outcome::RestartRequired => Done {
            ok: true,
            lines: vec![restart_needed.to_owned()],
        },
        Outcome::Declined => Done {
            ok: false,
            lines: vec![declined.to_owned()],
        },
        Outcome::Isolated => Done {
            ok: false,
            lines: vec![rdx_words::app_shell::not_changed(
                rdx_words::app_shell::NotChanged::Isolated,
            )
            .to_owned()],
        },
        Outcome::Failed(_) => Done {
            ok: false,
            lines: vec![failed.to_owned()],
        },
    }
}

pub(crate) fn not_a_flag(word: &str) -> Option<&str> {
    (!word.starts_with('-')).then_some(word)
}

pub(crate) fn done_from_run(result: Result<(), String>, stdout: Vec<u8>) -> Done {
    let mut lines = text_lines(&stdout);
    match result {
        Ok(()) => Done { ok: true, lines },
        Err(error) => {
            lines.extend(text_lines(error.as_bytes()));
            Done { ok: false, lines }
        }
    }
}

pub(crate) fn text_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let blank_head = lines
        .iter()
        .take_while(|line| line.trim().is_empty())
        .count();
    lines.drain(..blank_head);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::app_bridge::Secret;

    #[test]
    fn flag_like_identifiers_are_refused_in_process() {
        let client = OpsClient::new();
        for request in [
            Request::AccountRevoke {
                id: "--others".to_owned(),
            },
            Request::QualityReset {
                device: "--all".to_owned(),
            },
            Request::PairingName {
                id: "-bad".to_owned(),
                name: Some("ok".to_owned()),
            },
            Request::PairingName {
                id: "ok".to_owned(),
                name: Some("--clear".to_owned()),
            },
            Request::PairingForget {
                id: "--all".to_owned(),
            },
            Request::GuestRevoke {
                id: "--all".to_owned(),
            },
            Request::RemoteUpdate {
                machine: "--check".to_owned(),
                check: false,
            },
            Request::AccessSnippet {
                devices: vec!["--all".to_owned()],
                all: false,
            },
            Request::AccessSnippet {
                devices: Vec::new(),
                all: false,
            },
        ] {
            assert_eq!(
                client.call(&request),
                Answer::Refused {
                    sentence: words::UNREADABLE_NAME.to_owned(),
                },
                "{request:?}"
            );
        }
    }

    #[test]
    fn guest_open_refuses_non_guest_links_in_process() {
        let client = OpsClient::new();
        assert_eq!(
            client.call(&Request::GuestOpen {
                link: Secret::new("https://example.com/not-a-guest-link"),
            }),
            Answer::Refused {
                sentence: rdx_words::guest::NOT_A_GUEST_LINK.to_owned(),
            }
        );
    }

    #[test]
    fn decodable_codecs_answers_in_process_without_spawning() {
        let client = OpsClient::new();
        assert!(matches!(
            client.call(&Request::DecodableCodecs),
            Answer::DecodableCodecs { .. }
        ));
    }

    #[test]
    fn streaming_ops_called_via_single_shot_call_return_unreadable_request() {
        let client = OpsClient::new();
        assert_eq!(
            client.call(&Request::CodeShown),
            Answer::Refused {
                sentence: words::UNREADABLE_REQUEST.to_owned(),
            }
        );
        assert_eq!(
            client.call(&Request::PairingCode),
            Answer::Refused {
                sentence: words::UNREADABLE_REQUEST.to_owned(),
            }
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn access_snippet_all_returns_strictly_valid_hujson_without_prose() {
        let client = OpsClient::new();
        let Answer::Done(done) = client.call(&Request::AccessSnippet {
            devices: Vec::new(),
            all: true,
        }) else {
            panic!("expected Answer::Done");
        };
        assert!(done.ok);
        let text = done.lines.join("\n");
        let parsed: serde_json::Value =
            serde_json::from_str(&text).expect("clipboard snippet must be valid JSON");
        assert_eq!(
            parsed,
            serde_json::json!({
                "grants": [{
                    "src": ["autogroup:member"],
                    "dst": ["autogroup:self"],
                    "app": {"getrdx.io/cap/rdx": [{}]}
                }]
            })
        );
        assert!(!text.contains("Lines for the tailnet policy file"));
        assert!(!text.contains("hosts"));
        assert_eq!(client.access_snippet_json(&[], true).unwrap(), text);
    }
}
