use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvailabilityTiming {
    pub generation: u64,
    pub available_age_ms: Option<u64>,
    pub uncertainty_ms: u64,
    pub valid: bool,
}
impl AvailabilityTiming {
    pub fn definitely_after(&self, watch: Instant, requested: Instant, received: Instant) -> bool {
        let Some(age) = self.available_age_ms else {
            return false;
        };
        if !self.valid
            || self.generation == 0
            || received < requested
            || received.duration_since(requested) > Duration::from_secs(5)
            || self.uncertainty_ms > 60_000
            || age > 2_592_000_000
        {
            return false;
        }
        requested
            .checked_sub(Duration::from_millis(
                age.saturating_add(self.uncertainty_ms),
            ))
            .is_some_and(|transition| transition > watch)
    }
}

pub struct AvailabilityClock {
    generation: u64,
    available_since: Option<Instant>,
    previous: Instant,
    wall: SystemTime,
    valid: bool,
}
impl Default for AvailabilityClock {
    fn default() -> Self {
        Self {
            generation: 1,
            available_since: None,
            previous: Instant::now(),
            wall: SystemTime::now(),
            valid: true,
        }
    }
}
impl AvailabilityClock {
    pub fn sample(&mut self, available: bool) -> AvailabilityTiming {
        let now = Instant::now();
        let wall = SystemTime::now();
        let steady = now.saturating_duration_since(self.previous);
        if !wall
            .duration_since(self.wall)
            .is_ok_and(|elapsed| elapsed.abs_diff(steady) <= Duration::from_millis(250))
        {
            self.valid = false;
        }
        self.previous = now;
        self.wall = wall;
        if available != self.available_since.is_some() {
            self.generation = self.generation.saturating_add(1);
            self.available_since = available.then_some(now);
            self.valid = true;
        }
        let age = self.available_since.map(|since| {
            now.saturating_duration_since(since)
                .as_millis()
                .min(u64::MAX as u128) as u64
        });
        AvailabilityTiming {
            generation: self.generation,
            available_age_ms: age,
            uncertainty_ms: 250 + age.unwrap_or(0) / 10_000,
            valid: self.valid && self.generation != u64::MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delayed_old_and_ambiguous_transitions_never_pass_baseline() {
        let watch = Instant::now();
        let request = watch + Duration::from_secs(10);
        let mut timing = AvailabilityTiming {
            generation: 2,
            available_age_ms: Some(11_000),
            uncertainty_ms: 250,
            valid: true,
        };
        assert!(!timing.definitely_after(watch, request, request + Duration::from_millis(20)));
        timing.available_age_ms = Some(9_900);
        assert!(!timing.definitely_after(watch, request, request));
        timing.available_age_ms = Some(1_000);
        assert!(timing.definitely_after(watch, request, request));
        timing.valid = false;
        assert!(!timing.definitely_after(watch, request, request));
    }
}
