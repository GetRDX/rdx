//! The bounded lock-free queue between the viewer's receive thread and the output callback
//! (§6.1): one producer, one consumer, [`QUEUE_FRAMES`] fixed slots, no allocation after it
//! is made. The receive thread puts in each frame not yet held: the primary, and the
//! redundant one when seq − 1 is missing ([`Producer::push_body`]).
//!
//! Each end is owned by one thread (neither is `Clone`, and both take `&mut self`), so the
//! ring needs only two counters: the producer alone writes `tail` and the slot it names
//! before publishing it, the consumer alone writes `head` and reads the slot it names after
//! seeing it published. Neither waits, locks or allocates.

use crate::body::{AudioBody, AudioCodec, BodyPoint, Flags, PRIMARY_MAX_LEN, REDUNDANT_MAX_LEN};
use crate::{AUDIO_FRAME_MS, AUDIO_LOW_DATA_FRAME_MS};

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub const QUEUE_FRAMES: usize = 32;

// A slot holds either frame of a body.
const _: () = assert!(REDUNDANT_MAX_LEN == PRIMARY_MAX_LEN);
// The counters wrap at a multiple of the ring's size, so a slot's index survives the wrap.
const _: () = assert!(QUEUE_FRAMES.is_power_of_two());

/// One frame in its slot.
#[derive(Clone, Copy)]
pub struct QueuedFrame {
    pub seq: u32,
    /// Host clock, microseconds, of the frame's first sample.
    pub capture_us: i64,
    /// Viewer clock, microseconds, when its packet arrived.
    pub arrival_us: i64,
    /// The flags of the packet the frame came in. A redundant frame says neither RESET nor
    /// PAUSE: those were its own packet's, which did not arrive.
    pub flags: Flags,
    /// The negotiated Opus frame cadence carried by this frame (10 ms or 20 ms low-data).
    pub codec: AudioCodec,
    /// The frame came as the redundant one of the packet of `seq + 1`.
    pub redundant: bool,
    pub len: u16,
    pub bytes: [u8; PRIMARY_MAX_LEN],
}

impl QueuedFrame {
    pub(crate) const EMPTY: Self = Self {
        seq: 0,
        capture_us: 0,
        arrival_us: 0,
        flags: Flags {
            reset: false,
            pause: false,
            point: BodyPoint::Full,
        },
        codec: AudioCodec::Opus10ms,
        redundant: false,
        len: 0,
        bytes: [0; PRIMARY_MAX_LEN],
    };

    /// Nominal capture span of this frame in microseconds (10 ms or 20 ms).
    pub fn frame_us(&self) -> i64 {
        match self.codec {
            AudioCodec::Opus10ms => i64::from(AUDIO_FRAME_MS) * 1_000,
            AudioCodec::Opus20ms => i64::from(AUDIO_LOW_DATA_FRAME_MS) * 1_000,
        }
    }

    /// The Opus frame.
    pub fn frame(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len).min(PRIMARY_MAX_LEN)]
    }

    /// A frame of a parsed body, whose frames are at most [`PRIMARY_MAX_LEN`] bytes.
    fn of(
        seq: u32,
        capture_us: i64,
        arrival_us: i64,
        flags: Flags,
        codec: AudioCodec,
        frame: &[u8],
    ) -> Self {
        let len = frame.len().min(PRIMARY_MAX_LEN);
        let mut bytes = [0; PRIMARY_MAX_LEN];
        bytes[..len].copy_from_slice(&frame[..len]);
        Self {
            seq,
            capture_us,
            arrival_us,
            flags,
            codec,
            redundant: false,
            len: len as u16,
            bytes,
        }
    }
}

/// The queue is full and the frame was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

/// A counter on a cache line of its own, so the two ends do not share one.
#[repr(align(128))]
struct Counter(AtomicUsize);

struct Ring {
    slots: [UnsafeCell<QueuedFrame>; QUEUE_FRAMES],
    /// Frames taken; written by the consumer only.
    head: Counter,
    /// Frames put; written by the producer only.
    tail: Counter,
}

// SAFETY: a slot is written only by the producer, only while `tail - head` says the consumer
// does not hold it (the consumer's release of `head` is acquired before the write), and it is
// published by the release of `tail`; it is read only by the consumer after acquiring that
// `tail`, and given back by the release of `head`. The two ends are each owned by one thread
// at a time, so no slot is ever written and read at once.
unsafe impl Sync for Ring {}

/// The receive thread's end.
pub struct Producer {
    ring: Arc<Ring>,
    held: Held,
}

/// The output callback's end.
pub struct Consumer {
    ring: Arc<Ring>,
}

/// A new queue. It allocates its slots here, once; nothing after this does.
pub fn queue() -> (Producer, Consumer) {
    let ring = Arc::new(Ring {
        slots: std::array::from_fn(|_| UnsafeCell::new(QueuedFrame::EMPTY)),
        head: Counter(AtomicUsize::new(0)),
        tail: Counter(AtomicUsize::new(0)),
    });
    (
        Producer {
            ring: Arc::clone(&ring),
            held: Held::default(),
        },
        Consumer { ring },
    )
}

impl Producer {
    pub fn push(&mut self, frame: &QueuedFrame) -> Result<(), Full> {
        let ring = &*self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let head = ring.head.0.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= QUEUE_FRAMES {
            return Err(Full);
        }
        // SAFETY: see `Ring`: the slot at `tail` is not the consumer's until `tail` is
        // published below.
        unsafe { *ring.slots[tail % QUEUE_FRAMES].get() = *frame };
        ring.tail.0.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Puts in the frames of one parsed AUDIO body that are not yet held, and gives how
    /// many: the redundant frame first (seq − 1, captured 10 ms earlier) when that seq was
    /// not put in, then the primary unless its seq was. A body with RESET, or one that is
    /// not after the newest seq but was captured after it, starts a new reckoning (a new
    /// attempt counts from 0 again). A frame the full queue refused is not held, so a later
    /// packet's redundant copy can still bring it; `Full` says at least one was refused.
    pub fn push_body(&mut self, body: &AudioBody<'_>, arrival_us: i64) -> Result<usize, Full> {
        self.push_body_with_codec(body, AudioCodec::Opus10ms, arrival_us)
    }

    /// Same as [`Self::push_body`], preserving the negotiated [`AudioCodec`] (10 ms or 20 ms
    /// low-data) and adjusting the redundant frame's capture timestamp by that codec's frame span.
    pub fn push_body_with_codec(
        &mut self,
        body: &AudioBody<'_>,
        codec: AudioCodec,
        arrival_us: i64,
    ) -> Result<usize, Full> {
        if body.flags.reset || self.held.is_new_stream(body.seq, body.capture_us) {
            self.held = Held::default();
        }
        let frame_us = match codec {
            AudioCodec::Opus10ms => i64::from(AUDIO_FRAME_MS) * 1_000,
            AudioCodec::Opus20ms => i64::from(AUDIO_LOW_DATA_FRAME_MS) * 1_000,
        };
        let mut pushed = 0;
        let mut refused = false;
        let carries_previous = !body.redundant.is_empty() && body.seq != 0;
        let previous = body.seq.wrapping_sub(1);
        if carries_previous && !self.held.has(previous) {
            let flags = Flags {
                reset: false,
                pause: false,
                point: body.flags.point,
            };
            let capture_us = body.capture_us.saturating_sub(frame_us);
            let mut frame = QueuedFrame::of(
                previous,
                capture_us,
                arrival_us,
                flags,
                codec,
                body.redundant,
            );
            frame.redundant = true;
            match self.push(&frame) {
                Ok(()) => {
                    self.held.mark(previous, capture_us);
                    pushed += 1;
                }
                Err(Full) => refused = true,
            }
        }
        if !self.held.has(body.seq) {
            let frame = QueuedFrame::of(
                body.seq,
                body.capture_us,
                arrival_us,
                body.flags,
                codec,
                body.primary,
            );
            match self.push(&frame) {
                Ok(()) => {
                    self.held.mark(body.seq, body.capture_us);
                    pushed += 1;
                }
                Err(Full) => refused = true,
            }
        }
        if refused {
            Err(Full)
        } else {
            Ok(pushed)
        }
    }
}

impl Consumer {
    pub fn pop(&mut self) -> Option<QueuedFrame> {
        let ring = &*self.ring;
        let head = ring.head.0.load(Ordering::Relaxed);
        let tail = ring.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: see `Ring`: the slot at `head` was published by the acquired `tail` and is
        // not the producer's until `head` is released below.
        let frame = unsafe { *ring.slots[head % QUEUE_FRAMES].get() };
        ring.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(frame)
    }
}

/// The seqs the receive thread put in: the newest and the 63 before it.
#[derive(Default)]
struct Held {
    newest: Option<(u32, i64)>,
    /// Bit k: newest − k was put in.
    bits: u64,
}

impl Held {
    fn has(&self, seq: u32) -> bool {
        let Some((newest, _)) = self.newest else {
            return false;
        };
        let back = newest.wrapping_sub(seq);
        back < 64 && self.bits >> back & 1 == 1
    }

    /// `seq` is not after the newest seq but its capture is: the host counts anew.
    fn is_new_stream(&self, seq: u32, capture_us: i64) -> bool {
        self.newest.is_some_and(|(newest, newest_capture)| {
            !is_after(seq, newest) && capture_us > newest_capture
        })
    }

    fn mark(&mut self, seq: u32, capture_us: i64) {
        match self.newest {
            Some((newest, _)) if !is_after(seq, newest) => {
                let back = newest.wrapping_sub(seq);
                if back < 64 {
                    self.bits |= 1 << back;
                }
            }
            Some((newest, _)) => {
                let ahead = seq.wrapping_sub(newest);
                self.bits = if ahead >= 64 { 0 } else { self.bits << ahead } | 1;
                self.newest = Some((seq, capture_us));
            }
            None => {
                self.bits = 1;
                self.newest = Some((seq, capture_us));
            }
        }
    }
}

/// `a` comes after `b` in the wrapping order of seqs.
pub(crate) fn is_after(a: u32, b: u32) -> bool {
    let ahead = a.wrapping_sub(b);
    ahead != 0 && ahead < 1 << 31
}
