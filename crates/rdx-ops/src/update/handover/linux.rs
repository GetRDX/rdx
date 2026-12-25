//! Starting the move in this account's desktop session (GNOME X11 or Wayland) on Linux.
//!
//! A host can be started only with the variables of that session, which a process outside it
//! (over SSH) does not have: logind names the account's graphical session, and the move runs
//! as a transient user unit of its own with that session's display (and on X11 its
//! authority), desktop and session id (`linux_startup::desktop_session_variables`). The unit is collected by systemd
//! once the move exits, so nothing is left to remove.
use std::path::Path;

/// Why the move was not started.
pub enum Unstarted {
    /// This account has no active GNOME X11 or Wayland session to start it in.
    NoDesktop,
    Failed,
}

/// A move that was started. Systemd collects its unit.
pub struct Started;

impl Started {
    pub fn remove(self) {}
}

/// Starts `program` with `args` in this account's desktop session.
pub fn start(program: &Path, args: &[&str], _requested: u64) -> Result<Started, Unstarted> {
    let variables =
        crate::linux_startup::desktop_session_variables().map_err(|_| Unstarted::NoDesktop)?;
    crate::linux_startup::start_in_desktop(program, args, &variables)
        .map(|()| Started)
        .map_err(|_| Unstarted::Failed)
}

/// Only a Windows host runs with administrator rights.
pub fn earlier_runs_elevated() -> bool {
    false
}
