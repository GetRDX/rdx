//! Automatic's resolution tier: the share of the screen's size a session sends, from the rate its
//! pace asks for. A tier is left downward as soon as the rate falls below its bound and taken
//! back only once the rate is well above it, so a rate that moves about a bound does not change
//! the size, and with it the encoder's session and a key frame, on every move.

use rdx_input::quality::Settings;

/// The rates below which Automatic sends a smaller picture, least first.
/// The top bound sits cleanly below `START_RATE` (8 Mbit/s) so a single 25% cut (8 -> 6 Mbit/s)
/// stays at full resolution instead of immediately recreating the encoder session with a key frame.
const BOUNDS: [u32; 3] = [2_000_000, 4_000_000, 5_500_000];
/// The scale, in thousandths, of each tier below the full size, before the priority's bias.
const SCALES: [u16; 3] = [400, 550, 700];
const FULL: u16 = 1000;
/// How much larger a tier below full is for each step of the guest's priority, in thousandths.
const PRIORITY_BIAS: u16 = 50;
/// A tier is taken back only once the rate is this share (numerator, denominator) of its bound.
const RISE: (u64, u64) = (5, 4);

/// The rate from which Automatic sends the full size: the top bound, passed by [`RISE`].
pub(super) fn full_size_rate() -> u32 {
    let top = u64::from(BOUNDS[BOUNDS.len() - 1]);
    u32::try_from((top * RISE.0).div_ceil(RISE.1)).unwrap_or(u32::MAX)
}

/// Which of [`SCALES`] a session sends at; [`BOUNDS`]' length is the full size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Tier(usize);

impl Tier {
    /// The tier of a rate with no history: below every bound the rate is under.
    pub(super) fn of(bits_per_second: u32) -> Self {
        Self(
            BOUNDS
                .iter()
                .filter(|bound| bits_per_second >= **bound)
                .count(),
        )
    }

    /// The tier of a rate with no history, normalized to `start_bps` when a smaller fitted
    /// viewport starts below desktop [`BOUNDS`].
    pub(super) fn of_budget(bits_per_second: u32, start_bps: u32) -> Self {
        let top = BOUNDS[BOUNDS.len() - 1];
        let effective_bps = if start_bps > 0 && start_bps < top {
            let scaled = u64::from(bits_per_second) * u64::from(top) / u64::from(start_bps);
            u32::try_from(scaled).unwrap_or(u32::MAX)
        } else {
            bits_per_second
        };
        Self::of(effective_bps)
    }

    /// The tier once the rate is `bits_per_second`, normalized to the viewport's `start_bps` and
    /// `ceiling` when either sits below desktop [`BOUNDS`] / [`full_size_rate`].
    pub(super) fn step_with_budget(
        self,
        bits_per_second: u32,
        ceiling: Option<u32>,
        start_bps: u32,
    ) -> Self {
        let top = BOUNDS[BOUNDS.len() - 1];
        let full = full_size_rate();
        let mut base = u64::from(top);
        if start_bps > 0 && start_bps < top {
            base = base.min(u64::from(start_bps));
        }
        if let Some(c) = ceiling.filter(|&c| c > 0 && c < full) {
            let ceiling_base = u64::from(c) * u64::from(top) / u64::from(full);
            base = base.min(ceiling_base.max(1));
        }
        let effective_bps = if base < u64::from(top) {
            let scaled = u64::from(bits_per_second) * u64::from(top) / base;
            u32::try_from(scaled).unwrap_or(u32::MAX)
        } else {
            bits_per_second
        };
        self.step(effective_bps)
    }

    /// The tier once the rate is `bits_per_second`: down at once to the rate's own tier when the
    /// rate is below this tier's bound, up only as far as every bound passed is passed by
    /// [`RISE`].
    pub(super) fn step(self, bits_per_second: u32) -> Self {
        let own = Self::of(bits_per_second);
        if own.0 < self.0 {
            return own;
        }
        let rate = u64::from(bits_per_second);
        let risen = BOUNDS
            .iter()
            .filter(|bound| rate * RISE.1 >= u64::from(**bound) * RISE.0)
            .count();
        Self(self.0.max(risen))
    }
}

/// How much larger a tier below full is for the guest's priority, in thousandths.
fn bias(settings: Settings) -> u16 {
    u16::from(settings.priority) * PRIORITY_BIAS
}

/// The scale a picture is sent at: in Manual the guest's own, in Automatic its tier's, never
/// above what the guest asked for.
pub(super) fn effective_scale(settings: Settings, tier: Tier) -> u16 {
    if settings.manual {
        return settings.scale_permille;
    }
    let path = SCALES
        .get(tier.0)
        .map_or(FULL, |scale| scale + bias(settings));
    settings.scale_permille.min(path.min(FULL))
}

/// The least scale Automatic sends at for the guest's priority: its smallest tier's.
pub(super) fn least_scale(settings: Settings) -> u16 {
    SCALES[0] + bias(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EIGHTY: u16 = 800;
    const SIXTY_FIVE: u16 = 650;

    /// The scale a session sends at as its rate walks, from the tier the first rate gives.
    fn walk(rates_mbps: &[f64]) -> Vec<u16> {
        let settings = Settings::guest_default();
        let mut tier = None::<Tier>;
        rates_mbps
            .iter()
            .map(|mbps| {
                let bits = (mbps * 1_000_000.0) as u32;
                let next = tier.map_or(Tier::of(bits), |tier| tier.step(bits));
                tier = Some(next);
                effective_scale(settings, next)
            })
            .collect()
    }

    /// A rate that falls below a bound takes the smaller picture at once, and the full picture
    /// comes back only once the rate is five quarters of the bound: a single 25% cut from the
    /// 8 Mbit/s start (to 6 Mbit/s) stays at full size, and a rate moving about the 5.5 Mbit/s
    /// top bound keeps one size.
    #[test]
    fn the_tier_falls_at_its_bound_and_rises_only_well_above_it() {
        assert_eq!(
            walk(&[8.0, 6.0, 4.5, 5.0, 5.6, 6.5, 7.0, 5.6, 4.5]),
            [FULL, FULL, EIGHTY, EIGHTY, EIGHTY, EIGHTY, FULL, FULL, EIGHTY]
        );
    }

    /// A fall across two bounds lands two tiers down at once, and climbing back takes each upper
    /// bound in turn.
    #[test]
    fn a_fall_across_two_bounds_lands_two_tiers_down_and_climbs_back_by_each() {
        assert_eq!(
            walk(&[8.0, 3.0, 4.5, 5.5, 6.5, 7.0]),
            [FULL, SIXTY_FIVE, SIXTY_FIVE, EIGHTY, EIGHTY, FULL]
        );
    }
}
