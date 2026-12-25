use std::time::Duration;
use tokio::time::Instant;

const INITIAL: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(5);

enum Phase {
    Authenticating(Instant),
    Receiving { last: Instant, advanced: bool },
    Idle,
}

pub(super) struct Watch {
    phase: Phase,
    gaps: [Duration; 8],
    next_gap: usize,
}

impl Watch {
    pub(super) fn authenticating(now: Instant) -> Self {
        Self {
            phase: Phase::Authenticating(now + INITIAL),
            gaps: [Duration::ZERO; 8],
            next_gap: 0,
        }
    }

    pub(super) fn admitted(&mut self, now: Instant) {
        self.phase = Phase::Receiving {
            last: now,
            advanced: false,
        };
    }

    pub(super) fn wait(&mut self, now: Instant) {
        if matches!(self.phase, Phase::Idle) {
            self.admitted(now);
        }
    }

    pub(super) fn progress(&mut self, now: Instant) {
        match self.phase {
            Phase::Receiving { last, .. } => {
                let gap = now.saturating_duration_since(last);
                if !gap.is_zero() {
                    self.gaps[self.next_gap] = gap;
                    self.next_gap = (self.next_gap + 1) % self.gaps.len();
                }
                self.phase = Phase::Receiving {
                    last: now,
                    advanced: true,
                };
            }
            Phase::Idle => {
                self.phase = Phase::Receiving {
                    last: now,
                    advanced: true,
                };
            }
            Phase::Authenticating(_) => {}
        }
    }

    pub(super) fn complete(&mut self, now: Instant) {
        if matches!(self.phase, Phase::Receiving { .. }) {
            self.progress(now);
        }
        self.phase = Phase::Idle;
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Authenticating(until) => Some(until),
            Phase::Receiving { last, advanced } => {
                let allowance = if advanced { IDLE } else { INITIAL };
                Some(last + allowance.max(self.gaps.iter().copied().max().unwrap_or_default() * 4))
            }
            Phase::Idle => None,
        }
    }
}
