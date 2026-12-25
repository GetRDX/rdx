//! The frame sink's queue between the attempt's receive thread and the decode thread, and when
//! it asks the host for a key frame: the Direct decode rules of `docs/direct.md` §9.2 as the
//! macOS and Windows presenters keep them (`native/presenter/src/decoder-state.h` and
//! `direct-media-backlog.h`).
//!
//! - An attempt decodes from its first key frame. A frame that cannot be decoded (one before
//!   the key frame, or after a stream error) is dropped, and the host is asked for a key frame
//!   once per resync with RECOVER's `stream_error`.
//! - The decoder is behind when the oldest waiting frame has waited 100 ms, or when more than
//!   16 wait: the queue is dropped and the host is asked once with `decode_backlog`. A burst
//!   after a blackout that drains sooner is no backlog. A key frame ends a backlog, unless 16
//!   key frames are queued already behind a decoder that does not take them.
//! - A frame the decoder failed on resyncs without a request: the endpoint asks the host
//!   itself when it is told `decode_failed`.
//!
//! The receive thread never waits here for the decoder: a frame is copied in and the call
//! returns, since a sink call held for 3 s ends the attempt.

use std::collections::VecDeque;

/// How long the oldest waiting frame may wait before the decoder counts as behind.
pub const BACKLOG_WAIT_US: i64 = 100_000;
/// More waiting frames than this and the decoder counts as behind.
pub const BACKLOG_MAX_JOBS: usize = 16;
/// Key frames queue during a backlog (the one that ends it), but not without bound.
pub const MAX_QUEUED_KEY_FRAMES: usize = 16;
/// RECOVER's reasons (`docs/direct.md` §5.12).
pub const RECOVER_DECODE_BACKLOG: u32 = 4;
pub const RECOVER_STREAM_ERROR: u32 = 5;

/// One access unit for the decoder.
#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    pub attempt: u32,
    pub frame_id: u32,
    pub codec: u16,
    pub is_key: bool,
    pub data: Vec<u8>,
}

/// Ask the host for a key frame: `request_keyframe(frame_id, reason)` of `attempt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyRequest {
    pub attempt: u32,
    pub frame_id: u32,
    pub reason: u32,
}

#[derive(Default)]
pub struct Feed {
    jobs: VecDeque<(Job, i64)>,
    /// The attempt frames belong to, as the sink was told.
    attempt: Option<u32>,
    /// Nothing decodes until the next key frame.
    is_waiting: bool,
    /// The host was asked for a key frame since the last resync, or the endpoint asks itself.
    is_requested: bool,
    is_closed: bool,
}

impl Feed {
    /// A new attempt begins: its frames decode from its first key frame on.
    pub fn began(&mut self, attempt: u32) {
        self.jobs.clear();
        self.attempt = Some(attempt);
        self.is_waiting = true;
        self.is_requested = false;
    }

    /// The attempt ended: what it queued is dropped, and its frames from now on too.
    pub fn ended(&mut self, attempt: u32) {
        if self.attempt == Some(attempt) {
            self.jobs.clear();
            self.attempt = None;
        }
    }

    /// The sink is being detached: nothing more is queued or handed out.
    pub fn close(&mut self) {
        self.is_closed = true;
        self.jobs.clear();
    }

    pub fn is_closed(&self) -> bool {
        self.is_closed
    }

    /// One frame from the receive thread at `now_us`, copied when it is queued. Some when the
    /// host is to be asked for a key frame.
    pub fn frame(
        &mut self,
        frame_id: u32,
        codec: u16,
        is_key: bool,
        data: &[u8],
        now_us: i64,
    ) -> Option<KeyRequest> {
        let attempt = self.attempt.filter(|_| !self.is_closed)?;
        let is_behind = self.is_behind(now_us);
        if is_key {
            // A backlog is dropped in favour of the key frame that ends it before checking
            // the key-frame queue cap, so count- or time-based backlog recovery never drops
            // the arriving recovery key frame itself.
            if self.is_waiting || is_behind {
                self.jobs.clear();
            }
            if self.jobs.len() >= MAX_QUEUED_KEY_FRAMES {
                return self.resync(attempt, frame_id, RECOVER_DECODE_BACKLOG);
            }
            self.is_waiting = false;
            self.is_requested = false;
        } else if self.is_waiting {
            return self.resync(attempt, frame_id, RECOVER_STREAM_ERROR);
        } else if is_behind {
            return self.resync(attempt, frame_id, RECOVER_DECODE_BACKLOG);
        }
        let job = Job {
            attempt,
            frame_id,
            codec,
            is_key,
            data: data.to_vec(),
        };
        self.jobs.push_back((job, now_us));
        None
    }

    /// The oldest waiting frame, for the decoder.
    pub fn next(&mut self) -> Option<Job> {
        self.jobs.pop_front().map(|(job, _)| job)
    }

    /// The decoder failed on a frame of `attempt`: nothing decodes until the next key frame,
    /// and the endpoint, told `decode_failed`, asks the host for it.
    pub fn decode_failed(&mut self, attempt: u32) {
        if self.attempt == Some(attempt) {
            self.wait();
            self.is_requested = true;
        }
    }

    /// The decoder found the stream broken at `frame_id` of `attempt` (a missing reference or
    /// parameter set): nothing decodes until the next key frame, which is asked for here.
    pub fn stream_error(&mut self, attempt: u32, frame_id: u32) -> Option<KeyRequest> {
        if self.attempt != Some(attempt) {
            return None;
        }
        self.resync(attempt, frame_id, RECOVER_STREAM_ERROR)
    }

    /// The decoder is behind the stream: more than [`BACKLOG_MAX_JOBS`] wait, or the oldest
    /// has waited [`BACKLOG_WAIT_US`].
    fn is_behind(&self, now_us: i64) -> bool {
        let has_waited = |&(_, queued_us): &(Job, i64)| now_us - queued_us >= BACKLOG_WAIT_US;
        self.jobs.len() > BACKLOG_MAX_JOBS || self.jobs.front().is_some_and(has_waited)
    }

    fn wait(&mut self) {
        self.jobs.clear();
        self.is_waiting = true;
    }

    /// Drops what waits and decodes nothing until a key frame, which is asked for once.
    fn resync(&mut self, attempt: u32, frame_id: u32, reason: u32) -> Option<KeyRequest> {
        self.wait();
        if std::mem::replace(&mut self.is_requested, true) {
            return None;
        }
        Some(KeyRequest {
            attempt,
            frame_id,
            reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: bool = true;
    const DELTA: bool = false;
    const H264: u16 = 1;

    fn ids(feed: &mut Feed) -> Vec<u32> {
        std::iter::from_fn(|| feed.next())
            .map(|job| job.frame_id)
            .collect()
    }

    fn asked(attempt: u32, frame_id: u32, reason: u32) -> Option<KeyRequest> {
        Some(KeyRequest {
            attempt,
            frame_id,
            reason,
        })
    }

    #[test]
    fn an_attempt_decodes_from_its_first_key_frame_and_asks_once_for_one_it_lacks() {
        let mut feed = Feed::default();
        assert_eq!(
            feed.frame(1, H264, KEY, b"k", 0),
            None,
            "no attempt was begun"
        );
        assert_eq!(ids(&mut feed), Vec::<u32>::new());

        feed.began(7);
        assert_eq!(
            feed.frame(2, H264, DELTA, b"p", 0),
            asked(7, 2, RECOVER_STREAM_ERROR)
        );
        assert_eq!(
            feed.frame(3, H264, DELTA, b"p", 0),
            None,
            "asked once per resync"
        );
        assert_eq!(feed.frame(4, H264, KEY, b"k", 0), None);
        assert_eq!(feed.frame(5, H264, DELTA, b"p", 0), None);
        let first = feed.next().unwrap();
        assert_eq!(
            first,
            Job {
                attempt: 7,
                frame_id: 4,
                codec: H264,
                is_key: true,
                data: b"k".to_vec(),
            }
        );
        assert_eq!(ids(&mut feed), [5]);

        // The next attempt starts over: what the last one queued is not decoded.
        assert_eq!(feed.frame(6, H264, DELTA, b"p", 0), None);
        feed.began(8);
        assert_eq!(ids(&mut feed), Vec::<u32>::new());
        assert_eq!(feed.frame(1, H264, KEY, b"k", 0), None);
        feed.ended(7);
        assert_eq!(
            ids(&mut feed),
            [1],
            "the end of another attempt changes nothing"
        );
        feed.ended(8);
        assert_eq!(feed.frame(2, H264, KEY, b"k", 0), None);
        assert_eq!(
            ids(&mut feed),
            Vec::<u32>::new(),
            "an ended attempt queues nothing"
        );

        feed.began(9);
        assert_eq!(feed.frame(1, H264, KEY, b"k", 0), None);
        feed.close();
        assert!(feed.is_closed());
        assert_eq!(feed.next(), None);
        assert_eq!(feed.frame(2, H264, KEY, b"k", 0), None);
    }

    #[test]
    fn a_decoder_that_falls_behind_is_resynced_at_the_next_key_frame() {
        let mut feed = Feed::default();
        feed.began(1);
        // Seventeen frames may wait; the eighteenth finds the decoder behind.
        feed.frame(1, H264, KEY, b"k", 0);
        for id in 2..=17 {
            assert_eq!(feed.frame(id, H264, DELTA, b"p", 1_000), None, "frame {id}");
        }
        assert_eq!(
            feed.frame(18, H264, DELTA, b"p", 2_000),
            asked(1, 18, RECOVER_DECODE_BACKLOG)
        );
        assert_eq!(ids(&mut feed), Vec::<u32>::new(), "the backlog is dropped");
        assert_eq!(feed.frame(19, H264, DELTA, b"p", 3_000), None);
        assert_eq!(feed.frame(20, H264, KEY, b"k", 4_000), None);
        assert_eq!(feed.frame(21, H264, DELTA, b"p", 5_000), None);
        assert_eq!(ids(&mut feed), [20, 21]);

        // A burst the decoder takes in time is no backlog; a frame that waited 100 ms is.
        feed.frame(22, H264, DELTA, b"p", 100_000);
        feed.frame(23, H264, DELTA, b"p", 150_000);
        assert_eq!(feed.next().unwrap().frame_id, 22);
        assert_eq!(feed.frame(24, H264, DELTA, b"p", 199_999), None);
        assert_eq!(
            feed.frame(25, H264, DELTA, b"p", 250_000),
            asked(1, 25, RECOVER_DECODE_BACKLOG)
        );
        // A key frame that comes while the decoder is behind ends the backlog.
        feed.frame(26, H264, KEY, b"k", 260_000);
        feed.frame(27, H264, DELTA, b"p", 270_000);
        assert_eq!(feed.frame(28, H264, KEY, b"k", 360_000), None);
        assert_eq!(ids(&mut feed), [28]);

        // A key frame that arrives once more than BACKLOG_MAX_JOBS frames are queued drops
        // the count-based backlog and is queued itself rather than being dropped by the
        // MAX_QUEUED_KEY_FRAMES cap.
        feed.frame(200, H264, KEY, b"k", 500_000);
        for id in 201..=216 {
            assert_eq!(feed.frame(id, H264, DELTA, b"p", 501_000), None);
        }
        assert_eq!(feed.frame(217, H264, KEY, b"k", 502_000), None);
        assert_eq!(ids(&mut feed), [217]);

        // Key frames queue behind a decoder that takes none, but not without bound.
        for id in 30..30 + MAX_QUEUED_KEY_FRAMES as u32 {
            // At one time: a burst, not frames that waited.
            assert_eq!(
                feed.frame(id, H264, KEY, b"k", 400_000),
                None,
                "key frame {id}"
            );
        }
        assert_eq!(
            feed.frame(99, H264, KEY, b"k", 400_000),
            asked(1, 99, RECOVER_DECODE_BACKLOG)
        );
        assert_eq!(ids(&mut feed), Vec::<u32>::new());
    }

    /// The endpoint asks for a key frame itself when it is told that a decode failed, so the
    /// sink then only drops frames; for a stream it found broken the sink asks, once.
    #[test]
    fn a_decode_failure_resyncs_without_asking_and_a_stream_error_asks_once() {
        let mut feed = Feed::default();
        feed.began(3);
        feed.frame(1, H264, KEY, b"k", 0);
        feed.frame(2, H264, DELTA, b"p", 0);
        feed.decode_failed(3);
        assert_eq!(ids(&mut feed), Vec::<u32>::new());
        assert_eq!(feed.frame(3, H264, DELTA, b"p", 0), None);
        assert_eq!(ids(&mut feed), Vec::<u32>::new());
        feed.frame(4, H264, KEY, b"k", 0);
        feed.frame(5, H264, DELTA, b"p", 0);

        assert_eq!(feed.stream_error(3, 5), asked(3, 5, RECOVER_STREAM_ERROR));
        assert_eq!(ids(&mut feed), Vec::<u32>::new());
        assert_eq!(feed.frame(6, H264, DELTA, b"p", 0), None);
        assert_eq!(feed.stream_error(3, 6), None, "asked once per resync");

        // A report of an attempt that is over changes nothing.
        feed.frame(7, H264, KEY, b"k", 0);
        feed.decode_failed(2);
        assert_eq!(feed.stream_error(2, 7), None);
        assert_eq!(ids(&mut feed), [7]);
    }
}
