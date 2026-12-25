//! The frames the buffer holds, in a slot per seq: the next one to play and the 31 after it.

use crate::queue::QueuedFrame;

pub(super) const STORE_FRAMES: u32 = 32;

#[derive(Clone, Copy)]
struct Slot {
    is_held: bool,
    frame: QueuedFrame,
}

pub(super) struct Store {
    slots: [Slot; STORE_FRAMES as usize],
    held: usize,
}

/// What a skip passed over.
pub(super) struct Skipped {
    /// Frames held there, now dropped.
    pub held: u64,
    /// Places with no frame.
    pub missing: u64,
}

impl Store {
    pub(super) fn new() -> Box<Self> {
        Box::new(Self {
            slots: [Slot {
                is_held: false,
                frame: QueuedFrame::EMPTY,
            }; STORE_FRAMES as usize],
            held: 0,
        })
    }

    fn slot(seq: u32) -> usize {
        (seq % STORE_FRAMES) as usize
    }

    pub(super) fn held(&self) -> usize {
        self.held
    }

    pub(super) fn get(&self, seq: u32) -> Option<&QueuedFrame> {
        let slot = &self.slots[Self::slot(seq)];
        (slot.is_held && slot.frame.seq == seq).then_some(&slot.frame)
    }

    pub(super) fn take(&mut self, seq: u32) -> Option<QueuedFrame> {
        let slot = &mut self.slots[Self::slot(seq)];
        if !(slot.is_held && slot.frame.seq == seq) {
            return None;
        }
        slot.is_held = false;
        self.held -= 1;
        Some(slot.frame)
    }

    /// Holds `frame`, whose seq is within the 32 from the next one to play; one already held
    /// is a duplicate and changes nothing.
    pub(super) fn put(&mut self, frame: &QueuedFrame) {
        let slot = &mut self.slots[Self::slot(frame.seq)];
        if slot.is_held {
            // The slot holds this seq (a duplicate) or none of the window's: every held frame
            // is within it, and the window has one slot per seq.
            return;
        }
        *slot = Slot {
            is_held: true,
            frame: *frame,
        };
        self.held += 1;
    }

    /// The first held seq from `from` on.
    pub(super) fn first(&self, from: u32) -> Option<u32> {
        (0..STORE_FRAMES)
            .map(|offset| from.wrapping_add(offset))
            .find(|&seq| self.get(seq).is_some())
    }

    /// The last held seq from `from` on.
    pub(super) fn last(&self, from: u32) -> Option<u32> {
        (0..STORE_FRAMES)
            .rev()
            .map(|offset| from.wrapping_add(offset))
            .find(|&seq| self.get(seq).is_some())
    }

    /// Drops the `count` places from `from` on.
    pub(super) fn skip(&mut self, from: u32, count: u32) -> Skipped {
        let mut skipped = Skipped {
            held: 0,
            missing: u64::from(count),
        };
        for offset in 0..count.min(STORE_FRAMES) {
            if self.take(from.wrapping_add(offset)).is_some() {
                skipped.held += 1;
                skipped.missing -= 1;
            }
        }
        skipped
    }

    /// Drops every frame and gives how many there were.
    pub(super) fn clear(&mut self) -> u64 {
        let held = self.held as u64;
        for slot in &mut self.slots {
            slot.is_held = false;
        }
        self.held = 0;
        held
    }
}
