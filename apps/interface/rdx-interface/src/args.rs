//! What a launch of the interface asks for by its arguments: the home window (with the
//! development faults a development build takes, and in every build at most one
//! `--update-failed <kind>`, which `rdx update --reopen-app` gives the window it opens again
//! after the update that window asked for did not go through), `--ask-quit`, which asks the
//! running interface of this build to quit as `rdx update` would (one with a join pending does
//! not), or `--version`, which names the build as `rdx --version` does. Anything else is
//! refused.

use crate::faults::Faults;
use rdx_control::interface::{UPDATE_FAILED_ARG, UpdateFailure};
use std::fmt;

/// What a launch asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    /// The home window, with the faults of a development build and, where `rdx update` opens
    /// this window again after the update it asked for did not go through, that failure.
    Home(Faults, Option<UpdateFailure>),
    AskQuit,
    Version,
}

/// Why the arguments were refused. Said on standard error in one line; none of it names a
/// device or an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgError {
    Unsupported,
    MissingValue,
    Fault,
}

impl fmt::Display for ArgError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unsupported => "Unsupported argument.",
            Self::MissingValue => "An option needs a value.",
            Self::Fault => "The development fault was not accepted.",
        })
    }
}

const ASK_QUIT: &str = "--ask-quit";
const VERSION: &str = "--version";

/// Reads the arguments after the program's name.
pub fn parse(arguments: impl IntoIterator<Item = String>) -> Result<Launch, ArgError> {
    let arguments: Vec<String> = arguments.into_iter().collect();
    for (alone, launch) in [(ASK_QUIT, Launch::AskQuit), (VERSION, Launch::Version)] {
        if arguments.iter().any(|argument| argument == alone) {
            return match arguments.as_slice() {
                [only] if only == alone => Ok(launch),
                _ => Err(ArgError::Unsupported),
            };
        }
    }
    let mut faults = Faults::default();
    let mut update_failed = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == UPDATE_FAILED_ARG {
            let kind = arguments.next().ok_or(ArgError::MissingValue)?;
            let failure = UpdateFailure::from_word(&kind).ok_or(ArgError::Unsupported)?;
            if update_failed.replace(failure).is_some() {
                return Err(ArgError::Unsupported);
            }
            continue;
        }
        take(&argument, &mut arguments, &mut faults)?;
    }
    Ok(Launch::Home(faults, update_failed))
}

#[cfg(feature = "development")]
fn take(
    argument: &str,
    rest: &mut impl Iterator<Item = String>,
    faults: &mut Faults,
) -> Result<(), ArgError> {
    if argument != "--fault" {
        return Err(ArgError::Unsupported);
    }
    let kind = rest.next().ok_or(ArgError::MissingValue)?;
    faults.add(&kind).map_err(|_| ArgError::Fault)
}

/// A build without the `development` feature takes no argument but `--ask-quit` and `--version`.
#[cfg(not(feature = "development"))]
fn take(
    _argument: &str,
    _rest: &mut impl Iterator<Item = String>,
    _faults: &mut Faults,
) -> Result<(), ArgError> {
    Err(ArgError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<Launch, ArgError> {
        parse(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    /// `rdx update` opens the window again after an update that did not go through with the
    /// failure's kind, which every build takes once, by one of its three words, and only for
    /// the home window.
    #[test]
    fn a_launch_takes_one_update_failure_for_the_home_window() {
        for (word, failure) in [
            ("failed", UpdateFailure::Failed),
            ("folder-locked", UpdateFailure::FolderLocked),
            ("window-busy", UpdateFailure::WindowBusy),
        ] {
            assert_eq!(
                parsed(&[UPDATE_FAILED_ARG, word]),
                Ok(Launch::Home(Faults::default(), Some(failure))),
                "{word}"
            );
        }
        assert_eq!(parsed(&[UPDATE_FAILED_ARG]), Err(ArgError::MissingValue));
        for refused in [
            &[UPDATE_FAILED_ARG, "updated"][..],
            &[UPDATE_FAILED_ARG, ""],
            &[UPDATE_FAILED_ARG, "Failed"],
            &["--update-failed=failed"],
            &[UPDATE_FAILED_ARG, "failed", UPDATE_FAILED_ARG, "failed"],
            &[
                UPDATE_FAILED_ARG,
                "failed",
                UPDATE_FAILED_ARG,
                "window-busy",
            ],
            &[UPDATE_FAILED_ARG, "failed", "window-busy"],
            &[UPDATE_FAILED_ARG, "failed", ASK_QUIT],
            &[ASK_QUIT, UPDATE_FAILED_ARG, "failed"],
            &[VERSION, UPDATE_FAILED_ARG, "failed"],
            &[UPDATE_FAILED_ARG, VERSION],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Unsupported), "{refused:?}");
        }
    }

    /// A development build takes the failure beside its faults, in either order.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_the_update_failure_beside_its_faults() {
        for arguments in [
            &["--fault", "list-failed", UPDATE_FAILED_ARG, "window-busy"][..],
            &[UPDATE_FAILED_ARG, "window-busy", "--fault", "list-failed"],
        ] {
            let Ok(Launch::Home(faults, failure)) = parsed(arguments) else {
                panic!("{arguments:?} was refused");
            };
            assert!(faults.is_list_failed(), "{arguments:?}");
            assert_eq!(failure, Some(UpdateFailure::WindowBusy), "{arguments:?}");
        }
        assert_eq!(
            parsed(&[UPDATE_FAILED_ARG, "--fault", "list-failed"]),
            Err(ArgError::Unsupported)
        );
    }

    #[test]
    fn a_launch_is_the_home_window_ask_quit_or_version_alone() {
        assert_eq!(parsed(&[]), Ok(Launch::Home(Faults::default(), None)));
        assert_eq!(parsed(&[ASK_QUIT]), Ok(Launch::AskQuit));
        assert_eq!(parsed(&[VERSION]), Ok(Launch::Version));
        for refused in [
            &[ASK_QUIT, ASK_QUIT][..],
            &[VERSION, VERSION],
            &[VERSION, ASK_QUIT],
            &[ASK_QUIT, VERSION],
            &["--version=1"],
            &["--ask-quit=1"],
            &["studio"],
            &["--help-me"],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Unsupported), "{refused:?}");
        }
    }

    /// A build without the `development` feature has no fault to take: `--fault` is refused as
    /// an argument it does not know, as the macOS app's release build refuses it.
    #[cfg(not(feature = "development"))]
    #[test]
    fn a_build_without_development_refuses_every_fault() {
        for fault in [
            "list-failed",
            "list-slow:100",
            "hub-failed",
            "hub-slow:100",
            "hub-code-failed",
            "hub-code-slow:100",
            "pairing-hold:100",
            "pairing-not-started",
            "host-standin",
            "host-standin:stop-fails",
            "host-standin:start-fails",
            "host-standin:guests",
            "host-standin:no-guests",
            "host-standin:guest-fails",
            "host-standin:needs-permission",
            "host-standin:pc-fails",
            "host-standin:permissions",
            "host-standin:permissions-unknown",
            "local-network:denied",
            "local-network:unanswered",
            "guest-open:handed",
            "update-check:available",
            "update-install:updated",
            "update-timer:1000:2000",
            "viewer-settings-save-failed",
            "viewer-settings-none",
            "apps-standin",
            "apps-standin:none",
            "apps-standin:more",
            "rename-fails",
            "launch-panic",
            "nonsense",
        ] {
            assert_eq!(
                parsed(&["--fault", fault]),
                Err(ArgError::Unsupported),
                "{fault}"
            );
        }
    }

    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_each_fault_once() {
        let Ok(Launch::Home(faults, None)) = parsed(&[
            "--fault",
            "list-slow:2500",
            "--fault",
            "list-failed",
            "--fault",
            "list-empty",
            "--fault",
            "connect-spawn",
            "--fault",
            "connect-bridge",
            "--fault",
            "hub-slow:900",
            "--fault",
            "hub-failed",
            "--fault",
            "hub-code-slow:700",
            "--fault",
            "hub-code-failed",
            "--fault",
            "pairing-hold:4000",
            "--fault",
            "pairing-not-started",
            "--fault",
            "prefs-save-failed",
            "--fault",
            "viewer-settings-save-failed",
            "--fault",
            "viewer-settings-none",
        ]) else {
            panic!("the fifteen faults were refused");
        };
        assert_eq!(faults.list_slow_ms(), Some(2500));
        assert!(faults.is_list_failed());
        assert!(faults.is_list_empty());
        assert!(faults.is_connect_spawn());
        assert!(faults.is_connect_bridge());
        assert_eq!(faults.hub_slow_ms(), Some(900));
        assert!(faults.is_hub_failed());
        assert_eq!(faults.hub_code_slow_ms(), Some(700));
        assert!(faults.is_hub_code_failed());
        assert_eq!(faults.pairing_hold_ms(), Some(4000));
        assert!(faults.is_pairing_not_started());
        assert!(faults.is_prefs_save_failed());
        assert!(faults.is_viewer_settings_save_failed());
        assert!(faults.is_viewer_settings_none());

        let Ok(Launch::Home(one, None)) = parsed(&["--fault", "list-empty"]) else {
            panic!("list-empty was refused");
        };
        assert!(one.is_list_empty());
        assert!(!one.is_list_failed() && !one.is_connect_spawn() && !one.is_connect_bridge());
        assert!(!one.is_hub_failed() && !one.is_hub_code_failed());
        assert!(!one.is_prefs_save_failed());
        assert!(!one.is_viewer_settings_save_failed() && !one.is_viewer_settings_none());
        assert_eq!(one.list_slow_ms(), None);
        assert_eq!(one.hub_slow_ms(), None);
        assert_eq!(one.hub_code_slow_ms(), None);
        assert_eq!(one.pairing_hold_ms(), None);
        assert!(!one.is_pairing_not_started());
    }

    /// The stand-in host comes in eight kinds, of which a launch takes one: it answers every job
    /// of the hub's pages itself, so no real host is asked.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_one_stand_in_host() {
        use crate::faults::StandIn;
        assert_eq!(parsed_stand_in(&[]), None);
        for (kind, stand_in) in [
            ("host-standin", StandIn::Works),
            ("host-standin:stop-fails", StandIn::StopFails),
            ("host-standin:start-fails", StandIn::StartFails),
            ("host-standin:guests", StandIn::Guests),
            ("host-standin:no-guests", StandIn::NoGuests),
            ("host-standin:guest-fails", StandIn::GuestFails),
            ("host-standin:needs-permission", StandIn::NeedsPermission),
            ("host-standin:pc-fails", StandIn::PcFails),
            ("host-standin:permissions", StandIn::Permissions),
            (
                "host-standin:permissions-unknown",
                StandIn::PermissionsUnknown,
            ),
            ("host-standin:sign-in-fails", StandIn::SignInFails),
            ("host-standin:account-fails", StandIn::AccountFails),
        ] {
            assert_eq!(
                parsed_stand_in(&["--fault", kind]),
                Some(stand_in),
                "{kind}"
            );
        }
        for refused in [
            &["--fault", "host-standin", "--fault", "host-standin"][..],
            &[
                "--fault",
                "host-standin",
                "--fault",
                "host-standin:stop-fails",
            ],
            &[
                "--fault",
                "host-standin:guests",
                "--fault",
                "host-standin:no-guests",
            ],
            &["--fault", "host-standin:"],
            &["--fault", "host-standin:both-fail"],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
    }

    /// `local-network:<state>` makes the directory's alert that of macOS's answer, once.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_one_local_network_state() {
        use rdx_viewer_core::facade::LocalNetworkAccess;
        let local_network = |arguments: &[&str]| {
            let Ok(Launch::Home(faults, None)) = parsed(arguments) else {
                panic!("{arguments:?} was refused");
            };
            faults.local_network()
        };
        assert_eq!(local_network(&[]), None);
        assert_eq!(
            local_network(&["--fault", "local-network:denied"]),
            Some(LocalNetworkAccess::Denied)
        );
        assert_eq!(
            local_network(&["--fault", "local-network:unanswered"]),
            Some(LocalNetworkAccess::Unanswered)
        );
        for refused in [
            &["--fault", "local-network"][..],
            &["--fault", "local-network:"],
            &["--fault", "local-network:allowed"],
            &[
                "--fault",
                "local-network:denied",
                "--fault",
                "local-network:unanswered",
            ],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
    }

    /// `apps-standin[:none|:more]` answers the app browser with made-up apps, one kind a
    /// launch; `rename-fails` refuses every name save.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_one_apps_stand_in_and_a_failing_rename() {
        let faults = |arguments: &[&str]| {
            let Ok(Launch::Home(faults, None)) = parsed(arguments) else {
                panic!("{arguments:?} was refused");
            };
            faults
        };
        let none = faults(&[]);
        assert!(none.apps_standin().is_none() && !none.is_rename_failed());
        let listed = faults(&["--fault", "apps-standin"]).apps_standin();
        let listed = listed.expect("the stand-in's apps");
        assert!(!listed.apps.is_empty() && !listed.has_more && listed.sentence.is_none());
        assert!(
            listed
                .apps
                .iter()
                .all(|app| app.id.starts_with("com.example."))
        );
        let more = faults(&["--fault", "apps-standin:more"]).apps_standin();
        assert!(more.is_some_and(|more| more.has_more && more.apps == listed.apps));
        let empty = faults(&["--fault", "apps-standin:none"]).apps_standin();
        let empty = empty.expect("the stand-in's answer");
        assert!(empty.apps.is_empty());
        assert_eq!(empty.sentence.as_deref(), Some(rdx_words::stream::NO_APPS));
        assert!(faults(&["--fault", "rename-fails"]).is_rename_failed());
        for refused in [
            &["--fault", "apps-standin", "--fault", "apps-standin:more"][..],
            &["--fault", "apps-standin:"],
            &["--fault", "apps-standin:all"],
            &["--fault", "rename-fails:1"],
            &["--fault", "rename-fails", "--fault", "rename-fails"],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
    }

    /// `guest-open:<outcome>` makes the hand-off of a pasted guest link end as that outcome, once.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_one_guest_open_outcome() {
        use crate::faults::GuestOpenOutcome;
        let guest_open = |arguments: &[&str]| {
            let Ok(Launch::Home(faults, None)) = parsed(arguments) else {
                panic!("{arguments:?} was refused");
            };
            faults.guest_open()
        };
        assert_eq!(guest_open(&[]), None);
        for (outcome, expected) in [
            ("handed", GuestOpenOutcome::Handed),
            ("app-missing", GuestOpenOutcome::AppMissing),
            ("not-handed", GuestOpenOutcome::NotHanded),
        ] {
            assert_eq!(
                guest_open(&["--fault", &format!("guest-open:{outcome}")]),
                Some(expected),
                "{outcome}"
            );
        }
        for refused in [
            &["--fault", "guest-open"][..],
            &["--fault", "guest-open:"],
            &["--fault", "guest-open:opened"],
            &["--fault", "guest-open:no-cli"],
            &[
                "--fault",
                "guest-open:handed",
                "--fault",
                "guest-open:not-handed",
            ],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
    }

    /// `update-check:<outcome>`, `update-install:<outcome>` and `update-timer:<first>:<every>`
    /// are each taken once; a timer of zero, or one that is not two plain numbers, is refused.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_the_update_faults_once() {
        use crate::faults::{UpdateCheckOutcome, UpdateInstallOutcome};
        let faults = |arguments: &[&str]| {
            let Ok(Launch::Home(faults, None)) = parsed(arguments) else {
                panic!("{arguments:?} was refused");
            };
            faults
        };
        let none = faults(&[]);
        assert_eq!(
            (
                none.update_check(),
                none.update_install_stand_in(),
                none.update_timer()
            ),
            (None, None, None)
        );
        for (outcome, expected) in [
            ("available", UpdateCheckOutcome::Available),
            ("up-to-date", UpdateCheckOutcome::UpToDate),
            ("failed", UpdateCheckOutcome::Failed),
        ] {
            let given = faults(&["--fault", &format!("update-check:{outcome}")]);
            assert_eq!(given.update_check(), Some(expected), "{outcome}");
        }
        for (outcome, expected) in [
            ("updated", UpdateInstallOutcome::Updated),
            ("failed", UpdateInstallOutcome::Failed),
        ] {
            let given = faults(&["--fault", &format!("update-install:{outcome}")]);
            assert_eq!(given.update_install_stand_in(), Some(expected), "{outcome}");
        }
        assert_eq!(
            faults(&["--fault", "update-timer:3000:20000"]).update_timer(),
            Some((3000, 20000))
        );
        for refused in [
            &["--fault", "update-check"][..],
            &["--fault", "update-check:newer"],
            &[
                "--fault",
                "update-check:available",
                "--fault",
                "update-check:failed",
            ],
            &["--fault", "update-install"],
            &["--fault", "update-install:installed"],
            &[
                "--fault",
                "update-install:updated",
                "--fault",
                "update-install:updated",
            ],
            &["--fault", "update-timer"],
            &["--fault", "update-timer:3000"],
            &["--fault", "update-timer:0:20000"],
            &["--fault", "update-timer:3000:0"],
            &["--fault", "update-timer:3s:20000"],
            &["--fault", "update-timer:3000:20000:1"],
            &["--fault", "update-timer:1:2", "--fault", "update-timer:3:4"],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
    }

    /// `launch-panic` makes the launch panic before any window, as an interface that crashes
    /// as it starts (issue #722), once.
    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_takes_the_launch_panic_once() {
        let Ok(Launch::Home(faults, None)) = parsed(&["--fault", "launch-panic"]) else {
            panic!("launch-panic was refused");
        };
        assert!(faults.is_launch_panic());
        let Ok(Launch::Home(none, None)) = parsed(&[]) else {
            panic!("no arguments were refused");
        };
        assert!(!none.is_launch_panic());
        for refused in [
            &["--fault", "launch-panic", "--fault", "launch-panic"][..],
            &["--fault", "launch-panic:1"],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
    }

    #[cfg(feature = "development")]
    fn parsed_stand_in(arguments: &[&str]) -> Option<crate::faults::StandIn> {
        let Ok(Launch::Home(faults, None)) = parsed(arguments) else {
            panic!("{arguments:?} was refused");
        };
        faults.host_standin()
    }

    #[cfg(feature = "development")]
    #[test]
    fn a_development_build_refuses_a_fault_it_does_not_know_or_one_given_twice() {
        for refused in [
            &["--fault", "list-failed", "--fault", "list-failed"][..],
            &["--fault", "list-slow:1", "--fault", "list-slow:2"],
            &["--fault", "list-slow"],
            &["--fault", "list-slow:"],
            &["--fault", "list-slow:-5"],
            &["--fault", "list-slow:5s"],
            &["--fault", "list-failed:1"],
            &["--fault", "hub-slow:1", "--fault", "hub-slow:2"],
            &["--fault", "hub-slow"],
            &["--fault", "hub-slow:2s"],
            &["--fault", "hub-failed", "--fault", "hub-failed"],
            &["--fault", "hub-no-cli"],
            &["--fault", "hub-code-slow"],
            &["--fault", "hub-code-slow:2s"],
            &["--fault", "hub-code-slow:1", "--fault", "hub-code-slow:2"],
            &["--fault", "hub-code-failed:1"],
            &["--fault", "hub-code-failed", "--fault", "hub-code-failed"],
            &["--fault", "pairing-hold"],
            &["--fault", "pairing-hold:1s"],
            &["--fault", "pairing-hold:1", "--fault", "pairing-hold:2"],
            &["--fault", "pairing-not-started:1"],
            &["--fault", "decode_error"],
        ] {
            assert_eq!(parsed(refused), Err(ArgError::Fault), "{refused:?}");
        }
        assert_eq!(parsed(&["--fault"]), Err(ArgError::MissingValue));
        for alongside in [ASK_QUIT, VERSION] {
            assert_eq!(
                parsed(&[alongside, "--fault", "list-failed"]),
                Err(ArgError::Unsupported)
            );
        }
    }
}
