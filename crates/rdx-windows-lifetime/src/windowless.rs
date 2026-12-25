//! The one way RDX makes a `std` or `tokio` `Command` on Windows: without a console window.
//!
//! A console program started by a process that has no console of its own (the RDX app, the
//! sign-in startup owner) gets a new console window, which shows over the
//! desktop and takes the keyboard focus for as long as the child runs. Started from a
//! terminal, the child would share the terminal's console instead. Every such child is started
//! with `CREATE_NO_WINDOW`, so neither happens: it gets a console that has no window, whatever
//! started RDX. A child whose output RDX reads gets it through its pipes as before.
//!
//! The launches that call `CreateProcessW` or `ShellExecuteExW` themselves keep flags of their
//! own: `JobChild` (`windows_job.rs`) starts `rdx-host` with `CREATE_NO_WINDOW` for a detached
//! or interface start and attached to the terminal's console for a foreground `rdx host`, as
//! intended; `spawn_breaking_away` passes the flags its caller gives (`CREATE_NO_WINDOW` from
//! `rdx host --detach`); and the firewall helper in `rdx-win-desktop/native/firewall.cpp`
//! starts PowerShell hidden. `scripts/test_windows_child_windows.py` names every
//! `Command::new`, process `Command` alias and `creation_flags` call a Windows build compiles
//! outside this file (and, for flags, `windows_job.rs`).

use std::{ffi::OsStr, os::windows::process::CommandExt, process::Command};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
};

/// A command that starts `program` without a console window. A caller that sets creation flags
/// of its own replaces these, and must keep `CREATE_NO_WINDOW` among them.
pub fn windowless_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// A detached command that starts `program` in its own process group without a console window,
/// so it survives the parent exiting (used for the self-update helper).
pub fn detached_windowless_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    command
}
