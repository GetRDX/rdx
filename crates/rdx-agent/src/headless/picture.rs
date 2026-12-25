//! The headless driver's presenter: a frame sink (`rdx_frame_sink.h`) that decodes each
//! access unit with the system's H.264 decoder (`super::decode`) and keeps the newest picture
//! as RGBA.
//!
//! Decoding runs on a thread of its own, fed by a short queue, so a slow decode never holds
//! the attempt's receive thread (holding it 3 s ends the attempt). Each picture is reported
//! decoded and presented as soon as it is decoded: the core puts a session in `Presenting`,
//! and lets input go, only once a frame was presented.
//!
//! Reports belong to the attempt the sink was last told of. They are made under the sink's
//! own report lock, and `attempt_began` takes that lock, so once it returns no report of the
//! attempt before can still be under way. No report waits for a sink call, so the core's
//! sink lock held around `attempt_began` cannot wait on a report that waits on it.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::decode::Decoder;
use rdx_viewer_core::frame_sink::{now_us, RdxFrame, RdxFrameReports, RdxFrameSink, RDX_FRAME_KEY};

/// Access units waiting for the decoder. More than this and the decoder has fallen behind:
/// the queue is dropped and a key frame asked for, rather than showing old pictures.
const QUEUE_LIMIT: usize = 16;
/// RECOVER's reason for a decoder that fell behind (`docs/direct.md` §3.7).
const DECODE_BACKLOG: u32 = 4;
/// While the decoder is behind, a picture is still turned into RGBA this often, so the
/// newest one a caller sees is never much older than the stream.
const CONVERT_AT_LEAST_EVERY: Duration = Duration::from_millis(100);

/// The newest decoded picture: `rgba` holds `width * height` pixels of four bytes.
#[derive(Clone)]
pub(crate) struct Picture {
    /// Rises with each picture, across attempts; 0 is no picture.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The report functions the core handed to `attached`.
#[derive(Clone, Copy)]
struct ReportCalls {
    context: *mut c_void,
    decoded: Option<unsafe extern "C" fn(*mut c_void, u32, i64, i32, u32, u32)>,
    presented: Option<unsafe extern "C" fn(*mut c_void, u32, i64, i64)>,
    decode_failed: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    request_keyframe: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
}

// SAFETY: the header makes every report callable from any thread; the context is only passed
// back to them.
unsafe impl Send for ReportCalls {}

#[derive(Default)]
struct ReportState {
    calls: Option<ReportCalls>,
    /// The attempt the sink was last told the beginning of, while it runs.
    attempt: Option<u32>,
    /// Set before the sink is detached: no report is made from then on.
    is_closed: bool,
}

struct Job {
    attempt: u32,
    frame_id: u32,
    data: Vec<u8>,
}

#[derive(Default)]
struct Feed {
    jobs: VecDeque<Job>,
    /// The attempt frames belong to, as the sink was told.
    attempt: Option<u32>,
    /// A frame was lost or did not decode: the frames before the next key frame cannot be.
    needs_key: bool,
    is_closed: bool,
}

#[derive(Default)]
struct Shared {
    reports: Mutex<ReportState>,
    feed: Mutex<Feed>,
    fed: Condvar,
    picture: Mutex<Option<Picture>>,
    pictured: Condvar,
    /// The decode thread ended, however it did: no picture follows the newest any more.
    is_decoder_gone: AtomicBool,
    #[cfg(test)]
    before_decode: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

impl Shared {
    #[cfg(test)]
    fn wait_before_decode(&self) {
        let Some((ready, resume)) = locked(&self.before_decode).take() else {
            return;
        };
        if ready.send(()).is_ok() {
            let _ = resume.recv_timeout(Duration::from_secs(30));
        }
    }

    /// Makes a report of `attempt`, unless the sink was told of another since, or closed.
    fn report(&self, attempt: u32, report: impl FnOnce(&ReportCalls)) {
        let state = locked(&self.reports);
        if state.is_closed || state.attempt != Some(attempt) {
            return;
        }
        if let Some(calls) = &state.calls {
            report(calls);
        }
    }

    fn reported_shown(&self, attempt: u32, frame_id: u32, width: u32, height: u32) {
        self.report(attempt, |calls| {
            let decoded_us = now_us();
            // SAFETY: the core's own report functions and context, valid until the sink is
            // detached, which waits for `close` to stop every report first.
            unsafe {
                if let Some(decoded) = calls.decoded {
                    decoded(calls.context, frame_id, decoded_us, 0, width, height);
                }
                if let Some(presented) = calls.presented {
                    let presented_us = now_us();
                    presented(calls.context, frame_id, presented_us, 0);
                }
            }
        });
    }

    fn reported_failed(&self, attempt: u32, frame_id: u32) {
        self.report(attempt, |calls| {
            if let Some(failed) = calls.decode_failed {
                // SAFETY: as in `reported_shown`.
                unsafe { failed(calls.context, frame_id) };
            }
        });
    }

    fn requested_keyframe(&self, attempt: u32, frame_id: u32) {
        self.report(attempt, |calls| {
            if let Some(request) = calls.request_keyframe {
                // SAFETY: as in `reported_shown`.
                unsafe { request(calls.context, frame_id, DECODE_BACKLOG) };
            }
        });
    }

    /// One access unit, copied from the receive thread's frame.
    fn queue(&self, frame_id: u32, is_key: bool, data: &[u8]) {
        let mut feed = locked(&self.feed);
        let Some(attempt) = feed.attempt.filter(|_| !feed.is_closed) else {
            return;
        };
        if feed.needs_key && !is_key {
            return;
        }
        feed.needs_key = false;
        if feed.jobs.len() >= QUEUE_LIMIT {
            feed.jobs.clear();
            if !is_key {
                feed.needs_key = true;
                drop(feed);
                self.requested_keyframe(attempt, frame_id);
                return;
            }
        }
        feed.jobs.push_back(Job {
            attempt,
            frame_id,
            data: data.to_vec(),
        });
        drop(feed);
        self.fed.notify_one();
    }

    fn began(&self, attempt: u32) {
        // Taken first: a report of the attempt before that is under way ends before this
        // returns, and none follows.
        locked(&self.reports).attempt = Some(attempt);
        let mut feed = locked(&self.feed);
        feed.jobs.clear();
        feed.attempt = Some(attempt);
        // The attempt's P frames before its first key frame cannot be decoded.
        feed.needs_key = true;
    }

    fn ended(&self, attempt: u32) {
        {
            let mut reports = locked(&self.reports);
            if reports.attempt == Some(attempt) {
                reports.attempt = None;
            }
        }
        let mut feed = locked(&self.feed);
        if feed.attempt == Some(attempt) {
            feed.jobs.clear();
            feed.attempt = None;
        }
    }

    /// The next access unit, whether the queue is empty after it, or None once closed.
    fn next_job(&self) -> Option<(Job, bool)> {
        let mut feed = locked(&self.feed);
        loop {
            if feed.is_closed {
                return None;
            }
            if let Some(job) = feed.jobs.pop_front() {
                return Some((job, feed.jobs.is_empty()));
            }
            feed = self.fed.wait(feed).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn lost_stream(&self, attempt: u32) {
        let mut feed = locked(&self.feed);
        if feed.attempt == Some(attempt) {
            feed.needs_key = true;
            feed.jobs.clear();
        }
    }

    fn show(&self, width: u32, height: u32, rgba: Vec<u8>) {
        {
            let mut picture = locked(&self.picture);
            let id = picture.as_ref().map_or(0, |picture| picture.id) + 1;
            *picture = Some(Picture {
                id,
                width,
                height,
                rgba: Arc::new(rgba),
            });
        }
        self.pictured.notify_all();
    }

    /// Marks the decode thread gone, and wakes whoever waits for a picture.
    fn decoder_gone(&self) {
        let _picture = locked(&self.picture);
        self.is_decoder_gone.store(true, Ordering::SeqCst);
        self.pictured.notify_all();
    }

    fn close(&self) {
        locked(&self.reports).is_closed = true;
        locked(&self.feed).is_closed = true;
        self.fed.notify_all();
    }
}

/// Says the decode thread is gone when it ends, by a panic as much as by a return.
struct DecoderExit<'a>(&'a Shared);

impl Drop for DecoderExit<'_> {
    fn drop(&mut self) {
        self.0.decoder_gone();
    }
}

/// The decode thread: one decoder per attempt, since each attempt brings its own parameter
/// sets and frame ids.
fn run_decoder(shared: &Shared) {
    let _exit = DecoderExit(shared);
    let mut decoder: Option<(u32, Decoder)> = None;
    let mut converted_at: Option<Instant> = None;
    while let Some((job, is_newest)) = shared.next_job() {
        #[cfg(test)]
        shared.wait_before_decode();
        if decoder.as_ref().map(|(attempt, _)| *attempt) != Some(job.attempt) {
            decoder = Decoder::new().ok().map(|decoder| (job.attempt, decoder));
        }
        let Some((_, current)) = decoder.as_mut() else {
            shared.reported_failed(job.attempt, job.frame_id);
            continue;
        };
        let is_due = converted_at.is_none_or(|at| at.elapsed() >= CONVERT_AT_LEAST_EVERY);
        match current.decode(job.frame_id, &job.data, is_newest || is_due) {
            Ok(pictures) => {
                for picture in pictures {
                    if let Some(rgba) = picture.rgba {
                        shared.show(picture.width, picture.height, rgba);
                        converted_at = Some(Instant::now());
                    }
                    shared.reported_shown(
                        job.attempt,
                        picture.frame_id,
                        picture.width,
                        picture.height,
                    );
                }
            }
            Err(()) => {
                // A decoder that failed may hold a broken state: the next key frame starts a
                // fresh one.
                decoder = None;
                shared.lost_stream(job.attempt);
                shared.reported_failed(job.attempt, job.frame_id);
            }
        }
    }
}

/// The sink's own pointer, as the core passes it back.
///
/// # Safety
///
/// `sink` is the pointer [`FrameSink::c_sink`] gave, and the sink is alive: the core calls no
/// sink function once it was detached, and the sink is detached before it is dropped.
unsafe fn shared_of<'a>(sink: *mut c_void) -> Option<&'a Shared> {
    // SAFETY: by the contract above.
    unsafe { sink.cast::<Shared>().cast_const().as_ref() }
}

/// Runs a sink call. A panic never crosses into C.
fn called(sink: *mut c_void, call: impl FnOnce(&Shared)) {
    // SAFETY: the core passes back the sink pointer it was given.
    let Some(shared) = (unsafe { shared_of(sink) }) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| call(shared)));
}

unsafe extern "C" fn sink_frame(sink: *mut c_void, frame: *const RdxFrame) {
    called(sink, |shared| {
        // SAFETY: the header gives a readable frame whose bytes live for the call.
        let Some(frame) = (unsafe { frame.as_ref() }) else {
            return;
        };
        if frame.data.is_null() || frame.length == 0 {
            return;
        }
        // SAFETY: as above: `length` bytes at `data`.
        let data = unsafe { std::slice::from_raw_parts(frame.data, frame.length) };
        shared.queue(frame.frame_id, frame.flags & RDX_FRAME_KEY != 0, data);
    });
}

unsafe extern "C" fn sink_attached(sink: *mut c_void, reports: *const RdxFrameReports) {
    called(sink, |shared| {
        // SAFETY: the core's reports struct, readable for as long as the sink is attached.
        let Some(reports) = (unsafe { reports.as_ref() }) else {
            return;
        };
        if (reports.struct_size as usize) < size_of::<RdxFrameReports>() {
            return;
        }
        locked(&shared.reports).calls = Some(ReportCalls {
            context: reports.context,
            decoded: reports.decoded,
            presented: reports.presented,
            decode_failed: reports.decode_failed,
            request_keyframe: reports.request_keyframe,
        });
    });
}

unsafe extern "C" fn sink_attempt_began(sink: *mut c_void, attempt: u32) {
    called(sink, |shared| shared.began(attempt));
}

unsafe extern "C" fn sink_attempt_ended(sink: *mut c_void, attempt: u32, _reason: u32) {
    called(sink, |shared| shared.ended(attempt));
}

/// The sink and its decode thread. The core may call into it from the attach until the
/// detach returns, so it is dropped only after that.
pub(crate) struct FrameSink {
    shared: Arc<Shared>,
    decoder: Option<JoinHandle<()>>,
}

impl FrameSink {
    /// Err says why not: the system has no H.264 decoder to give, or no thread.
    pub(crate) fn new() -> Result<Self, String> {
        // A machine that cannot decode is told so now, not by pictures that never come.
        drop(Decoder::new()?);
        let shared = Arc::new(Shared::default());
        let decoding = Arc::clone(&shared);
        let decoder = std::thread::Builder::new()
            .name("rdx-agent-decode".into())
            .spawn(move || run_decoder(&decoding))
            .map_err(|error| format!("the decoder could not be started: {error}"))?;
        Ok(Self {
            shared,
            decoder: Some(decoder),
        })
    }

    #[cfg(test)]
    pub(super) fn pause_before_next_decode(&self) -> (Receiver<()>, Sender<()>) {
        let (ready_tx, ready_rx) = channel();
        let (resume_tx, resume_rx) = channel();
        *locked(&self.shared.before_decode) = Some((ready_tx, resume_rx));
        (ready_rx, resume_tx)
    }

    /// What `rdx_viewer_session_attach_frame_sink` takes. Its pointer is good while `self`
    /// lives.
    pub(crate) fn c_sink(&self) -> RdxFrameSink {
        RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: Arc::as_ptr(&self.shared).cast_mut().cast(),
            frame: Some(sink_frame),
            sample: None,
            attached: Some(sink_attached),
            attempt_began: Some(sink_attempt_began),
            attempt_presenting: None,
            attempt_ended: Some(sink_attempt_ended),
            set_filter: None,
            // H.264 alone, which every attempt offers anyway.
            decoders: 0,
        }
    }

    pub(crate) fn latest(&self) -> Option<Picture> {
        locked(&self.shared.picture).clone()
    }

    /// Whether the decode thread is gone, so that the newest picture is frozen.
    pub(crate) fn is_stopped(&self) -> bool {
        self.shared.is_decoder_gone.load(Ordering::SeqCst)
    }

    /// The first picture newer than `after_id`, or None when none came within `timeout`.
    pub(crate) fn wait_newer(&self, after_id: u64, timeout: Duration) -> Option<Picture> {
        let deadline = Instant::now() + timeout;
        let mut picture = locked(&self.shared.picture);
        loop {
            if let Some(newer) = picture.as_ref().filter(|picture| picture.id > after_id) {
                return Some(newer.clone());
            }
            if self.is_stopped() {
                return None;
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            picture = self
                .shared
                .pictured
                .wait_timeout(picture, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Stops every report and the decode thread. Called before the sink is detached, since
    /// the reports are good only until then; frames that still arrive are dropped.
    pub(crate) fn close(&mut self) {
        self.shared.close();
        if let Some(decoder) = self.decoder.take() {
            let _ = decoder.join();
        }
    }
}

impl Drop for FrameSink {
    fn drop(&mut self) {
        self.close();
    }
}
