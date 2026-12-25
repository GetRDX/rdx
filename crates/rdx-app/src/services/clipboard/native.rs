use rdx_clipboard::{ClipboardWorker, Deadline, Operation, Outcome};
use rdx_session::clipboard::{MAX_IMAGE_BYTES, MAX_TEXT_BYTES};
use rdx_viewer_core::facade::{ClipboardFailure, ClipboardRead};
use std::{
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

#[cfg(target_os = "windows")]
mod windows;

const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Available,
    Active,
    Poisoned,
}

/// Serializes OS clipboard operations across windows in this process: concurrent callers queue
/// until the active transfer finishes or their deadline passes, and an unfinished worker
/// poisons the slot and wakes every waiter at once.
pub(super) struct Slot {
    state: Mutex<State>,
    changed: Condvar,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::Available),
            changed: Condvar::new(),
        }
    }
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Permit<'a>(&'a Slot);

impl<'a> Permit<'a> {
    fn acquire(slot: &'a Slot, deadline: Deadline) -> Result<Self, Outcome> {
        let mut state = slot.lock();
        loop {
            match *state {
                State::Available => {
                    *state = State::Active;
                    return Ok(Self(slot));
                }
                State::Poisoned => return Err(Outcome::Failed {}),
                State::Active => {
                    if deadline.expired() {
                        return Err(Outcome::Expired {});
                    }
                    let wait = remaining(deadline);
                    if wait.is_zero() {
                        return Err(Outcome::Expired {});
                    }
                    let (guard, _) = slot
                        .changed
                        .wait_timeout(state, wait)
                        .unwrap_or_else(PoisonError::into_inner);
                    state = guard;
                }
            }
        }
    }

    fn poison(&self) {
        let mut state = self.0.lock();
        *state = State::Poisoned;
        self.0.changed.notify_all();
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if *state == State::Active {
            *state = State::Available;
            self.0.changed.notify_one();
        }
    }
}

/// Reads the text, or with `pictures` a picture as PNG where the clipboard holds no text.
pub(super) fn read(slot: &Slot, pictures: bool, deadline_ms: u32) -> ClipboardRead {
    let operation = if pictures {
        Operation::ReadAny
    } else {
        Operation::Read
    };
    match ask(slot, operation, deadline_ms) {
        Outcome::Text { text } if text.len() > MAX_TEXT_BYTES => ClipboardRead::Failed {
            reason: ClipboardFailure::TooLarge,
        },
        Outcome::Text { text } if text.contains('\0') => ClipboardRead::Failed {
            reason: ClipboardFailure::Failed,
        },
        Outcome::Text { text } => ClipboardRead::Text { text },
        Outcome::Png { png } if png.len() > MAX_IMAGE_BYTES => ClipboardRead::Failed {
            reason: ClipboardFailure::TooLarge,
        },
        // A picture where only text was asked for is not one this read may give.
        Outcome::Png { png } if pictures => ClipboardRead::Picture { png },
        outcome @ (Outcome::Png { .. }
        | Outcome::Verified { .. }
        | Outcome::AccessAllowed {}
        | Outcome::Written {}
        | Outcome::NoText {}
        | Outcome::Denied {}
        | Outcome::SetupRequired {}
        | Outcome::TooLarge {}
        | Outcome::Expired {}
        | Outcome::Cancelled {}
        | Outcome::Unknown {}
        | Outcome::Failed {}) => ClipboardRead::Failed {
            reason: failure(outcome),
        },
    }
}

pub(super) fn write(slot: &Slot, text: String, deadline_ms: u32) -> Option<ClipboardFailure> {
    written(ask(slot, Operation::Write(text), deadline_ms))
}

pub(super) fn write_picture(
    slot: &Slot,
    png: Vec<u8>,
    deadline_ms: u32,
) -> Option<ClipboardFailure> {
    written(ask(slot, Operation::WritePng(png), deadline_ms))
}

fn written(outcome: Outcome) -> Option<ClipboardFailure> {
    match outcome {
        Outcome::Written {} => None,
        outcome @ (Outcome::Text { .. }
        | Outcome::Png { .. }
        | Outcome::Verified { .. }
        | Outcome::AccessAllowed {}
        | Outcome::NoText {}
        | Outcome::Denied {}
        | Outcome::SetupRequired {}
        | Outcome::TooLarge {}
        | Outcome::Expired {}
        | Outcome::Cancelled {}
        | Outcome::Unknown {}
        | Outcome::Failed {}) => Some(failure(outcome)),
    }
}

pub(super) fn access(slot: &Slot, deadline_ms: u32) -> Option<ClipboardFailure> {
    let outcome = ask(slot, Operation::RequestSetup, deadline_ms);
    let has_step = if matches!(&outcome, Outcome::SetupRequired {}) {
        has_access_step()
    } else {
        None
    };
    access_result(outcome, has_step)
}

fn access_result(outcome: Outcome, has_step: Option<bool>) -> Option<ClipboardFailure> {
    match outcome {
        Outcome::AccessAllowed {} => None,
        Outcome::SetupRequired {} if has_step == Some(false) => None,
        outcome @ (Outcome::Text { .. }
        | Outcome::Png { .. }
        | Outcome::Verified { .. }
        | Outcome::Written {}
        | Outcome::NoText {}
        | Outcome::Denied {}
        | Outcome::SetupRequired {}
        | Outcome::TooLarge {}
        | Outcome::Expired {}
        | Outcome::Cancelled {}
        | Outcome::Unknown {}
        | Outcome::Failed {}) => Some(failure(outcome)),
    }
}

/// Windows and X11 have no step: any program of the session may use the clipboard.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn has_access_step() -> Option<bool> {
    Some(false)
}

#[cfg(target_os = "macos")]
fn has_access_step() -> Option<bool> {
    let mut version = [0u8; 32];
    let mut length = version.len();
    // The OS product version tells whether NSPasteboard's access API exists (15.4+).
    // SAFETY: the name is NUL-terminated, and the output buffer holds length bytes.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            version.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || length > version.len() {
        return None;
    }
    let version = std::ffi::CStr::from_bytes_with_nul(&version[..length])
        .ok()?
        .to_str()
        .ok()?;
    let mut parts = version.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor) >= (15, 4))
}

fn failure(outcome: Outcome) -> ClipboardFailure {
    match outcome {
        Outcome::NoText {} => ClipboardFailure::NoText,
        Outcome::Denied {} => ClipboardFailure::Denied,
        Outcome::SetupRequired {} => ClipboardFailure::AccessNeeded,
        Outcome::TooLarge {} => ClipboardFailure::TooLarge,
        Outcome::Expired {} => ClipboardFailure::TimedOut,
        Outcome::Cancelled {}
        | Outcome::Unknown {}
        | Outcome::Failed {}
        | Outcome::Text { .. }
        | Outcome::Png { .. }
        | Outcome::Verified { .. }
        | Outcome::AccessAllowed {}
        | Outcome::Written {} => ClipboardFailure::Failed,
    }
}

fn ask(slot: &Slot, operation: Operation, deadline_ms: u32) -> Outcome {
    let now = Deadline::now_ns();
    let end = now.saturating_add(u64::from(deadline_ms) * 1_000_000);
    let Some(deadline) = Deadline::parse(&end.to_string()) else {
        return Outcome::Failed {};
    };
    if deadline.expired() {
        return Outcome::Expired {};
    }
    let permit = match Permit::acquire(slot, deadline) {
        Ok(permit) => permit,
        Err(outcome) => return outcome,
    };
    match operation {
        operation @ (Operation::Read | Operation::ReadAny) => {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                run(operation, deadline, &permit)
            }
            #[cfg(target_os = "windows")]
            {
                windows::read(operation, deadline, &permit)
            }
        }
        Operation::RequestSetup => {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                run(Operation::RequestSetup, deadline, &permit)
            }
            #[cfg(target_os = "windows")]
            {
                if deadline.expired() {
                    Outcome::Expired {}
                } else {
                    Outcome::AccessAllowed {}
                }
            }
        }
        operation @ (Operation::Write(_) | Operation::WritePng(_)) => {
            run(operation, deadline, &permit)
        }
    }
}

fn run(operation: Operation, deadline: Deadline, permit: &Permit<'_>) -> Outcome {
    if deadline.expired() {
        return Outcome::Expired {};
    }
    let Ok(mut worker) = ClipboardWorker::start(operation, deadline) else {
        return Outcome::Failed {};
    };
    let (outcome, timed_out) = loop {
        if let Some(outcome) = worker.poll() {
            break (outcome, false);
        }
        if deadline.expired() {
            break (Outcome::Expired {}, true);
        }
        let remaining = remaining(deadline);
        thread::sleep(remaining.min(POLL_INTERVAL));
    };
    complete(permit, outcome, worker.finish(), timed_out)
}

fn complete(permit: &Permit<'_>, outcome: Outcome, finished: bool, expired: bool) -> Outcome {
    // A failed cleanup can leave a write running. The shared slot then stays closed.
    if !finished {
        permit.poison();
        return if expired {
            Outcome::Expired {}
        } else {
            Outcome::Unknown {}
        };
    }
    // Once the worker produced an outcome and reaped cleanly, keep that completed result even
    // if the deadline elapsed while reaping.
    outcome
}

fn remaining(deadline: Deadline) -> Duration {
    let end = deadline.as_decimal().parse::<u64>().unwrap_or(0);
    Duration::from_nanos(end.saturating_sub(Deadline::now_ns()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn deadline_after(ms: u32) -> Deadline {
        let end = Deadline::now_ns().saturating_add(u64::from(ms) * 1_000_000);
        Deadline::parse(&end.to_string()).unwrap()
    }

    fn acquire(slot: &Slot) -> Permit<'_> {
        match Permit::acquire(slot, deadline_after(1_000)) {
            Ok(permit) => permit,
            Err(_) => panic!("slot should be available"),
        }
    }

    #[test]
    fn a_reaped_uncertain_write_releases_the_slot() {
        let slot = Slot::default();
        let permit = acquire(&slot);
        assert!(matches!(
            complete(&permit, Outcome::Unknown {}, true, false),
            Outcome::Unknown {}
        ));
        drop(permit);
        assert!(Permit::acquire(&slot, deadline_after(1_000)).is_ok());
    }

    #[test]
    fn a_reaped_write_timeout_releases_the_slot() {
        let slot = Slot::default();
        let permit = acquire(&slot);
        assert!(matches!(
            complete(&permit, Outcome::Expired {}, true, true),
            Outcome::Expired {}
        ));
        drop(permit);
        assert!(Permit::acquire(&slot, deadline_after(1_000)).is_ok());
    }

    #[test]
    fn a_completed_result_is_not_turned_into_timeout_after_reaping() {
        let slot = Slot::default();
        let permit = acquire(&slot);
        assert!(matches!(
            complete(&permit, Outcome::Written {}, true, true),
            Outcome::Written {}
        ));
        assert!(matches!(
            complete(
                &permit,
                Outcome::Text {
                    text: "copied".to_owned(),
                },
                true,
                true,
            ),
            Outcome::Text { text } if text == "copied"
        ));
        drop(permit);
        assert!(Permit::acquire(&slot, deadline_after(1_000)).is_ok());
    }

    #[test]
    fn setup_is_not_required_where_the_platform_has_no_access_step() {
        assert_eq!(access_result(Outcome::SetupRequired {}, Some(false)), None);
        for has_step in [Some(true), None] {
            assert_eq!(
                access_result(Outcome::SetupRequired {}, has_step),
                Some(ClipboardFailure::AccessNeeded)
            );
        }
    }

    #[test]
    fn an_unfinished_worker_closes_the_slot() {
        let slot = Slot::default();
        let permit = acquire(&slot);
        assert!(matches!(
            complete(&permit, Outcome::Written {}, false, false),
            Outcome::Unknown {}
        ));
        drop(permit);
        assert!(matches!(
            Permit::acquire(&slot, deadline_after(1_000)),
            Err(Outcome::Failed {})
        ));
        assert_eq!(access(&slot, 1_000), Some(ClipboardFailure::Failed));
    }

    #[test]
    fn a_concurrent_call_queues_for_the_active_call_and_poison_wakes_waiters() {
        let slot = Arc::new(Slot::default());
        let permit = acquire(&slot);
        let queued = Arc::clone(&slot);
        let waiter = thread::spawn(move || {
            let acquired = Permit::acquire(&queued, deadline_after(2_000));
            acquired.is_ok()
        });
        thread::sleep(Duration::from_millis(20));
        drop(permit);
        assert!(waiter.join().unwrap(), "queued caller acquired the slot");

        // A call whose own deadline passes while another holds the slot times out without
        // disturbing the active transfer.
        let permit = acquire(&slot);
        assert_eq!(
            write(&slot, String::new(), 20),
            Some(ClipboardFailure::TimedOut)
        );
        assert!(matches!(
            complete(&permit, Outcome::Written {}, true, false),
            Outcome::Written {}
        ));
        drop(permit);
        assert!(Permit::acquire(&slot, deadline_after(1_000)).is_ok());

        // Poisoning the active slot wakes queued callers immediately as failed.
        let permit = acquire(&slot);
        let queued = Arc::clone(&slot);
        let waiter = thread::spawn(move || {
            matches!(
                Permit::acquire(&queued, deadline_after(5_000)),
                Err(Outcome::Failed {})
            )
        });
        thread::sleep(Duration::from_millis(20));
        permit.poison();
        drop(permit);
        assert!(
            waiter.join().unwrap(),
            "poison woke queued caller as failed"
        );
    }
}
