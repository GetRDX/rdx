//! Starting the move in this account's signed-in Windows session.
//!
//! Where this process runs in that session, the move is started apart from it, as an update a
//! host hands over starts its updater. Elsewhere (over SSH, which runs in session 0) it is a
//! task of this account with no trigger, at the account's standard rights, registered under a
//! name of its own and run once in the account's active session: Task Scheduler starts a task
//! with an interactive token only in a session where that account is signed in. The task is
//! removed once the move reported back; one whose move did not is left, and starts nothing by
//! itself.
use rdx_windows_task::{TaskDefinition, TaskName, TaskScheduler};
use std::path::Path;

/// Why the move was not started.
pub enum Unstarted {
    /// This account has no signed-in desktop session to start it in.
    NoDesktop,
    Failed,
}

/// A move that was started, and what is left of how it was started.
pub enum Started {
    Apart,
    Task(TaskDefinition),
}

impl Started {
    /// Removes the task the move ran as, once it has ended.
    pub fn remove(self) {
        if let Self::Task(definition) = self {
            if let Ok(scheduler) = TaskScheduler::connect() {
                let _ = scheduler.remove_owned(&definition);
            }
        }
    }
}

/// Starts `program` with `args` in this account's desktop session. `requested` names its task.
pub fn start(program: &Path, args: &[&str], requested: u64) -> Result<Started, Unstarted> {
    if crate::windows_startup::require_active_gui_owner().is_ok() {
        return super::remote::start_apart(program, args)
            .map(|()| Started::Apart)
            .map_err(|_| Unstarted::Failed);
    }
    let session =
        crate::windows_startup::desktop_session_elsewhere().ok_or(Unstarted::NoDesktop)?;
    let scheduler = TaskScheduler::connect().map_err(|_| Unstarted::Failed)?;
    let name = TaskName::new(&format!("RDX Update {} {requested}", rdx_control::CHANNEL))
        .map_err(|_| Unstarted::Failed)?;
    let executable = program.to_str().ok_or(Unstarted::Failed)?;
    let arguments = args.join(" ");
    let definition = TaskDefinition::new(
        name,
        executable,
        &arguments,
        scheduler.account_sid().clone(),
    )
    .map_err(|_| Unstarted::Failed)?
    .run_only_on_demand();
    scheduler
        .register_if_absent(&definition)
        .map_err(|_| Unstarted::Failed)?;
    if scheduler.run_owned(&definition, session).is_err() {
        let _ = scheduler.remove_owned(&definition);
        return Err(Unstarted::Failed);
    }
    Ok(Started::Task(definition))
}

/// Whether this account's sign-in task runs the host with administrator rights, for a host of
/// an earlier build, which this build cannot ask itself.
pub fn earlier_runs_elevated() -> bool {
    crate::windows_startup::sign_in_privileges() == Some(rdx_windows_task::Privileges::Highest)
}
