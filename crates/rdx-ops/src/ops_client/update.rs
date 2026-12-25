//! In-process update check, whole-app self-update, repair, and remote host update for
//! [`super::OpsClient`].

use rdx_control::app_bridge::{Answer, Done, UpdateCheck};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use rdx_control::interface::{UpdateFailure, UPDATE_FAILED_ARG};
use rdx_words::app_bridge as words;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use std::process::{Command, Stdio};

/// Result of an in-process app update (`OpsClient::update_app`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    /// GUI-safe summary answer (`Done { ok, lines }`).
    pub done: Done,
    /// `true` when the calling GUI should immediately quit so the swapped build (macOS/Linux
    /// `--reopen-app`) or detached Windows updater helper (`--apply-app-update`) can finish
    /// relaunching the new build.
    pub should_exit: bool,
}

/// Checks whether the channel has published a newer build, worded for the GUI.
pub fn check() -> Answer {
    check_for_app_words(crate::update::check_for_app())
}

/// Installs the channel's newest build directly in-process.
pub fn install(app_pid: Option<u32>) -> UpdateOutcome {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    let program = crate::update::running_program();
    let mut out = Vec::new();
    let run = crate::update::run_for_app(app_pid, &mut out);
    let (should_exit, installed_program, raw_done) = match run {
        Ok(outcome) => (
            outcome.should_exit,
            outcome.installed_program,
            Done {
                ok: true,
                lines: super::text_lines(&out),
            },
        ),
        Err(error) => {
            let mut lines = super::text_lines(&out);
            lines.extend(super::text_lines(error.as_bytes()));
            (false, None, Done { ok: false, lines })
        }
    };
    let done = update_for_app(raw_done);

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        if should_exit && !cfg!(target_os = "windows") {
            // macOS/Linux in-process self-update: the new bundle is already swapped in place;
            // spawn its `--reopen-app <self_pid>` so it waits for us to quit and opens the new UI.
            if let Some(pid) = app_pid {
                let target = installed_program
                    .as_deref()
                    .or_else(|| program.as_ref().ok().map(std::path::PathBuf::as_path));
                if let Some(target) = target {
                    let words = reopen_words(pid, None);
                    let _ = own_command(target)
                        .args(words)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                }
            }
        } else if !should_exit {
            // External-caller compatibility: if another process asked with its PID and has
            // already exited (e.g. closed before a failed swap), reopen it with the failure kind.
            if let Ok(program) = program {
                reopen_after(
                    app_pid,
                    &done,
                    &mut crate::update::has_ended,
                    &mut || crate::update::in_place(&program),
                    &mut |words| {
                        let _ = own_command(&program)
                            .args(words)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn();
                    },
                );
            }
        }
    }

    UpdateOutcome { done, should_exit }
}

/// Reinstalls the RDX app directly in-process for `app_pid`, returning a GUI-safe [`Done`].
pub fn repair(app_pid: Option<u32>) -> Done {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let mut out = Vec::new();
        let res = crate::update::run(
            crate::update::Command::Repair { for_app: app_pid },
            &mut out,
        );
        repair_for_app(super::done_from_run(res, out))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = app_pid;
        Done {
            ok: false,
            lines: vec![words::NOT_ON_THIS_PLATFORM.to_owned()],
        }
    }
}

/// Convenience boolean wrapper for native viewer shell repair alerts.
pub fn repair_app(app_pid: Option<u32>) -> bool {
    repair(app_pid).ok
}

/// Checks or triggers an update of another computer's host directly in-process.
pub fn remote(machine: &str, check: bool) -> Answer {
    let Some(machine) = super::not_a_flag(machine) else {
        return Answer::Refused {
            sentence: words::UNREADABLE_NAME.to_owned(),
        };
    };
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        if matches!(crate::installed_viewer::machine(machine), Ok(None)) {
            return Answer::Refused {
                sentence: words::REMOTE_IS_THIS_COMPUTER.to_owned(),
            };
        }
        let mut out = Vec::new();
        let res = crate::update::run(
            crate::update::Command::Remote {
                machine: machine.to_owned(),
                is_check: check,
            },
            &mut out,
        );
        Answer::Done(super::done_from_run(res, out))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (machine, check);
        Answer::Refused {
            sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
        }
    }
}

fn check_for_app_words(found: Result<UpdateCheck, String>) -> Answer {
    match found {
        Ok(check) if check.published.is_none() => Answer::UpdateCheck(UpdateCheck {
            sentence: words::UPDATED.to_owned(),
            ..check
        }),
        Ok(check) => Answer::UpdateCheck(check),
        Err(_) => Answer::Refused {
            sentence: words::UPDATE_CHECK_FAILED.to_owned(),
        },
    }
}

fn repair_for_app(done: Done) -> Done {
    let sentence = if done.ok {
        words::REPAIRED
    } else {
        words::REPAIR_FAILED
    };
    Done {
        ok: done.ok,
        lines: vec![sentence.to_owned()],
    }
}

fn update_for_app(done: Done) -> Done {
    use rdx_words::update::moving;
    let said = |line: &str| done.lines.iter().any(|printed| printed == line);
    let locked = |line: &String| line.contains("which this account cannot change");
    let sentence = if !done.ok && done.lines.iter().any(locked) {
        words::UPDATE_APP_FOLDER_LOCKED
    } else if !done.ok && said(rdx_words::update::WINDOW_BUSY) {
        words::UPDATE_WINDOW_BUSY
    } else if !done.ok {
        words::UPDATE_FAILED
    } else if said(moving::MOVED) {
        words::UPDATED_HOSTING_RESTARTED
    } else if said(moving::ELEVATED) {
        words::UPDATED_HOSTING_ELEVATED
    } else if [
        moving::NOT_STOPPED,
        moving::STARTED_EARLIER,
        moving::NOT_STARTED,
        moving::NOTHING_RUNNING,
        moving::STILL_GOING,
        moving::NOT_BEGUN,
        moving::NO_DESKTOP,
        moving::FOREGROUND,
        moving::ANOTHER_COPY,
        moving::UNKNOWN,
    ]
    .into_iter()
    .any(said)
    {
        words::UPDATED_HOSTING_NOT_RESTARTED
    } else {
        words::UPDATED
    };
    Done {
        ok: done.ok,
        lines: vec![sentence.to_owned()],
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn own_command(program: &std::path::Path) -> Command {
    #[cfg(target_os = "windows")]
    {
        rdx_windows_lifetime::windowless_command(program)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new(program)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn reopen_after(
    app_pid: Option<u32>,
    answered: &Done,
    has_ended: &mut dyn FnMut(u32) -> bool,
    in_place: &mut dyn FnMut() -> crate::update::InPlace,
    start: &mut dyn FnMut(Vec<String>),
) {
    if let Some(pid) = app_pid.filter(|&pid| has_ended(pid)) {
        let failure =
            failure_of(answered).filter(|_| in_place() != crate::update::InPlace::Another);
        start(reopen_words(pid, failure));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn failure_of(answered: &Done) -> Option<UpdateFailure> {
    if answered.ok {
        return None;
    }
    let kind = answered
        .lines
        .iter()
        .find_map(|line| UpdateFailure::of_sentence(line));
    Some(kind.unwrap_or(UpdateFailure::Failed))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn reopen_words(pid: u32, failure: Option<UpdateFailure>) -> Vec<String> {
    let mut words = vec![
        "update".to_owned(),
        crate::update::REOPEN_APP.to_owned(),
        pid.to_string(),
    ];
    if let Some(failure) = failure {
        words.extend([UPDATE_FAILED_ARG.to_owned(), failure.word().to_owned()]);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_update_lines_to_gui_safe_sentences() {
        use rdx_words::update::moving;
        let map = |ok: bool, lines: &[&str]| {
            update_for_app(Done {
                ok,
                lines: lines.iter().map(|s| (*s).to_owned()).collect(),
            })
        };
        assert_eq!(
            map(true, &["Installed.", moving::MOVED]).lines,
            [words::UPDATED_HOSTING_RESTARTED]
        );
        assert_eq!(
            map(true, &["Installed.", moving::ELEVATED]).lines,
            [words::UPDATED_HOSTING_ELEVATED]
        );
        assert_eq!(
            map(true, &["Installed.", moving::NOT_STARTED]).lines,
            [words::UPDATED_HOSTING_NOT_RESTARTED]
        );
        assert_eq!(map(true, &["Installed."]).lines, [words::UPDATED]);
        assert_eq!(
            map(false, &[rdx_words::update::WINDOW_BUSY]).lines,
            [words::UPDATE_WINDOW_BUSY]
        );
        assert_eq!(
            map(
                false,
                &["RDX is in /opt, which this account cannot change (EACCES)."]
            )
            .lines,
            [words::UPDATE_APP_FOLDER_LOCKED]
        );
        assert_eq!(map(false, &["network error"]).lines, [words::UPDATE_FAILED]);
    }
}
