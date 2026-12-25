//! One line per session about its input, for a Windows host's log folder (issue 215): counts
//! only, by kind and fate, plus lease grants and revocations. It is written where a host with
//! administrator rights can write safely: the account's `logs` folder is writable by the
//! account's own programs, so an elevated host uses the administrator-only folder beside its
//! `Program Files` copy instead, where a standard program of the account can place no link.
//!
//! The line never holds a key's value, a scancode or a position.

use crate::direct_latency::LineFile;
use rdx_input::input_tally::InputTally;
use std::path::PathBuf;

/// The input log's name in the host's log folder.
pub(crate) const INPUT_LOG_FILE: &str = "host-input.log";

/// The session's lease totals: grants the host sent, and the revocations it made with the
/// cause it attributed each to.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct LeaseTotals {
    /// Input grants that went out to the viewer.
    pub grants: u64,
    /// Input leases the host ended, of every cause below.
    pub revocations: u64,
    /// Leases that ended with the Direct attempt they were granted over.
    pub attempt_ended: u64,
    /// Leases that ended because the captured display's identity changed: another output
    /// shown, a mode change, or the duplication replaced.
    pub identity_changed: u64,
    /// Leases that ended because there was no shared input desktop to inject into: the lock
    /// screen or the secure desktop.
    pub desktop_not_ready: u64,
}

#[cfg(any(all(windows, feature = "windows-owned-session"), test))]
impl LeaseTotals {
    /// Receives one lease end with its cause.
    pub(crate) fn ended(&mut self, cause: LeaseCause) {
        self.revocations = self.revocations.saturating_add(1);
        let count = match cause {
            LeaseCause::AttemptEnded => &mut self.attempt_ended,
            LeaseCause::IdentityChanged => &mut self.identity_changed,
            LeaseCause::DesktopNotReady => &mut self.desktop_not_ready,
        };
        *count = count.saturating_add(1);
    }
}

/// Why the host ended an input lease.
#[cfg(any(all(windows, feature = "windows-owned-session"), test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LeaseCause {
    AttemptEnded,
    IdentityChanged,
    DesktopNotReady,
}

/// The host's input log: one [`LineFile`] shared by the session's line.
pub(crate) struct InputLog {
    file: LineFile,
}

impl InputLog {
    /// The log of the installed host. A host without administrator rights writes to the
    /// channel's `logs` folder, as the latency file does. A host with administrator rights, or
    /// one that cannot read whether it has them, writes to the administrator-only folder
    /// under this account's `Program Files` copy instead, and writes nowhere when that folder
    /// cannot be proven safe.
    #[cfg(all(windows, feature = "windows-owned-session"))]
    pub(crate) fn installed() -> Option<Self> {
        let directory = match rdx_control::current_process_elevated() {
            Ok(false) => {
                let store = rdx_control::installed_lan_root().ok()?;
                store.parent()?.join("logs")
            }
            // Elevated, or unreadable: only an administrator-only folder is safe. The
            // account's own folder can be swapped for a junction under it.
            _ => rdx_control::windows_package::elevated_log_root().ok()?,
        };
        Some(Self::new(directory))
    }

    /// A log under `directory`, for a test or the installed folder.
    #[cfg(any(windows, test))]
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self {
            file: LineFile::named(directory, INPUT_LOG_FILE),
        }
    }

    /// Writes one session's line, stamped with `now_us`.
    pub(crate) fn write_session(&mut self, now_us: i64, tally: &InputTally, lease: &LeaseTotals) {
        self.file.write_line(now_us, &session_line(tally, lease));
    }

    /// How many lines could not be written.
    pub(crate) fn failed_writes(&self) -> u64 {
        self.file.failed_writes()
    }
}

/// The session's one line. It names each kind of event with the counts the issue asks for,
/// then the lease totals, and nothing else: every value is a number, and every other token is
/// one of the fixed words below.
pub(crate) fn session_line(tally: &InputTally, lease: &LeaseTotals) -> String {
    format!(
        "input \
         key received={} sent={} refused={} kept={} \
         button received={} sent={} refused={} kept={} \
         move received={} sent={} refused={} kept={} \
         wheel received={} sent={} refused={} kept={} \
         grants={} revocations={} attempt_ended={} identity_changed={} desktop_not_ready={}",
        tally.key.received,
        tally.key.sent,
        tally.key.refused,
        tally.key.kept,
        tally.button.received,
        tally.button.sent,
        tally.button.refused,
        tally.button.kept,
        tally.moves.received,
        tally.moves.sent,
        tally.moves.refused,
        tally.moves.kept,
        tally.wheel.received,
        tally.wheel.sent,
        tally.wheel.refused,
        tally.wheel.kept,
        lease.grants,
        lease.revocations,
        lease.attempt_ended,
        lease.identity_changed,
        lease.desktop_not_ready,
    )
}

/// A fresh directory of the test's own, which the test removes.
#[cfg(test)]
fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("rdx-input-log-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_latency::MAX_LINE_BYTES;
    use rdx_input::input_tally::EventCounts;

    fn counts(received: u64, sent: u64, refused: u64, kept: u64) -> EventCounts {
        EventCounts {
            received,
            sent,
            refused,
            kept,
        }
    }

    fn tally() -> InputTally {
        InputTally {
            key: counts(31, 29, 1, 1),
            button: counts(12, 11, 0, 1),
            moves: counts(480, 480, 0, 0),
            wheel: counts(6, 6, 0, 0),
        }
    }

    /// A lease end is counted once, under the cause that ended it, and the total is the sum:
    /// a report that sees one cause rise cannot be reading another's count.
    #[test]
    fn each_lease_end_is_counted_once_under_its_cause() {
        let mut lease = LeaseTotals::default();
        lease.ended(LeaseCause::AttemptEnded);
        lease.ended(LeaseCause::IdentityChanged);
        lease.ended(LeaseCause::IdentityChanged);
        lease.ended(LeaseCause::DesktopNotReady);
        assert_eq!(lease.revocations, 4);
        assert_eq!(lease.attempt_ended, 1);
        assert_eq!(lease.identity_changed, 2);
        assert_eq!(lease.desktop_not_ready, 1);
        assert_eq!(
            lease.revocations,
            lease.attempt_ended + lease.identity_changed + lease.desktop_not_ready
        );
    }

    /// Every kind of event and both lease causes reach the line with their own counts: a report
    /// that "keys do not land" is checked from these numbers, so dropping one would hide it.
    #[test]
    fn one_line_names_every_kind_and_lease_cause_with_its_count() {
        let lease = LeaseTotals {
            grants: 14,
            revocations: 3,
            attempt_ended: 1,
            identity_changed: 1,
            desktop_not_ready: 1,
        };
        assert_eq!(
            session_line(&tally(), &lease),
            "input key received=31 sent=29 refused=1 kept=1 \
             button received=12 sent=11 refused=0 kept=1 \
             move received=480 sent=480 refused=0 kept=0 \
             wheel received=6 sent=6 refused=0 kept=0 \
             grants=14 revocations=3 attempt_ended=1 identity_changed=1 desktop_not_ready=1"
        );
    }

    /// The line holds numbers and fixed words only: no key value, scancode, position or
    /// name can appear, because the tally has no field for one.
    #[test]
    fn the_line_is_numbers_and_fixed_words_only() {
        let line = session_line(&tally(), &LeaseTotals::default());
        let words: Vec<&str> = line
            .split(' ')
            .map(|token| {
                token.split_once('=').map_or(token, |(name, value)| {
                    assert!(value.bytes().all(|byte| byte.is_ascii_digit()), "{token}");
                    name
                })
            })
            .collect();
        assert_eq!(
            words,
            [
                "input",
                "key",
                "received",
                "sent",
                "refused",
                "kept",
                "button",
                "received",
                "sent",
                "refused",
                "kept",
                "move",
                "received",
                "sent",
                "refused",
                "kept",
                "wheel",
                "received",
                "sent",
                "refused",
                "kept",
                "grants",
                "revocations",
                "attempt_ended",
                "identity_changed",
                "desktop_not_ready",
            ]
        );
    }

    /// A long session's counts still fit the line the file accepts: a line of the file's limit
    /// or more is never written, which would lose the session's only evidence.
    #[test]
    fn a_long_session_still_fits_the_line() {
        let huge = u64::MAX;
        let tally = InputTally {
            key: counts(huge, huge, huge, huge),
            button: counts(huge, huge, huge, huge),
            moves: counts(huge, huge, huge, huge),
            wheel: counts(huge, huge, huge, huge),
        };
        let lease = LeaseTotals {
            grants: huge,
            revocations: huge,
            attempt_ended: huge,
            identity_changed: huge,
            desktop_not_ready: huge,
        };
        let stamped = format!("{} {}", i64::MAX, session_line(&tally, &lease));
        assert!(
            stamped.len() < MAX_LINE_BYTES,
            "{} bytes: {}",
            stamped.len(),
            session_line(&tally, &lease)
        );
    }

    /// Each session appends one line, with its time first, and one session's line never
    /// replaces an earlier one: the log is the history a report is checked against.
    #[test]
    fn each_session_appends_one_stamped_line() {
        let directory = scratch("append");
        let mut log = InputLog::new(directory.clone());
        log.write_session(1_000_000, &tally(), &LeaseTotals::default());
        log.write_session(2_000_000, &tally(), &LeaseTotals::default());
        let text = std::fs::read_to_string(directory.join(INPUT_LOG_FILE)).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.starts_with("1000000 input key received=31"));
        assert!(text.lines().nth(1).unwrap().starts_with("2000000 input "));
        assert_eq!(log.failed_writes(), 0);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// A line that cannot be written is counted and the log goes on: the folder appearing later
    /// loses no session, and a failure to write one line never ends anything.
    #[test]
    fn a_failed_write_is_counted_and_the_log_keeps_going() {
        let directory = scratch("failed");
        let blocker = directory.join("logs");
        std::fs::write(&blocker, b"in the way").unwrap();
        let mut log = InputLog::new(blocker.clone());
        log.write_session(1, &tally(), &LeaseTotals::default());
        assert_eq!(log.failed_writes(), 1);
        std::fs::remove_file(&blocker).unwrap();
        log.write_session(2, &tally(), &LeaseTotals::default());
        assert_eq!(
            log.failed_writes(),
            1,
            "a later write that works is not counted"
        );
        assert_eq!(
            std::fs::read_to_string(blocker.join(INPUT_LOG_FILE))
                .unwrap()
                .lines()
                .count(),
            1
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
