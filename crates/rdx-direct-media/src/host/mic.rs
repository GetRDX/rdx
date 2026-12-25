//! Bounded lock-free 32-frame SPSC receiver queue for viewer-to-host MIC_AUDIO (0x31) bodies.
//!
//! Allocated once per host controller; pushing on the UDP receive path and popping on the host
//! microphone decoder thread take no locks and perform zero heap allocations.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::v2::MIC_AUDIO_BODY_MAX_LEN;

pub const MIC_QUEUE_FRAMES: usize = 32;

const _: () = assert!(MIC_QUEUE_FRAMES.is_power_of_two());

/// One opened MIC_AUDIO body delivered from a validated Direct v2 attempt.
#[derive(Clone, Copy)]
pub struct MicPacket {
    pub arrival_us: i64,
    pub len: u16,
    pub body: [u8; MIC_AUDIO_BODY_MAX_LEN],
}

impl MicPacket {
    const EMPTY: Self = Self {
        arrival_us: 0,
        len: 0,
        body: [0u8; MIC_AUDIO_BODY_MAX_LEN],
    };

    pub fn as_bytes(&self) -> &[u8] {
        &self.body[..usize::from(self.len).min(MIC_AUDIO_BODY_MAX_LEN)]
    }
}

impl std::fmt::Debug for MicPacket {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("MicPacket")
            .field("arrival_us", &self.arrival_us)
            .field("len", &self.len)
            .finish()
    }
}

#[repr(align(128))]
struct Counter(AtomicUsize);

struct Ring {
    slots: [UnsafeCell<MicPacket>; MIC_QUEUE_FRAMES],
    head: Counter,
    tail: Counter,
}

// SAFETY: Single producer (`MicSender`, serialized under `HostEngine`) writes `slots[tail % N]`
// only while `tail - head < N`, then Release-stores `tail`. Single consumer (`MicReceiver`,
// non-`Clone` `&mut self`) Acquire-loads `tail`, reads `slots[head % N]`, then Release-stores
// `head`.
unsafe impl Sync for Ring {}

pub(crate) struct MicSender {
    ring: Arc<Ring>,
}

/// Consumer end of the host controller's bounded lock-free 32-frame MIC_AUDIO SPSC queue.
pub struct MicReceiver {
    ring: Arc<Ring>,
}

pub(crate) fn mic_channel() -> (MicSender, MicReceiver) {
    let ring = Arc::new(Ring {
        slots: std::array::from_fn(|_| UnsafeCell::new(MicPacket::EMPTY)),
        head: Counter(AtomicUsize::new(0)),
        tail: Counter(AtomicUsize::new(0)),
    });
    (
        MicSender {
            ring: Arc::clone(&ring),
        },
        MicReceiver { ring },
    )
}

impl MicSender {
    /// Copies `body` into the next free slot without allocating. Returns `false` if the ring is
    /// full or `body` exceeds [`MIC_AUDIO_BODY_MAX_LEN`].
    pub(crate) fn push(&mut self, arrival_us: i64, body: &[u8]) -> bool {
        if body.len() > MIC_AUDIO_BODY_MAX_LEN {
            return false;
        }
        let ring = &*self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let head = ring.head.0.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= MIC_QUEUE_FRAMES {
            return false;
        }
        // SAFETY: slot at `tail % MIC_QUEUE_FRAMES` is unowned by the consumer until `tail` advances.
        let slot = unsafe { &mut *ring.slots[tail % MIC_QUEUE_FRAMES].get() };
        slot.arrival_us = arrival_us;
        slot.len = body.len() as u16;
        slot.body[..body.len()].copy_from_slice(body);
        ring.tail.0.store(tail.wrapping_add(1), Ordering::Release);
        true
    }
}

impl MicReceiver {
    /// Pops the oldest received MIC_AUDIO packet without locking or allocating.
    pub fn pop(&mut self) -> Option<MicPacket> {
        let ring = &*self.ring;
        let head = ring.head.0.load(Ordering::Relaxed);
        let tail = ring.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: slot at `head % MIC_QUEUE_FRAMES` was published by the producer's Release store.
        let packet = unsafe { *ring.slots[head % MIC_QUEUE_FRAMES].get() };
        ring.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(packet)
    }

    /// Wait-free O(1) drain of all currently published packets (bounded to `MIC_QUEUE_FRAMES`).
    pub fn drain(&mut self) -> usize {
        let ring = &*self.ring;
        let head = ring.head.0.load(Ordering::Relaxed);
        let tail = ring.tail.0.load(Ordering::Acquire);
        let dropped = tail.wrapping_sub(head);
        if dropped > 0 {
            ring.head.0.store(tail, Ordering::Release);
        }
        dropped
    }
}
