//! Packet numbers and the replay window (docs/direct.md §4.4, §4.5).

use std::sync::atomic::{AtomicU64, Ordering};

/// The replay window's packets.
pub const REPLAY_WINDOW: u64 = 4096;
/// A sender about to use this packet number stops the attempt (§4.4).
pub const PN_LIMIT: u64 = (1 << 48) - 1;

/// One atomic counter per sending direction; numbers are allocated at seal time (§4.4).
#[derive(Debug, Default)]
pub struct PnCounter(AtomicU64);

impl PnCounter {
    /// The next packet number, or None when the sender is about to use 2^48 − 1.
    pub fn next(&self) -> Option<u64> {
        let pn = self.0.fetch_add(1, Ordering::Relaxed);
        (pn < PN_LIMIT).then_some(pn)
    }

    #[cfg(test)]
    fn starting_at(pn: u64) -> Self {
        Self(AtomicU64::new(pn))
    }
}

const WINDOW_WORDS: usize = (REPLAY_WINDOW / 64) as usize;

/// A 4096-packet sliding window (§4.5): checked before AEAD, updated only after a successful open.
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    highest: Option<u64>,
    bits: [u64; WINDOW_WORDS],
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self {
            highest: None,
            bits: [0; WINDOW_WORDS],
        }
    }
}

impl ReplayWindow {
    fn slot(pn: u64) -> (usize, u64) {
        let index = pn % REPLAY_WINDOW;
        ((index / 64) as usize, 1u64 << (index % 64))
    }

    /// False when the packet is too old or already seen.
    pub fn check(&self, pn: u64) -> bool {
        let Some(highest) = self.highest else {
            return true;
        };
        if pn > highest {
            return true;
        }
        if pn + REPLAY_WINDOW <= highest {
            return false;
        }
        let (word, bit) = Self::slot(pn);
        self.bits[word] & bit == 0
    }

    pub fn update(&mut self, pn: u64) {
        match self.highest {
            Some(highest) if pn <= highest => {}
            Some(highest) => {
                let advance = pn - highest;
                if advance >= REPLAY_WINDOW {
                    self.bits = [0; WINDOW_WORDS];
                } else {
                    for cleared in highest + 1..=pn {
                        let (word, bit) = Self::slot(cleared);
                        self.bits[word] &= !bit;
                    }
                }
                self.highest = Some(pn);
            }
            None => self.highest = Some(pn),
        }
        let (word, bit) = Self::slot(pn);
        self.bits[word] |= bit;
    }

    /// Records every packet number `other` holds within its window, as if each had been updated here: the windows
    /// line up on the higher of the two highest numbers, and what has fallen out of this window stays out.
    pub fn absorb(&mut self, other: &ReplayWindow) {
        let Some(highest) = other.highest else {
            return;
        };
        for pn in highest.saturating_sub(REPLAY_WINDOW - 1)..=highest {
            if !other.check(pn) && self.check(pn) {
                self.update(pn);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_numbers_stop_before_the_limit() {
        let counter = PnCounter::default();
        assert_eq!(counter.next(), Some(0));
        assert_eq!(counter.next(), Some(1));
        let near = PnCounter::starting_at((1 << 48) - 2);
        assert_eq!(near.next(), Some((1 << 48) - 2));
        assert_eq!(near.next(), None, "2^48 - 1 is never used");
        assert_eq!(near.next(), None);
    }

    #[test]
    fn replay_window_accepts_once_and_slides() {
        let mut window = ReplayWindow::default();
        assert!(window.check(5));
        window.update(5);
        assert!(!window.check(5));
        assert!(window.check(4));
        assert!(window.check(6));
        window.update(5000);
        assert!(!window.check(5000));
        assert!(!window.check(904), "pn + 4096 <= highest");
        assert!(window.check(905));
        window.update(905);
        assert!(!window.check(905));
        window.update(5001);
        assert!(window.check(4999));
        window.update(20_000);
        assert!(window.check(19_999));
        assert!(!window.check(15_904));
    }
}
