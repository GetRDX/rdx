//! The size a Windows host encodes at (the Windows Direct host design, §4.4, §4.5): the rules a
//! Mac captures by, `rdx_capture_size_for_viewport` and `rdx_capture_size_for_quality` with the
//! 960-pixel floor and the H.264 level 6.2 limits at 60 frames a second, from the one copy in
//! `crates/rdx-host/native/capture_size_rules.h`.

/// A size in pixels; 0 x 0 as a box means the display's native size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// What a session encodes for the viewer's box under the quality scale: the box the scale
/// composes (0 x 0 for native), the display fitted into the viewer's box alone, and what is
/// encoded.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct QualityPlan {
    pub boxed: Size,
    pub fit: Size,
    pub capture: Size,
}

unsafe extern "C" {
    fn rdx_win_capture_quality_plan(
        native_width: u32,
        native_height: u32,
        box_width: u32,
        box_height: u32,
        long_edge_permille: u32,
        plan: *mut QualityPlan,
    ) -> i32;
}

/// The plan for a display of `native` pixels, the viewer's box `boxed` (0 x 0 for native) and
/// the quality scale's long edge in permille of native (1000 for none). None when the rules
/// refuse it: a display under 2 pixels, a box with one zero edge, or a scale outside 1..=1000.
pub fn quality_plan(native: Size, boxed: Size, long_edge_permille: u16) -> Option<QualityPlan> {
    let mut plan = QualityPlan::default();
    // SAFETY: `plan` is a valid out pointer for the call, which keeps no reference to it.
    let status = unsafe {
        rdx_win_capture_quality_plan(
            native.width,
            native.height,
            boxed.width,
            boxed.height,
            long_edge_permille.into(),
            &mut plan,
        )
    };
    (status == 1).then_some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    /// The fits `desktop_capture_size_test.c` holds a Mac to, which a Windows host must give
    /// alike: one copy of the rules, compiled here, gives the same answers.
    #[test]
    fn a_windows_host_fits_a_viewers_box_as_a_mac_does() {
        let retina = size(3456, 2234);
        let cases = [
            (retina, size(0, 0), 1000, size(3456, 2234)),
            (retina, size(1236, 800), 1000, size(1236, 798)),
            (retina, size(1920, 1080), 1000, size(1670, 1080)),
            (retina, size(2560, 1440), 1000, size(2226, 1440)),
            (retina, size(16384, 16384), 1000, size(3456, 2234)),
            (size(5120, 2880), size(16384, 16384), 1000, size(3840, 2160)),
            (retina, size(480, 300), 1000, size(960, 620)),
            (size(800, 600), size(100, 100), 1000, size(800, 600)),
            (retina, size(0, 0), 500, size(1728, 1116)),
            (retina, size(2560, 1440), 500, size(1728, 1116)),
            (retina, size(1920, 1080), 500, size(1670, 1080)),
        ];
        for (native, boxed, permille, captured) in cases {
            let plan = quality_plan(native, boxed, permille).unwrap();
            assert_eq!(
                plan.capture, captured,
                "{native:?} in {boxed:?} at {permille}"
            );
        }
    }

    /// The fit reported to the viewer is the display in its own box, whatever the scale: the
    /// quality controls report it beside what is encoded.
    #[test]
    fn the_fit_is_the_viewers_box_alone_and_the_box_is_what_the_scale_composes() {
        let plan = quality_plan(size(3456, 2234), size(2560, 1440), 500).unwrap();
        assert_eq!(plan.fit, size(2226, 1440));
        assert_eq!(plan.boxed, size(1728, 1117));
        let native = quality_plan(size(2560, 1440), size(0, 0), 1000).unwrap();
        assert_eq!(native.boxed, size(0, 0));
        assert_eq!(native.capture, size(2560, 1440));
    }

    /// A display above the creation bound is fitted within it and the level limits at 60 frames
    /// a second, even at its native size: an encoder given 0 x 0 would encode the texture's size
    /// with no clamp.
    #[test]
    fn a_native_size_above_the_bound_is_fitted_within_it() {
        let plan = quality_plan(size(7680, 4320), size(0, 0), 1000).unwrap();
        let blocks = plan.capture.width.div_ceil(16) * plan.capture.height.div_ceil(16);
        assert!(
            blocks <= 139_264 && u64::from(blocks) * 60 <= 16_711_680,
            "{plan:?}"
        );
        assert!(plan.capture.width <= 3840 && plan.capture.height <= 3840);
    }

    #[test]
    fn what_the_rules_refuse_has_no_plan() {
        assert_eq!(quality_plan(size(1, 2234), size(0, 0), 1000), None);
        assert_eq!(quality_plan(size(3456, 2234), size(0, 800), 1000), None);
        assert_eq!(quality_plan(size(3456, 2234), size(0, 0), 0), None);
        assert_eq!(quality_plan(size(3456, 2234), size(0, 0), 1001), None);
    }
}
