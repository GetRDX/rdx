//! A host that an earlier build of rdx started, before each account had its own runtime
//! directory and pipe names, keeps its sockets (its pipe on Windows) where this build does not
//! look. This build neither reaches nor stops it, and would start a second host beside it, so
//! the commands that start or stop this computer's host refuse while one runs and name
//! `rdx update`, which stops it with the earlier build and starts it again with this one
//! (`docs/client-owner.md`, "Where the local endpoints are").
//!
//! Transitional: this module and `rdx_control::earlier_build_host_runs` are removed once the
//! owner's machines all run builds that keep their endpoints in the per-account places.

/// What a command that would start or stop the host says while an earlier build's host runs.
/// `rdx update` moves that host onto this build by itself (`update::handover`), with the copy
/// of the earlier build it keeps out of sight, so that is the one thing to run.
pub const STILL_RUNNING: &str = "A host started by an earlier build of rdx is still running, \
and this rdx cannot reach it. Run rdx update: it restarts that host with this build, set up as \
it was.";

/// Refuses while a host of an earlier build of rdx runs for this account. On Windows a
/// command that stops the host (`is_stop`: `host down`, `host --daemon-remove`) stops such a
/// host itself where no host of this build runs: it speaks the same control protocol, only on
/// a pipe of the earlier name (`rdx_control::reach_earlier_build_host`). A Mac's or a Linux
/// computer's earlier host keeps its socket in another folder, which this build does not
/// reach, and `rdx update` stops it with the earlier build's own copy.
pub fn refuse_while_running(is_stop: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    if is_stop && rdx_control::reach_earlier_build_host() {
        return Ok(());
    }
    #[cfg(not(target_os = "windows"))]
    let _ = is_stop;
    if rdx_control::earlier_build_host_runs() {
        Err(STILL_RUNNING.to_owned())
    } else {
        Ok(())
    }
}
