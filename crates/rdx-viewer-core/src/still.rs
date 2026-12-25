//! One call of `ViewerSession::still_for` while it waits for its outcome: whoever holds it gives
//! that outcome once, and a call that is let go of unanswered says that the session ended, so
//! that its sink hears exactly one outcome whatever becomes of the session (a panic of its
//! thread included).
//!
//! The outcome is given on a thread of its own: the session's thread hands it over and goes
//! on, and never waits for what the caller's sink does.

use crate::facade::{Still, StillError, StillSink};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, PoisonError};

type Outcome = Result<Vec<Still>, StillError>;

pub(crate) struct StillCall {
    operation: NonZeroU64,
    sink: Option<Arc<dyn StillSink>>,
}

impl StillCall {
    pub(crate) fn new(operation: NonZeroU64, sink: Arc<dyn StillSink>) -> Self {
        Self {
            operation,
            sink: Some(sink),
        }
    }

    pub(crate) fn operation(&self) -> NonZeroU64 {
        self.operation
    }

    /// Gives the call its one outcome.
    pub(crate) fn give(mut self, outcome: Outcome) {
        if let Some(sink) = self.sink.take() {
            hand_over(sink, outcome);
        }
    }
}

impl Drop for StillCall {
    fn drop(&mut self) {
        if let Some(sink) = self.sink.take() {
            hand_over(sink, Err(StillError::SessionEnded));
        }
    }
}

/// Calls `sink` with `outcome` on a thread of its own, which ends with the call. Where no
/// thread can be made, the call is made here: an outcome is never lost.
fn hand_over(sink: Arc<dyn StillSink>, outcome: Outcome) {
    let held = Arc::new(Mutex::new(Some((sink, outcome))));
    let taken = move |held: &Mutex<Option<(Arc<dyn StillSink>, Outcome)>>| {
        held.lock().unwrap_or_else(PoisonError::into_inner).take()
    };
    let on_thread = held.clone();
    let spawned = std::thread::Builder::new()
        .name("rdx-viewer-still".into())
        .spawn(move || {
            // Taken first, so that no lock is held while the sink runs.
            let given = taken(&on_thread);
            if let Some((sink, outcome)) = given {
                sink.outcome(outcome);
            }
        });
    if spawned.is_err() {
        let given = taken(&held);
        if let Some((sink, outcome)) = given {
            sink.outcome(outcome);
        }
    }
}
