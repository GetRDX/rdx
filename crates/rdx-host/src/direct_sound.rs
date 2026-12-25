//! A Windows or Linux host's sound (the Windows Direct host design, §4.10, issue #165;
//! docs/direct.md §23.10): the platform's capture publishing 10 ms blocks on the host clock
//! into the session's [`AudioFeed`], which the portable loop's sound lane takes them from, as
//! a macOS host's ScreenCaptureKit audio does. Windows captures by process loopback
//! (`rdx_win_desktop::audio_loopback`), Linux records the default output's monitor from the
//! sound server (`rdx_linux_sound`).
//!
//! Capture opens on a thread of its own and its start waits up to 5 s for the system, so it
//! is started and stopped on a blocking worker, never on the media thread and never under a
//! lock; its stop joins that thread. What capture hands on never blocks: a block goes into
//! the feed under the mailbox's brief lock. A capture fault stops sound and not the session:
//! the feed is failed, the lane ends by itself and takes the session's sound with it, and the
//! host says once what failed when the session ends. A guest's sound (`guest_windows::sound`)
//! hands its capture the same sink.

use crate::audio_feed::AudioFeed;
use rdx_host::media_primitives::StereoPcm10ms;
#[cfg(target_os = "linux")]
use rdx_linux_sound::{SoundError as CaptureError, SoundSink, BLOCK_SAMPLES};
#[cfg(windows)]
use rdx_win_desktop::audio_loopback::{
    LoopbackCapture as Capture, LoopbackError as CaptureError, SoundSink, BLOCK_SAMPLES,
};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The default output's monitor, stamped on the host clock, as a Linux host captures it.
#[cfg(target_os = "linux")]
struct Capture(#[allow(dead_code)] rdx_linux_sound::MonitorCapture);

#[cfg(target_os = "linux")]
impl Capture {
    /// Opens capture into `sink`; dropping it stops capture and joins its thread.
    fn start(sink: impl SoundSink) -> Result<Self, CaptureError> {
        rdx_linux_sound::MonitorCapture::start(sink, rdx_direct_media::now_us).map(Self)
    }
}

/// How long opening capture may take: the system's own 5 s for the activation (on Linux,
/// capture's own 5 s for the sound server), and a little more for the thread. A start still running then goes on by itself and is let go of.
const START_LIMIT: Duration = Duration::from_secs(6);

/// How long a session's end waits for capture to stop: its thread ends at the stop event.
const STOP_LIMIT: Duration = Duration::from_secs(2);

/// What the host says when a session's sound capture did not start. It names nothing.
const NOT_STARTED: &str =
    "direct media: sound capture did not start; the session goes on without sound";

/// What the host says when a session's sound capture did not stop in time.
const NOT_STOPPED: &str = "direct media: sound capture did not stop within two seconds";

/// Whether this host can capture the computer's sound: capture opened once and let go of, on
/// a blocking worker. The host asks it once as it starts (§4.1); a host that cannot capture
/// answers no `audio` and says nothing of the sound setting.
pub(crate) async fn can_capture() -> bool {
    let probe = tokio::task::spawn_blocking(|| Capture::start(Discard).is_ok());
    matches!(tokio::time::timeout(START_LIMIT, probe).await, Ok(Ok(true)))
}

/// A sink that keeps nothing, for the probe.
struct Discard;

impl SoundSink for Discard {
    fn block(&mut self, _samples: &[i16; BLOCK_SAMPLES], _first_sample_us: i64) {}

    fn failed(&mut self, _error: CaptureError) {}
}

/// What became of a session's capture beside its blocks, for the host's note at its end.
#[derive(Default)]
pub(crate) struct Faults {
    /// The first fault that stopped capture.
    stopped: OnceLock<CaptureError>,
    /// Blocks stamped later than the host clock read when they were handed on.
    ahead: AtomicU64,
}

#[cfg(feature = "guest-links")]
impl Faults {
    /// The first fault that stopped capture, if one did.
    pub(crate) fn stopped(&self) -> Option<CaptureError> {
        self.stopped.get().copied()
    }

    /// How many blocks were stamped later than the host clock and dropped.
    pub(crate) fn ahead(&self) -> u64 {
        self.ahead.load(Ordering::Relaxed)
    }
}

/// Capture's sink: every block into the session's feed, from capture's own thread.
pub(crate) struct FeedSink {
    feed: Arc<AudioFeed>,
    faults: Arc<Faults>,
    /// The sink gave up: capture gives the session nothing more.
    is_over: bool,
}

impl FeedSink {
    pub(crate) fn new(feed: Arc<AudioFeed>) -> (Self, Arc<Faults>) {
        let faults = Arc::new(Faults::default());
        let sink = Self {
            feed,
            faults: Arc::clone(&faults),
            is_over: false,
        };
        (sink, faults)
    }

    /// Capture gives the session nothing more: the feed fails, and its lane ends with it.
    fn give_up(&mut self) {
        self.is_over = true;
        self.feed.fail();
    }

    /// A block is published only once its first sample lies at or before the host clock: the
    /// sound lane tells sound captured while sharing was off by its capture time, which must
    /// not be later than the moment it was captured. A block that the feed refuses ends
    /// sound.
    fn publish(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64) {
        if first_sample_us > rdx_direct_media::now_us() {
            self.faults.ahead.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let published = StereoPcm10ms::new(*samples, first_sample_us)
            .map_err(|_| "audio_block_invalid")
            .and_then(|block| self.feed.publish(block));
        if published.is_err() {
            self.give_up();
        }
    }
}

impl SoundSink for FeedSink {
    fn block(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64) {
        if self.is_over {
            return;
        }
        let published = catch_unwind(AssertUnwindSafe(|| self.publish(samples, first_sample_us)));
        if published.is_err() {
            self.give_up();
        }
    }

    fn failed(&mut self, error: CaptureError) {
        let _ = self.faults.stopped.set(error);
        self.give_up();
    }
}

/// What `open` opened, or none: then the feed fails, so the session's lane ends and the
/// session goes on without sound, and the host says so once. A start that panicked opened
/// nothing either.
fn opened<C>(feed: &AudioFeed, open: impl FnOnce() -> Result<C, CaptureError>) -> Option<C> {
    match catch_unwind(AssertUnwindSafe(open)) {
        Ok(Ok(capture)) => Some(capture),
        Ok(Err(_)) | Err(_) => {
            feed.fail();
            crate::direct_media::log_note(NOT_STARTED);
            None
        }
    }
}

/// One session's sound capture, from its start to the session's end.
pub(crate) struct SessionSound {
    /// Capture as it opens, on a blocking worker: the session does not wait for it.
    starting: tokio::task::JoinHandle<Option<Capture>>,
    faults: Arc<Faults>,
}

impl SessionSound {
    /// Starts capture into `feed` on a blocking worker, beside the session, which goes on
    /// meanwhile: its lane waits for the feed's first block. Capture that does not start
    /// fails the feed, so the lane ends and the session goes on without sound; the host says
    /// so once. Must be called within a Tokio runtime.
    pub(crate) fn start(feed: &Arc<AudioFeed>) -> Self {
        let (sink, faults) = FeedSink::new(Arc::clone(feed));
        let feed = Arc::clone(feed);
        let starting = tokio::task::spawn_blocking(move || opened(&feed, || Capture::start(sink)));
        Self { starting, faults }
    }

    /// Stops capture on a blocking worker, after the session's lane stopped, and says once
    /// what stopped it before, when something did. A start still under way is waited for
    /// as long as a start may take, and then let go of: its worker drops what it opens.
    pub(crate) async fn stop(self) {
        match tokio::time::timeout(START_LIMIT, self.starting).await {
            Ok(Ok(Some(capture))) => {
                let stop = tokio::task::spawn_blocking(move || drop(capture));
                if tokio::time::timeout(STOP_LIMIT, stop).await.is_err() {
                    crate::direct_media::log_note(NOT_STOPPED);
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(_)) | Err(_) => crate::direct_media::log_note(NOT_STARTED),
        }
        if let Some(error) = self.faults.stopped.get() {
            crate::direct_media::log_note(&format!(
                "direct media: {error}; the session went on without sound"
            ));
        }
        let ahead = self.faults.ahead.load(Ordering::Relaxed);
        if ahead > 0 {
            crate::direct_media::log_note(&format!(
                "direct media: {ahead} sound blocks were stamped later than the host clock and dropped"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two faults capture can stop with, told apart.
    #[cfg(windows)]
    const FIRST_FAULT: CaptureError = CaptureError::Read { hresult: -1 };
    #[cfg(windows)]
    const SECOND_FAULT: CaptureError = CaptureError::PacketTooLarge;
    #[cfg(target_os = "linux")]
    const FIRST_FAULT: CaptureError = CaptureError::Lost;
    #[cfg(target_os = "linux")]
    const SECOND_FAULT: CaptureError = CaptureError::Stream;

    /// A block of a level, so that blocks are told apart.
    fn level(sample: i16) -> [i16; BLOCK_SAMPLES] {
        [sample; BLOCK_SAMPLES]
    }

    fn sink() -> (FeedSink, Arc<AudioFeed>, Arc<Faults>) {
        let feed = Arc::new(AudioFeed::default());
        let (sink, faults) = FeedSink::new(Arc::clone(&feed));
        (sink, feed, faults)
    }

    /// §4.10, "Sound setting and capture": a block reaches the session's feed as captured,
    /// on the host clock. One stamped later than the host clock reads when it is handed on
    /// is not on it: the sound lane's gate, which judges sound by its capture time, would
    /// take it for sound captured later than it was, so it is dropped and counted, and the
    /// next block on the clock is taken.
    #[test]
    fn a_block_reaches_the_feed_only_with_a_time_on_the_host_clock() {
        let (mut sink, feed, faults) = sink();
        let now = rdx_direct_media::now_us();
        sink.block(&level(1), now - 20_000);
        // An hour ahead: no run of this test reaches it.
        sink.block(&level(2), now + 3_600_000_000);
        sink.block(&level(3), now - 10_000);
        assert_eq!(feed.lock().captured, 2, "the block ahead was not published");
        assert_eq!(faults.ahead.load(Ordering::Relaxed), 1);
        assert!(!feed.has_failed());
        // The feed's last block is the one stamped 10 ms ago: the feed refuses a block at
        // that time and takes a later one.
        let at = |time_us| StereoPcm10ms::new(level(4), time_us).unwrap();
        assert!(feed.publish(at(now - 10_000)).is_err());
        assert!(feed.publish(at(now - 9_999)).is_ok());
    }

    /// §4.10, "Faults": a read that failed stops sound and not the session. The feed fails,
    /// which ends the session's lane, the fault is kept for the host's one note, and nothing
    /// capture hands on after it reaches the feed.
    #[test]
    fn a_capture_fault_fails_the_feed_once_and_nothing_follows() {
        let (mut sink, feed, faults) = sink();
        let now = rdx_direct_media::now_us();
        sink.failed(FIRST_FAULT);
        sink.failed(SECOND_FAULT);
        sink.block(&level(1), now - 10_000);
        assert!(feed.has_failed());
        assert!(feed.next_for_lane().is_none());
        assert_eq!(faults.stopped.get(), Some(&FIRST_FAULT));
    }

    /// Review of unit 8b: capture that does not open, by an error or by a panic in its
    /// start, fails the feed, so the session's lane ends instead of waiting for a first block
    /// that never comes.
    #[test]
    fn capture_that_does_not_open_fails_the_feed() {
        let refused = AudioFeed::default();
        let none = opened(&refused, || Err::<(), _>(SECOND_FAULT));
        assert!(none.is_none());
        assert!(refused.has_failed());
        let panicked = Arc::new(AudioFeed::default());
        let feed = Arc::clone(&panicked);
        let start =
            std::thread::spawn(move || opened::<()>(&feed, || panic!("capture's start panicked")));
        let _ = start.join();
        assert!(panicked.has_failed(), "a panicking start fails the feed");
        assert!(panicked.next_for_lane().is_none());
    }

    /// A block the feed refuses (out of order, or with no time) ends sound for the session,
    /// never the session: the feed fails and later blocks are not handed on.
    #[test]
    fn a_block_the_feed_refuses_ends_sound_and_not_the_session() {
        for refused in [10_000, 0] {
            let (mut sink, feed, _) = sink();
            sink.block(&level(1), 20_000);
            sink.block(&level(2), refused);
            sink.block(&level(3), 30_000);
            assert!(feed.has_failed(), "{refused}");
            assert!(feed.next_for_lane().is_none(), "{refused}");
        }
    }
}
