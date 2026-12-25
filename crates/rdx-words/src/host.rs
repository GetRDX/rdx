//! The words of hosting a Windows desktop with administrator rights (`rdx host --daemon
//! --elevated`), and of the remote input Windows kept from a host that runs without them.
//! Windows keeps input that a process sends from reaching a window that runs with more rights
//! than that process (User Interface Privilege Isolation), so a host without administrator
//! rights cannot type into or click an elevated window. A host with them runs from a copy of
//! RDX under Program Files that only administrators can change, never from the account's own
//! files, which any program of the account could replace. Also the words of a pairing code
//! that a host already running in the background gives a later command.

/// A flag given twice, or both flags of the pair.
pub const ELEVATED_ONCE: &str = "Use either --elevated or --no-elevated once.";

/// The flags with anything but a sign-in start.
pub const ELEVATED_DAEMON_ONLY: &str = "Invalid arguments. --elevated and --no-elevated apply \
    to rdx host --daemon. A host started from an administrator console already runs with \
    administrator rights.";

/// The flags on macOS and Linux.
pub const ELEVATED_WINDOWS_ONLY: &str = "--elevated and --no-elevated apply to Windows hosting \
    only. No host state changed.";

/// The account cannot run anything with administrator rights.
pub const ELEVATED_NOT_ADMINISTRATOR: &str = "This Windows account is not an administrator, so \
    RDX cannot host with administrator rights. No startup changes were made.";

/// The process runs where Windows cannot show its approval prompt (SSH, session 0).
pub const ELEVATED_NO_DESKTOP: &str = "Windows cannot ask for administrator approval in this \
    session (it has no desktop). Run this from a desktop session. No startup changes were \
    made.";

/// Windows' approval prompt was answered no, or closed.
pub const ELEVATED_DECLINED: &str = "Administrator approval was declined. No startup changes \
    were made.";

/// The elevated step did not start, or failed and left nothing behind.
pub const ELEVATED_FAILED: &str = "The sign-in task could not be changed with administrator \
    rights. No startup changes were made.";

/// The elevated step ran (or may still be running) but its result could not be read back.
pub const ELEVATED_UNCONFIRMED: &str = "Windows approved the change, but RDX could not confirm \
    what it did to sign-in startup. Run rdx host status to see whether RDX starts at sign-in; \
    rdx host --daemon-remove removes it.";

/// A removal of the elevated sign-in task after the host was stopped, declined or failed.
pub const ELEVATED_REMOVAL_NOT_APPROVED: &str = "Hosting stopped, but the sign-in task runs \
    with administrator rights and removing it needs administrator approval, which was not \
    given. RDX still starts at sign-in; run rdx host --daemon-remove again to remove it.";

/// What `rdx host --daemon` says before it asks Windows for approval.
pub const ELEVATED_ASKING: &str = "Asking Windows for administrator approval to copy RDX to \
    Program Files and run it at sign-in with administrator rights...";

/// What removing the task that runs with administrator rights says before it asks.
pub const ELEVATED_ASKING_REMOVAL: &str = "Asking Windows for administrator approval to remove \
    the sign-in task that runs with administrator rights, and RDX's copy in Program Files...";

/// `--elevated` or `--no-elevated` on an installed task at the other run level.
pub const ELEVATED_SWITCHING: &str = "Changing whether RDX runs with administrator rights: \
    hosting stops, and sign-in startup is removed and set up again.";

/// The removal of a switch went through, the install at the new level did not.
pub const ELEVATED_SWITCH_INCOMPLETE: &str = "The sign-in task of the earlier setting was \
    already removed, so RDX no longer starts at sign-in. Run rdx host --daemon to set it up \
    again.";

/// `rdx host --daemon` over a sign-in task that runs another build of RDX.
pub const STARTUP_UPDATING: &str = "Updating sign-in startup to this build of RDX: hosting \
    stops, and sign-in startup is removed and set up again.";

/// `rdx host --detach` beside a sign-in task that runs another build of RDX.
pub const STARTUP_OTHER_BUILD: &str = "Sign-in startup runs another build of RDX. Run rdx host \
    --daemon to move it to this build.";

/// The removal of an update went through, the install of the new build did not.
pub const STARTUP_UPDATE_INCOMPLETE: &str = "The sign-in task of the earlier build was already \
    removed, so RDX no longer starts at sign-in. Run rdx host --daemon to set it up again.";

/// After an install that failed once its task with administrator rights was registered.
pub const ELEVATED_ROLLED_BACK: &str = "RDX removed the sign-in task with administrator \
    rights that this install had registered.";

/// The same, when that task could not be removed.
pub const ELEVATED_ROLLBACK_FAILED: &str = "The sign-in task with administrator rights that \
    this install registered could not be removed; run rdx host --daemon-remove to remove it.";

/// `rdx host --daemon-remove` removed a task with administrator rights that a failed install
/// left without its record.
pub const ELEVATED_ORPHAN_REMOVED: &str = "Removed a sign-in task with administrator rights \
    that an unfinished install had left. RDX will no longer start at sign-in.";

/// The task with administrator rights is gone, but the copy it ran could not be deleted,
/// most likely because a program in it was still running.
pub fn copy_retained(folder: &str) -> String {
    format!(
        "RDX's administrator-only copy in {folder} could not be deleted. Nothing starts it any \
         more; delete the folder from an administrator console once nothing in it runs."
    )
}

/// The line under the join line of a host that runs with administrator rights.
pub const HOSTING_ELEVATED: &str = "Hosting with administrator rights: anyone allowed to join \
    this PC also controls windows that run as administrator. RDX runs from a copy in Program \
    Files that only administrators can change, but other programs running as this Windows \
    account can still influence the host, for example through its saved LAN pairings, so use \
    --elevated only on an account whose programs you trust.";

/// `rdx host status` of a Windows host, by its own process token.
pub const STATUS_ELEVATED: &str = "It runs with administrator rights: anyone allowed to join \
    also controls windows that run as administrator.";
pub const STATUS_NOT_ELEVATED: &str = "It runs without administrator rights: windows that run \
    as administrator do not take its input.";
pub const STATUS_ELEVATION_UNREAD: &str =
    "Whether it runs with administrator rights could not be read.";

/// The host's note at the end of a session in which Windows kept remote input from the
/// desktop: a window in front ran with more rights than the host.
pub fn input_refused(events: u64) -> String {
    let noun = if events == 1 { "event" } else { "events" };
    format!(
        "Windows kept {events} remote input {noun} from the desktop, likely because the window \
         it was for runs as administrator. rdx host --daemon --elevated hosts with \
         administrator rights."
    )
}

/// A Windows command that changes sign-in startup or stops the sign-in host runs only in the
/// account's own active desktop session (not over SSH, and not beside another signed-in
/// account). `rdx update` restarts the host with a new build from anywhere by itself.
pub const STARTUP_NEEDS_DESKTOP_INSTALL: &str = "Setting up hosting at sign-in works only from a terminal on this PC's own desktop, while no other account is signed in (not over SSH). No startup changes were made.";
pub const STARTUP_NEEDS_DESKTOP_STOP: &str = "Stopping the sign-in host works only from a terminal on this PC's own desktop, while no other account is signed in (not over SSH). No host was stopped. To move hosting to a new build from anywhere, run rdx update.";
pub const STARTUP_NEEDS_DESKTOP_REMOVE: &str = "Removing hosting at sign-in works only from a terminal on this PC's own desktop, while no other account is signed in (not over SSH). No startup registration was removed. To move hosting to a new build from anywhere, run rdx update.";

/// A background host gives a pairing code to another command of the account only while that
/// command runs with at least the host's rights: a code lets a device in that then controls
/// what the host's input reaches, and an elevated host's reaches windows that run as
/// administrator. Said in place of a code by a command without them, on Windows.
pub const CODE_NEEDS_ELEVATION: &str = "This PC's host runs with administrator rights, so it \
    gives a pairing code only to an rdx that runs as administrator too. Run rdx host up from a \
    terminal run as administrator, or rdx tui there and press c.";

/// What a start says in place of a code where its output is no terminal: a code printed
/// where nobody reads it would open pairing on this network for nobody.
pub const CODE_WITHHELD: &str =
    "No new pairing invitation requested without an interactive terminal.";

/// `rdx host --detach` beside a host that already runs in the background asks for no code.
pub const NO_CODE_REQUESTED: &str = "No new pairing code was requested. Run rdx host up for one.";

/// `rdx host --detach` on Windows beside a host that a terminal or `rdx tui` keeps alive:
/// that host moves to a background owner as it runs, as a macOS host moves to the background.
pub const MOVING_TO_BACKGROUND: &str =
    "RDX is hosting this PC from another terminal or rdx tui. Moving that host to the background…";

/// What the terminal whose host moved to the background says as it lets go of it.
pub const MOVED_FROM_TERMINAL: &str = "Hosting moved to the background and continues after this terminal closes. Stop it with rdx host down.";

/// Where the moved host stays in the Windows job around the terminal or interface it was
/// started from, which does not end its processes when it closes. A process never leaves a
/// job it is in, and Windows names no job further out.
pub const MOVED_IN_JOB: &str = "The host stays in the Windows job of the terminal or rdx tui it was started from (for example a scheduled task's). Closing that does not stop it, but software that ends every process in that job, or in a job around it, does. rdx host --daemon starts a host outside it.";

/// Why a host was not moved to the background: it is stopping.
pub const MOVE_STOPPING: &str =
    "The host is stopping, so it was not moved to the background. No host state changed.";
/// ... it is in the background already.
pub const MOVE_ALREADY_BACKGROUND: &str =
    "RDX is already hosting this PC in the background. Nothing changed.";
/// ... another command is moving it.
pub const MOVE_BUSY: &str =
    "Another command is already moving this PC's host to the background. No host state changed.";
/// ... the command runs below the host's rights. Its lease would give every pairing code the
/// host issues, which an elevated host gives only to commands with administrator rights.
pub const MOVE_NEEDS_ELEVATION: &str = "This PC's host runs with administrator rights, so only an rdx that runs as administrator too can move it to the background. Run rdx host --detach from a terminal run as administrator. No host state changed.";
/// ... the terminal or interface that keeps it runs inside a Windows job that ends its
/// processes when it closes, and the host is in that job too.
pub const MOVE_KEPT_IN_JOB: &str = "RDX is hosting this PC from another terminal or rdx tui that runs inside a Windows job (for example a scheduled task's) that would end the host when it closes, so the host cannot move to the background. Stop it there (Ctrl+C, or x in rdx tui) or with rdx host down, then run rdx host --detach again. No host state changed.";
/// ... whether that job would end the host could not be read.
pub const MOVE_JOB_UNREADABLE: &str = "RDX is hosting this PC from another terminal or rdx tui, and whether the Windows job it runs in would end the host when it closes could not be read, so the host was not moved to the background. Stop it there (Ctrl+C, or x in rdx tui) or with rdx host down, then run rdx host --detach again. No host state changed.";
/// ... the terminal or interface could not hand over the host's job.
pub const MOVE_HAND_OVER_FAILED: &str = "The terminal or rdx tui that hosts this PC could not hand its host over, so it goes on hosting there. No host state changed.";
/// The background owner could not take the host it was offered, which then stays with the
/// terminal or interface that keeps it.
pub const MOVE_NOT_TAKEN: &str = "The host was not moved to the background and goes on hosting where it was. No host state changed.";
/// The host was handed over, and whether it then ran on could not be confirmed. A host that
/// took the background owner's lease and lost it at once stops, although the terminal or
/// interface it moved from was told that it moved and said that hosting continues.
pub const MOVE_UNCONFIRMED: &str = "Moving the host to the background was not confirmed. The host may have stopped, even if the terminal or rdx tui it was started from said that hosting continues. Run rdx host status to see whether it still runs.";

/// `s` or "Keep hosting in the background" in `rdx tui` on Windows, where the interface runs
/// inside a Windows job that ends its processes when it closes, or whose settings cannot be
/// read: the host it started is in that job too and may not outlive it, so it is not moved.
pub const TUI_HOST_KEPT_IN_JOB: &str = "This interface runs inside a Windows job that could end its host when it closes, so the host cannot move to the background. Stop it (x) first.";
/// Under "Keep hosting in the background and quit" on the quit card where that is so. It
/// fits the card's width.
pub const TUI_KEEP_KEPT_IN_JOB: &str = "Not here: this interface's job could end the host.";
/// `d` in `rdx tui` on Windows while the interface hosts: sign-in startup starts a host of its
/// own, which cannot start beside this one.
pub const TUI_STARTUP_BESIDE_OWN_HOST: &str =
    "This interface is hosting. Stop it (x) before hosting at sign-in.";

pub const LIST_USAGE: &str = "Usage: rdx host list --all [--json] [--redact]";

pub const LIST_PROCESSES: &str = "Host processes";
pub const LIST_REGISTRATIONS: &str = "Daemon registrations";
pub const LIST_HOLDERS: &str = "Who holds port 49379";
pub const LIST_NONE: &str = "none";
pub const LIST_UNREAD: &str = "unread";
pub const LIST_INCOMPLETE: &str = "not every process could be read";
pub const LIST_UNKNOWN_PROCESS: &str = "unknown process";
pub const LIST_REDACTED: &str = "redacted";
pub const LIST_NOT_THIS_OS: &str = "not this operating system";

pub const LIST_STALE: &str = "stale";
pub const LIST_ABSENT: &str = "absent";
pub const LIST_UNREADABLE: &str = "unreadable";
pub const LIST_STOPPED: &str = "stopped";
pub const LIST_STARTED: &str = "started";
pub const LIST_REGISTERED: &str = "registered";
pub const LIST_HIGHEST: &str = "highest";
pub const LIST_LIMITED: &str = "limited";
pub const LIST_ENABLED: &str = "enabled";
pub const LIST_NOT_REGISTERED: &str = "not registered";
pub const LIST_REQUIRES_APPROVAL: &str = "requires approval";
pub const LIST_NOT_FOUND: &str = "not found";
pub const LIST_NOT_INSTALLED: &str = "not installed";
pub const LIST_INACTIVE: &str = "inactive";
pub const LIST_EXITED: &str = "exited";
pub const LIST_RUNNING: &str = "running";
pub const LIST_TERMINAL: &str = "terminal";
pub const LIST_DETACHED: &str = "detached";
pub const LIST_DAEMON: &str = "daemon";
pub const LIST_UNKNOWN_SEAT: &str = "unknown";
pub const LIST_ELEVATED: &str = "elevated";
pub const LIST_ORDINARY: &str = "ordinary";
pub const LIST_NOT_APPLICABLE: &str = "not applicable";
pub const LIST_RESPONDS: &str = "responds";
pub const LIST_NOT_RESPONDING: &str = "not responding";
pub const LIST_NO_ENDPOINT: &str = "no endpoint";
pub const LIST_UNCHECKED: &str = "not checked";
pub const LIST_DEVELOPMENT: &str = "development";
pub const LIST_RELEASE: &str = "release";
pub const LIST_UNMARKED: &str = "unmarked";
pub const LIST_TCP: &str = "tcp";
pub const LIST_UDP: &str = "udp";
pub const LIST_TASK: &str = "task";
pub const LIST_RECEIPT: &str = "receipt";
pub const LIST_SERVICE: &str = "service";
pub const LIST_JOB: &str = "job";
pub const LIST_SIGN_IN: &str = "sign-in";
pub const LIST_BACKGROUND: &str = "background";
pub const LIST_WINDOWS: &str = "windows";
pub const LIST_MACOS: &str = "macos";
pub const LIST_LINUX: &str = "linux";
pub const LIST_UID: &str = "uid";
pub const LIST_SID: &str = "sid";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refused_input_note_counts_in_the_right_number() {
        assert!(input_refused(1).starts_with("Windows kept 1 remote input event from "));
        assert!(input_refused(2).starts_with("Windows kept 2 remote input events from "));
    }
}
