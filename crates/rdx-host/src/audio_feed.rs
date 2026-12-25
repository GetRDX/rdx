//! A session's captured sound on its way out of capture (the Direct audio design, §5.1): the
//! mailbox capture publishes 10 ms blocks into, and the feed a Direct audio lane takes them
//! from. Shared by the macOS host and the Windows host, whose capture
//! publishes into the same mailbox (the Windows Direct host design, §4.10).

use rdx_host::media_primitives::StereoPcm10ms;
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

type Result<T> = std::result::Result<T, &'static str>;

const AUDIO_MAILBOX_CAPACITY: usize = 4;
const MAX_AUDIO_CALLBACK_RESIDENCE: Duration = Duration::from_millis(40);

struct QueuedAudio {
    block: StereoPcm10ms,
    captured_at: std::time::Instant,
}

#[derive(Default)]
pub(crate) struct AudioMailbox {
    blocks: VecDeque<QueuedAudio>,
    last_timestamp: i64,
    pub(crate) captured: u64,
    pub(crate) dropped: u64,
    closed: bool,
    /// Closed because capture failed (`fail`), not by the session.
    #[cfg(feature = "direct-audio")]
    failed: bool,
}

impl AudioMailbox {
    /// Queues a block; returns whether it is the only one queued, so the lane, which takes
    /// one per 10 ms, needs a wake.
    pub(crate) fn publish(&mut self, block: StereoPcm10ms) -> Result<bool> {
        if self.closed {
            return Ok(false);
        }
        if block.timestamp_us() <= self.last_timestamp {
            return Err("audio_timestamp_order");
        }
        self.last_timestamp = block.timestamp_us();
        self.captured = self.captured.saturating_add(1);
        if self.blocks.len() == AUDIO_MAILBOX_CAPACITY {
            self.blocks.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.blocks.push_back(QueuedAudio {
            block,
            captured_at: std::time::Instant::now(),
        });
        Ok(self.blocks.len() == 1)
    }

    /// The next fresh block, with when it was published.
    fn take_queued(&mut self) -> Option<QueuedAudio> {
        while let Some(queued) = self.blocks.pop_front() {
            if queued.captured_at.elapsed() <= MAX_AUDIO_CALLBACK_RESIDENCE {
                return Some(queued);
            }
            self.dropped = self.dropped.saturating_add(1);
        }
        None
    }

    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.blocks.clear();
    }
}

/// The session's captured sound: the mailbox capture publishes into, and the wake of a
/// Direct audio lane that waits on it (the Direct audio design, §5.1).
#[derive(Default)]
pub(crate) struct AudioFeed {
    mailbox: Mutex<AudioMailbox>,
    /// Signalled when a block is queued into an empty mailbox, and when the feed closes.
    ready: Condvar,
}

impl AudioFeed {
    pub(crate) fn lock(&self) -> MutexGuard<'_, AudioMailbox> {
        self.mailbox
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Queues a block and wakes a lane that waits for one; returns whether it is the only
    /// one queued.
    pub(crate) fn publish(&self, block: StereoPcm10ms) -> Result<bool> {
        let first = self.lock().publish(block)?;
        if first {
            self.ready.notify_one();
        }
        Ok(first)
    }

    /// No block is queued or given from here on, and a waiting lane returns.
    pub(crate) fn close(&self) {
        self.lock().close();
        self.ready.notify_all();
    }

    /// Capture failed and gives nothing more (the Windows Direct host design, §4.10
    /// "Faults", which a Linux host's capture follows; a guest's capture on a Mac, `guest_mac`): the feed closes as [`Self::close`]
    /// does, and its lane ends as one whose capture failed. Never blocks beyond the mailbox's
    /// brief lock, so capture's own thread may call it.
    #[cfg(all(
        feature = "direct-audio",
        any(
            target_os = "windows",
            target_os = "linux",
            feature = "guest-links",
            test
        )
    ))]
    pub(crate) fn fail(&self) {
        let mut mailbox = self.lock();
        mailbox.failed = true;
        mailbox.close();
        drop(mailbox);
        self.ready.notify_all();
    }

    /// Whether capture failed the feed (`fail`).
    #[cfg(feature = "direct-audio")]
    pub(crate) fn has_failed(&self) -> bool {
        self.lock().failed
    }

    /// The next block for the session's Direct audio lane, with the moment capture published
    /// it: one queued and fresh, or the next one capture publishes. None once the feed
    /// closed. The mailbox's lock is let go while it waits.
    #[cfg(feature = "direct-audio")]
    pub(crate) fn next_for_lane(&self) -> Option<(StereoPcm10ms, std::time::Instant)> {
        let mut mailbox = self.lock();
        loop {
            if mailbox.closed {
                return None;
            }
            if let Some(queued) = mailbox.take_queued() {
                return Some((queued.block, queued.captured_at));
            }
            mailbox = self
                .ready
                .wait(mailbox)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_overflow_and_stale_blocks_do_not_replay() {
        let mut audio = AudioMailbox::default();
        for timestamp in 1..=12 {
            audio
                .publish(StereoPcm10ms::new([0; 960], timestamp).unwrap())
                .unwrap();
        }
        assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), 9);
        assert_eq!(audio.dropped, 8);
        audio.blocks.front_mut().unwrap().captured_at -= Duration::from_millis(41);
        assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), 11);
        assert_eq!(audio.dropped, 9);
        assert!(audio
            .publish(StereoPcm10ms::new([0; 960], 12).unwrap())
            .is_err());
        audio.close();
        audio
            .publish(StereoPcm10ms::new([0; 960], 13).unwrap())
            .unwrap();
        assert!(audio.take_queued().is_none());
        assert_eq!(audio.captured, 12);
    }

    #[test]
    fn audio_20ms_burst_preserves_consecutive_pairs() {
        let mut audio = AudioMailbox::default();
        for pair in [[10_000, 20_000], [30_000, 40_000], [50_000, 60_000]] {
            for timestamp in pair {
                audio
                    .publish(StereoPcm10ms::new([0; 960], timestamp).unwrap())
                    .unwrap();
            }
            assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), pair[0]);
            assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), pair[1]);
            assert!(audio.blocks.is_empty());
        }
        assert_eq!(audio.dropped, 0);
    }

    #[test]
    fn audio_expired_front_preserves_fresh_suffix() {
        let mut audio = AudioMailbox::default();
        for timestamp in [10_000, 20_000, 30_000, 40_000] {
            audio
                .publish(StereoPcm10ms::new([0; 960], timestamp).unwrap())
                .unwrap();
        }
        audio.blocks[0].captured_at -= Duration::from_millis(41);
        audio.blocks[1].captured_at -= Duration::from_millis(20);
        assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), 20_000);
        assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), 30_000);
        assert_eq!(audio.take_queued().unwrap().block.timestamp_us(), 40_000);
        assert_eq!(audio.dropped, 1);
    }
}
