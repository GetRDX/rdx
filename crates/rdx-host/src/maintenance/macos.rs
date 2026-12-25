//! The first stage on macOS (`native/first_stage.m`): started with this host's responsibility
//! for it disclaimed, so that macOS never lets the saved CLI, or anything it starts, use the
//! host's Screen Recording and Accessibility grants; and on a release host signed with a Team
//! ID, resumed from its suspended start only as a program of that Team. The disclaim is the
//! boundary; the Team rule is defence in depth against a file swapped while nothing of this
//! user's races the start, since any process of this user can resume a suspended child.
use super::Started;
use crate::lifecycle_log::log_lifecycle;
use rdx_session::UpdateRefusal;
use std::{
    ffi::{c_char, CStr, CString},
    io::{self, PipeReader},
    os::{
        fd::AsRawFd,
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::Path,
    ptr,
};

const STARTED: i32 = 0;
const NO_DISCLAIM: i32 = 1;
const UNSIGNED: i32 = 3;
/// The longest a release host waits for the system to judge the first stage's signature. A
/// check that takes longer starts nothing: the time is the first stage's to answer in, and a
/// first stage let run too late could start an updater that nobody hears of.
const SIGNATURE_WAIT_MS: u32 = 2_000;

/// What the host log says when this macOS cannot start a program apart from the host.
const NO_DISCLAIM_NOTE: &str =
    "remote update: refused; this macOS cannot start the saved rdx apart from the host's permissions";
/// What it says of a saved CLI that this host's Team did not sign.
const UNSIGNED_NOTE: &str =
    "remote update: refused; the saved rdx is not signed by this host's Team ID";

extern "C" {
    fn rdx_first_stage_spawn(
        path: *const c_char,
        argv: *const *const c_char,
        envp: *const *const c_char,
        output: i32,
        team: *const c_char,
        check_ms: u32,
        pid: *mut i32,
    ) -> i32;
    fn rdx_first_stage_host_team(out: *mut c_char, capacity: usize) -> i32;
}

/// A first stage this host started, waited for and reaped by it alone.
pub(super) struct Stage {
    pid: libc::pid_t,
    is_reaped: bool,
}

impl Started for Stage {
    fn has_exited(&mut self) -> io::Result<bool> {
        loop {
            let mut status = 0;
            // SAFETY: waits only for this host's own child, which nothing else reaps.
            let done = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if done == self.pid {
                self.is_reaped = true;
                return Ok(true);
            }
            if done == 0 {
                return Ok(false);
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                // It is no child of this host's any longer: never signal its number again.
                Some(libc::ECHILD) => {
                    self.is_reaped = true;
                    return Ok(true);
                }
                _ => return Err(error),
            }
        }
    }

    fn end_now(&mut self) {
        if self.is_reaped {
            return;
        }
        // SAFETY: the child is not reaped, so its number is still its own.
        unsafe { libc::kill(self.pid, libc::SIGKILL) };
        let mut status = 0;
        // SAFETY: as above; the loop ends once the child is reaped or is no child at all.
        while unsafe { libc::waitpid(self.pid, &mut status, 0) } < 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
        {}
        self.is_reaped = true;
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.end_now();
    }
}

/// The Team ID the CLI must be signed by: on a release host, its own where its signature
/// names one. A development host's CLI is built without a Team's signature (only its apps
/// are signed), so a development host, and a host signed without a Team ID, require none and
/// keep the checks of the saved path alone. A signature that cannot be read refuses.
pub(super) fn required_team() -> Result<Option<String>, UpdateRefusal> {
    if rdx_control::CHANNEL == "development" {
        return Ok(None);
    }
    host_team().map_err(|()| UpdateRefusal::Failed)
}

/// This process's Team ID, where its signature names one.
fn host_team() -> Result<Option<String>, ()> {
    let mut team = [0 as c_char; 32];
    // SAFETY: the buffer outlives the call, which writes at most its length, NUL included.
    match unsafe { rdx_first_stage_host_team(team.as_mut_ptr(), team.len()) } {
        0 => Ok(None),
        // SAFETY: on 1 the buffer holds a NUL-terminated Team ID.
        1 => unsafe { CStr::from_ptr(team.as_ptr()) }
            .to_str()
            .map(|team| Some(team.to_owned()))
            .map_err(drop),
        _ => Err(()),
    }
}

/// Starts `program` with `args`, this host's environment and its output on a pipe, apart
/// from this host's privacy grants, and, where `team` is set, resumed from a suspended start
/// only once the process holds a program that Team signed. A macOS that cannot start it apart is refused as a failure to start, and a program
/// of another Team as a CLI the host does not know; each says so once in the host log.
pub(super) fn start(
    program: &Path,
    args: &[&str],
    team: Option<&str>,
) -> Result<(Stage, PipeReader), UpdateRefusal> {
    let failed = UpdateRefusal::Failed;
    let path = CString::new(program.as_os_str().as_bytes()).map_err(|_| failed)?;
    let words = arguments(&path, args).ok_or(failed)?;
    let environment = environment().ok_or(failed)?;
    let team = team.map(CString::new).transpose().map_err(|_| failed)?;
    let (output, input) = std::io::pipe().map_err(|_| failed)?;
    let (argv, envp) = (null_ended(&words), null_ended(&environment));
    let mut pid = 0;
    // SAFETY: every pointer lives until the call returns, and both lists end with NULL.
    let started = unsafe {
        rdx_first_stage_spawn(
            path.as_ptr(),
            argv.as_ptr(),
            envp.as_ptr(),
            input.as_raw_fd(),
            team.as_ref().map_or(ptr::null(), |team| team.as_ptr()),
            SIGNATURE_WAIT_MS,
            &mut pid,
        )
    };
    // Only the child keeps the writing end, so the reader ends when the child does.
    drop(input);
    outcome(started, pid).map(|stage| (stage, output))
}

/// What a start's answer from the native code means for the hand-over.
fn outcome(started: i32, pid: libc::pid_t) -> Result<Stage, UpdateRefusal> {
    match started {
        STARTED => Ok(Stage {
            pid,
            is_reaped: false,
        }),
        NO_DISCLAIM => {
            log_lifecycle(NO_DISCLAIM_NOTE);
            Err(UpdateRefusal::Failed)
        }
        UNSIGNED => {
            log_lifecycle(UNSIGNED_NOTE);
            Err(UpdateRefusal::NoCli)
        }
        _ => Err(UpdateRefusal::Failed),
    }
}

/// The program's words: its path first, as a start through `Command` gives it.
fn arguments(path: &CString, args: &[&str]) -> Option<Vec<CString>> {
    let rest = args.iter().map(|arg| CString::new(*arg).ok());
    std::iter::once(Some(path.clone())).chain(rest).collect()
}

/// This host's environment, which the first stage inherits as before.
fn environment() -> Option<Vec<CString>> {
    std::env::vars_os()
        .map(|(name, value)| {
            let mut pair = name.into_vec();
            pair.push(b'=');
            pair.extend(value.into_vec());
            CString::new(pair).ok()
        })
        .collect()
}

fn null_ended(strings: &[CString]) -> Vec<*const c_char> {
    strings
        .iter()
        .map(|string| string.as_ptr())
        .chain([ptr::null()])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    type Responsible = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

    /// The process macOS holds responsible for `pid`'s privacy access, as libquarantine says.
    fn responsible_for(pid: libc::pid_t) -> libc::pid_t {
        let name = c"responsibility_get_pid_responsible_for_pid";
        // SAFETY: looks up a function of the system's libraries by its name.
        let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        assert!(!found.is_null(), "this macOS has no responsibility query");
        // SAFETY: the symbol is libquarantine's `pid_t (pid_t)`.
        let query = unsafe { std::mem::transmute::<*mut libc::c_void, Responsible>(found) };
        // SAFETY: a pure query of a process number.
        unsafe { query(pid) }
    }

    fn is_reaped(pid: libc::pid_t) -> bool {
        let mut status = 0;
        // SAFETY: asks after a process number without waiting.
        let done = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        done < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
    }

    /// The first stage answers for its own privacy access, and so does everything it starts:
    /// the disclaim makes it the root of its own responsibility, which its children inherit,
    /// so macOS never lets them use the host's grants. Judged by the stage and the child it
    /// starts, whatever answers for this test itself.
    #[test]
    fn the_first_stage_answers_for_itself_and_for_what_it_starts() {
        let script = "/bin/sleep 600 & echo $!; wait";
        let (stage, output) = start(Path::new("/bin/sh"), &["-c", script], None).unwrap();
        let mut line = String::new();
        BufReader::new(output).read_line(&mut line).unwrap();
        let child: libc::pid_t = line.trim().parse().unwrap();
        let (stage_answers, child_answers) = (responsible_for(stage.pid), responsible_for(child));
        // SAFETY: the stage's own child, alive until the stage waits for it.
        unsafe { libc::kill(child, libc::SIGKILL) };
        let pid = stage.pid;
        drop(stage);
        assert!(is_reaped(pid), "the first stage was left to the host");
        assert_eq!(stage_answers, pid, "the host answers for its first stage");
        assert_eq!(
            child_answers, pid,
            "what the first stage starts answers to it"
        );
    }

    /// A release host signed with a Team ID lets only a program that Team signed out of its
    /// suspended start, judged by the process it started: a program Apple signed, or one
    /// signed ad hoc as this test is, is ended there and reaped, and does nothing while nothing
    /// else resumes it. A Team ID that is not one starts nothing. (A process of this user that
    /// races the start can resume it; the disclaim, not this rule, keeps the host's grants from
    /// it.)
    #[test]
    fn a_program_of_another_team_is_ended_before_it_runs() {
        let trace =
            std::env::temp_dir().join(format!("rdx-first-stage-{}.ran", std::process::id()));
        let script = format!("echo ran > '{}'", trace.display());
        let this_test = std::env::current_exe().unwrap();
        for (program, args) in [
            (Path::new("/bin/sh"), vec!["-c", script.as_str()]),
            (this_test.as_path(), vec!["--list"]),
        ] {
            let refused = start(program, &args, Some("ABCDE12345")).err();
            assert_eq!(refused, Some(UpdateRefusal::NoCli), "{}", program.display());
        }
        let malformed = start(
            Path::new("/bin/sh"),
            &["-c", script.as_str()],
            Some("abc\""),
        );
        assert_eq!(malformed.err(), Some(UpdateRefusal::Failed));
        let has_run = trace.exists();
        let _ = std::fs::remove_file(&trace);
        assert!(!has_run, "a refused program ran");
    }

    /// A host whose signature names no Team ID (this test is signed ad hoc, or not at all)
    /// reads as one: a release host built so would still hand over. On the development
    /// channel, where the gate runs this, `required_team` returns before it reads the
    /// signature, so only `host_team` is judged there.
    #[test]
    fn a_host_signed_without_a_team_requires_none() {
        assert_eq!(host_team(), Ok(None));
        assert_eq!(required_team(), Ok(None));
    }
}
