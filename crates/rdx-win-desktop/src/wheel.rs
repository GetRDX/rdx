//! The wire's wheel in Windows's terms.

/// `WHEEL_DELTA`: what Windows counts for one notch.
const NOTCH: i32 = 120;
/// What a viewer sends for one notch, in the wire's pixels (the Windows app's `wheel_pixels`
/// is the inverse).
const PIXELS_PER_NOTCH: i32 = 100;

/// The wire's wheel steps for `SendInput`, one per session. The wire's are pixels, positive
/// right and down (`rdx-host/native/desktop_input.h`); Windows's are 120ths of a notch, its
/// wheel positive up and its tilt positive right. What a step leaves below one unit counts
/// toward the next, so a slow scroll loses nothing.
#[derive(Default)]
pub(crate) struct Wheel {
    /// Horizontal, then vertical, in hundredths of a Windows unit.
    left_over: [i32; 2],
}

impl Wheel {
    /// The wire's horizontal and vertical pixels as Windows wheel units.
    pub(crate) fn units(&mut self, horizontal: i16, vertical: i16) -> (i16, i16) {
        (
            self.step(0, i32::from(horizontal)),
            self.step(1, -i32::from(vertical)),
        )
    }

    fn step(&mut self, axis: usize, pixels: i32) -> i16 {
        let total = self.left_over[axis] + pixels * NOTCH;
        self.left_over[axis] = total % PIXELS_PER_NOTCH;
        // The wire bounds a step to 4096 pixels, under 4916 units.
        (total / PIXELS_PER_NOTCH).clamp(i16::MIN.into(), i16::MAX.into()) as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #245: the wire's wheel is pixels, positive right and down
    /// (`rdx-host/native/desktop_input.h`); Windows's is 120 units a notch, its wheel positive
    /// up and its tilt positive right; a viewer sends 100 pixels for a notch. Sent as they came,
    /// 600 pixels down scrolled a Windows host 15 lines up.
    #[test]
    fn the_wire_s_pixels_scroll_windows_the_same_way_and_as_far() {
        let mut wheel = Wheel::default();
        assert_eq!(wheel.units(0, 100), (0, -120), "one notch down");
        assert_eq!(wheel.units(0, -600), (0, 720), "six notches up");
        assert_eq!(wheel.units(100, 0), (120, 0), "one notch right");
        assert_eq!(
            wheel.units(-4096, 4096),
            (-4915, -4915),
            "the wire's bounds"
        );
    }

    /// A trackpad's slow scroll comes as a few pixels at a time; what a step leaves over
    /// counts toward the next, so none of the distance is lost.
    #[test]
    fn slow_scrolling_adds_up_to_the_whole_distance() {
        let mut wheel = Wheel::default();
        let vertical: i32 = (0..5).map(|_| i32::from(wheel.units(0, 1).1)).sum();
        assert_eq!(vertical, -6, "five pixels down are six units");
        let horizontal: i32 = (0..5).map(|_| i32::from(wheel.units(-1, 0).0)).sum();
        assert_eq!(horizontal, -6, "five pixels left are six units");
    }
}
