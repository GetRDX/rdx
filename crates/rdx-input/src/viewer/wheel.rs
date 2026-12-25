use super::MAX_WHEEL_STEP;

/// The units of a precise scroll delta reported by the shell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WheelUnit {
    Pixel,
    Line,
    Page,
}

/// Accumulates precise scroll deltas without dropping fractional pixels.
#[derive(Default)]
pub struct WheelAccumulator {
    horizontal: f64,
    vertical: f64,
}

impl WheelAccumulator {
    /// Converts lines to 16 pixels and pages to `page_height` pixels, retaining
    /// fractions. Each axis is capped per event; excess above the cap is discarded.
    /// Nonfinite input leaves both remainders untouched.
    pub fn accumulate(
        &mut self,
        horizontal: f64,
        vertical: f64,
        unit: WheelUnit,
        page_height: f64,
    ) -> Option<(i16, i16)> {
        if ![horizontal, vertical, page_height]
            .iter()
            .all(|value| value.is_finite())
        {
            return None;
        }
        let scale = match unit {
            WheelUnit::Pixel => 1.0,
            WheelUnit::Line => 16.0,
            WheelUnit::Page => page_height,
        };
        let limit = f64::from(MAX_WHEEL_STEP);
        let x = (horizontal * scale + self.horizontal).clamp(-limit, limit);
        let y = (vertical * scale + self.vertical).clamp(-limit, limit);
        let whole_x = x.trunc() as i16;
        let whole_y = y.trunc() as i16;
        self.horizontal = x - f64::from(whole_x);
        self.vertical = y - f64::from(whole_y);
        (whole_x != 0 || whole_y != 0).then_some((whole_x, whole_y))
    }

    pub fn clear(&mut self) {
        self.horizontal = 0.0;
        self.vertical = 0.0;
    }
}
