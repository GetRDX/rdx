//! Which of the host's numbered frames the guest is done with, JPEG and video alike, as the
//! page's ledger says (`frames.js`, `createLedger`).
//!
//! A host numbers both kinds in one sequence and sends the next frame only while few are
//! unshown, so the guest says, for the highest number whose received predecessors are all done,
//! that it is done with every frame up to it. A frame is received as it arrives and done once it
//! was drawn, failed, or will never be drawn: the painter says so of a JPEG picture and the
//! presenter's reports of a video frame. A frame still being decoded or shown is never claimed,
//! and a number is said once and only rising. A frame from an older host, which numbers none, is
//! never received here and so never said.
//!
//! A host keeps at most fifteen frames unshown (`MOST_UNSHOWN` in `rdx-guest-link`'s
//! `share/pace.rs`), so a guest owes it no more; one that sends more than [`MOST_PENDING`]
//! allows is damaged, and that bound holds what the guest keeps for it.
//!
//! The ledger also keeps the newest frame drawn, as the page's does (`isNewer`, `drew`): a JPEG
//! picture drawn, or a video frame the presenter presented. A picture older than it is not
//! drawn over it.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// The most frames received and not done: a guest holds up to this many and refuses the frame
/// that would be one more. It must stay above the most a host keeps unshown (`MOST_UNSHOWN`,
/// fifteen, in `rdx-guest-link`'s `share/pace.rs`), since the frames a guest holds pending are
/// some of those, so that only a damaged host passes it; the two are changed together.
const MOST_PENDING: usize = 16;

/// A host sent more frames than it may while the guest is not done with them.
#[derive(Debug)]
pub(super) struct TooManyPending;

#[derive(Default)]
struct Owed {
    /// Received and not done yet.
    pending: BTreeSet<u32>,
    received_up_to: u32,
    said_up_to: u32,
}

pub(super) struct Ledger {
    owed: Mutex<Owed>,
    /// The highest frame done with, 0 before any; the connection says it `Shown`.
    said: watch::Sender<u32>,
    /// The newest frame drawn, 0 before any.
    drawn_up_to: AtomicU32,
}

impl Ledger {
    /// The ledger, and the highest frame done with as it rises.
    pub(super) fn new() -> (Arc<Self>, watch::Receiver<u32>) {
        let (said, done) = watch::channel(0);
        let ledger = Self {
            owed: Mutex::default(),
            said,
            drawn_up_to: AtomicU32::new(0),
        };
        (Arc::new(ledger), done)
    }

    fn owed(&self) -> MutexGuard<'_, Owed> {
        self.owed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A numbered frame arrived on the ordered stream. Told before it is handed on, so that it is
    /// pending before anything can say it done. Refused past [`MOST_PENDING`], which ends the
    /// session.
    pub(super) fn received(&self, frame: u32) -> Result<(), TooManyPending> {
        let mut owed = self.owed();
        if owed.pending.len() >= MOST_PENDING {
            return Err(TooManyPending);
        }
        owed.pending.insert(frame);
        owed.received_up_to = owed.received_up_to.max(frame);
        Ok(())
    }

    /// A numbered frame arrived over the datagram lane. Because datagram pacing is decoupled from
    /// the stream's `MOST_UNSHOWN` cap, a temporary decode backlog can exceed [`MOST_PENDING`]
    /// frames on a healthy session; coalesce/evict the oldest unshown frame(s) to stay bounded
    /// rather than tearing down the session as damaged.
    pub(super) fn received_datagram(&self, frame: u32) {
        let mut owed = self.owed();
        while owed.pending.len() >= MOST_PENDING {
            owed.pending.pop_first();
        }
        owed.pending.insert(frame);
        owed.received_up_to = owed.received_up_to.max(frame);
        self.advance_said(&mut owed);
    }

    /// The guest is done with `frames`. Any thread; the connection is woken when the number it
    /// says rises.
    pub(super) fn done(&self, frames: impl IntoIterator<Item = u32>) {
        let mut owed = self.owed();
        for frame in frames {
            owed.pending.remove(&frame);
        }
        self.advance_said(&mut owed);
    }

    fn advance_said(&self, owed: &mut Owed) {
        let up_to = match owed.pending.first() {
            Some(&oldest) => oldest.saturating_sub(1),
            None => owed.received_up_to,
        };
        if up_to > owed.said_up_to {
            owed.said_up_to = up_to;
            self.said.send_replace(up_to);
        }
    }

    /// `frame` was drawn: a JPEG picture given to the shell, or a video frame presented.
    pub(super) fn drew(&self, frame: u32) {
        self.drawn_up_to.fetch_max(frame, Ordering::AcqRel);
    }

    /// Whether a picture numbered `frame` is newer than every frame drawn, and so is drawn.
    pub(super) fn is_newer(&self, frame: u32) -> bool {
        frame > self.drawn_up_to.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_datagram_coalesces_oldest_unshown_frames_past_most_pending() {
        let (ledger, done) = Ledger::new();
        for frame in 1..=(MOST_PENDING as u32 + 8) {
            ledger.received_datagram(frame);
        }
        assert_eq!(ledger.owed().pending.len(), MOST_PENDING);
        assert_eq!(*done.borrow(), 8);
        // Late completion of already-coalesced frames is ignored; completing newest advances cleanly.
        ledger.done([1, 2, 9]);
        assert_eq!(*done.borrow(), 9);
    }
}
