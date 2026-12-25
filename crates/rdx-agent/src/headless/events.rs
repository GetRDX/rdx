//! What the session reports, kept for the driver's calls to wait on and read.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rdx_viewer_core::facade::{
    AudioState, ClipboardDirection, ClipboardEvent, ClipboardStatus, CursorEvent, InputState,
    PathInfo, QualityNotice, QualityStatus, SessionEvents, SessionState, SessionStats,
};

#[derive(Default)]
pub(crate) struct Seen {
    pub input: Option<InputState>,
    /// How many clipboard actions ended, and how the last one did.
    pub clipboard_ends: u64,
    pub clipboard_end: Option<(ClipboardDirection, ClipboardStatus)>,
}

#[derive(Default)]
pub(crate) struct Events {
    seen: Mutex<Seen>,
    changed: Condvar,
}

impl Events {
    fn locked(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Seen)) {
        change(&mut self.locked());
        self.changed.notify_all();
    }

    pub(crate) fn read<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.locked())
    }

    /// Waits until `check` gives an answer or `deadline` passes. It is asked again at every
    /// event, and at least every `poll`, since some of what it reads is the session's.
    pub(crate) fn wait_for<T>(
        &self,
        deadline: Instant,
        poll: Duration,
        mut check: impl FnMut(&Seen) -> Option<T>,
    ) -> Option<T> {
        let mut seen = self.locked();
        loop {
            if let Some(answer) = check(&seen) {
                return Some(answer);
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            if left.is_zero() {
                return None;
            }
            seen = self
                .changed
                .wait_timeout(seen, left.min(poll))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl SessionEvents for Events {
    fn on_state(&self, _state: SessionState) {
        // The state is read from the session itself; this only wakes whoever waits.
        self.change(|_| {});
    }

    fn on_stats(&self, _stats: SessionStats) {}

    fn on_cursor(&self, _event: CursorEvent) {}

    fn on_clipboard(&self, event: ClipboardEvent) {
        if let ClipboardEvent::Ended {
            direction, status, ..
        } = event
        {
            self.change(|seen| {
                seen.clipboard_ends += 1;
                seen.clipboard_end = Some((direction, status));
            });
        }
    }

    fn on_input(&self, state: InputState) {
        self.change(|seen| seen.input = Some(state));
    }

    fn on_path(&self, _path: PathInfo) {}

    fn on_quality(&self, _status: QualityStatus) {}

    fn on_notice(&self, _notice: Option<QualityNotice>) {}

    fn on_audio(&self, _state: AudioState) {}
}
