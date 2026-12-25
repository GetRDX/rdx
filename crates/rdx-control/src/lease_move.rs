//! Moving a running Windows host from the terminal's `rdx host` or the interface that keeps it
//! alive to the background owner of `rdx host --detach`, without stopping it, as a macOS host
//! moves to its own lifetime (`docs/cli.md`, "Foreground, detached, and daemon hosting").
//!
//! The steps run on the host's pipes (`windows.rs`): the background owner asks the host for its
//! lease; the host asks its lease holder in place of the answer to a renewal; the holder lets
//! the lease go with its own command nonce and hands the asker the host's job; the asker takes
//! it; and only then does the host hold the asker's lease, as a background one, and tell the
//! earlier holder that the host was moved. Until that moment the earlier holder's lease is the
//! host's, so a move that fails at any step leaves the host where it was. The rules that say
//! whether a move may go ahead are here, where every platform's tests reach them.
use serde::{Deserialize, Serialize};

/// Why a host was not moved to the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The host is stopping.
    Stopping,
    /// Its lease holder already keeps it in the background.
    Background,
    /// Another command is moving it.
    Busy,
    /// The command that asked is not of the host's account, or runs below the host's rights:
    /// an `rdx` without administrator rights beside an elevated host, or a sandboxed process.
    Rights,
    /// The lease holder runs inside a Windows job that ends its processes when it closes. The
    /// host is in that job too, and a process never leaves a job it is in.
    KeptInJob,
    /// Whether the job around the lease holder would end the host could not be read.
    JobUnreadable,
    /// The lease holder could not give the host's job to the command that asked.
    HandOver,
}

/// What a host knows of itself when a command asks for its lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    pub is_stopping: bool,
    /// Its lease holder said, as it took the lease, that it keeps the host in the background.
    pub is_background: bool,
    /// Another command's request is under way.
    pub is_busy: bool,
}

/// Whether a host takes a command's request for its lease. A host that stops, or that is in
/// the background already, has nothing to move; one move goes at a time; and only a command of
/// the host's account that runs with at least its rights may hold its lease, which gives every
/// pairing code the host issues. `has_rights` is asked last, and only of a request that would
/// otherwise go ahead; rights that cannot be read are none.
pub fn admit(asked: Asked, has_rights: impl FnOnce() -> bool) -> Result<(), Refusal> {
    if asked.is_stopping {
        return Err(Refusal::Stopping);
    }
    if asked.is_background {
        return Err(Refusal::Background);
    }
    if asked.is_busy {
        return Err(Refusal::Busy);
    }
    if !has_rights() {
        return Err(Refusal::Rights);
    }
    Ok(())
}

/// The Windows job directly around the lease holder, which the host is in too: a process is in
/// the jobs of the process that started it, and never leaves one. Windows reads no job further
/// out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderJob {
    /// The holder runs in no job: the host is only in the job the holder made for it, which
    /// goes with the lease.
    None,
    /// A job that does not end its processes when it closes.
    Lasting,
    /// A job that ends its processes when it closes, which ends the host with the holder.
    EndsProcesses,
    /// Its limits could not be read.
    Unreadable,
}

/// Whether the lease holder lets its host move, by the job around it. `Ok(true)` where the
/// host stays in that job after the move: closing the holder does not end it, but software
/// that ends every process in that job, or in one further out, does. A job that could end the
/// host with its holder, or whose limits cannot be read, keeps the host where it is.
pub fn holder_consents(job: HolderJob) -> Result<bool, Refusal> {
    match job {
        HolderJob::None => Ok(false),
        HolderJob::Lasting => Ok(true),
        HolderJob::EndsProcesses => Err(Refusal::KeptInJob),
        HolderJob::Unreadable => Err(Refusal::JobUnreadable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A move goes ahead only for a host that runs on in a terminal or an interface, one at a
    /// time, and only for a command with the host's rights. Each refusal names its own reason,
    /// and the rights are read only where nothing else refused: the read impersonates the
    /// command, so it is not done for a request that goes nowhere.
    #[test]
    fn a_host_is_moved_only_from_a_terminal_or_an_interface_one_at_a_time_and_with_its_rights() {
        let running = Asked {
            is_stopping: false,
            is_background: false,
            is_busy: false,
        };
        assert_eq!(admit(running, || true), Ok(()));
        assert_eq!(admit(running, || false), Err(Refusal::Rights));
        for (asked, refusal) in [
            (
                Asked {
                    is_stopping: true,
                    ..running
                },
                Refusal::Stopping,
            ),
            (
                Asked {
                    is_background: true,
                    ..running
                },
                Refusal::Background,
            ),
            (
                Asked {
                    is_busy: true,
                    ..running
                },
                Refusal::Busy,
            ),
        ] {
            let read = std::cell::Cell::new(false);
            let has_rights = || {
                read.set(true);
                true
            };
            assert_eq!(admit(asked, has_rights), Err(refusal));
            assert!(!read.get(), "{refusal:?}: rights were read");
        }
    }
}
