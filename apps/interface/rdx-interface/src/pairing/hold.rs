//! The `pairing-hold:<ms>` development fault: the sheet keeps showing Pairing for at least that
//! long after the core says it, then takes what the core said meanwhile, in order, so a live
//! screenshot can show a state that passes too fast. Without the fault every state passes
//! through as it comes. Every moment is the caller's, in milliseconds on the window's clock.

use rdx_viewer_core::facade::PairingState;
use std::collections::VecDeque;

pub struct Hold {
    ms: Option<u64>,
    /// Until when what the core says waits.
    until: Option<u64>,
    waiting: VecDeque<PairingState>,
}

impl Hold {
    pub fn new(ms: Option<u64>) -> Self {
        Self {
            ms,
            until: None,
            waiting: VecDeque::new(),
        }
    }

    /// The core said `state` at `now`: what the sheet takes now, in order.
    pub fn arrive(&mut self, state: PairingState, now: u64) -> Vec<PairingState> {
        self.waiting.push_back(state);
        self.release(now)
    }

    /// The hold's time may have come at `now`: what waited and the sheet takes now, in order.
    /// A Pairing among it holds again from `now`.
    pub fn release(&mut self, now: u64) -> Vec<PairingState> {
        let mut taken = Vec::new();
        while self.until.is_none_or(|until| now >= until) {
            self.until = None;
            let Some(state) = self.waiting.pop_front() else {
                break;
            };
            if state == PairingState::Pairing {
                self.until = self.ms.map(|ms| now.saturating_add(ms));
            }
            taken.push(state);
        }
        taken
    }

    /// When the hold next lets something through, while something waits.
    pub fn wakes_at(&self) -> Option<u64> {
        self.until.filter(|_| !self.waiting.is_empty())
    }
}
