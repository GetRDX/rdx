//! The size a Linux host encodes a Direct session at (docs/direct.md §23.4): the rules a Mac
//! captures by and a Windows host encodes by, `rdx_capture_size_for_viewport` and
//! `rdx_capture_size_for_quality` with the 960-pixel floor and the H.264 level 6.2 limits at 60
//! frames a second, from the one copy in `native/capture_size_rules.h`.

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
    fn rdx_linux_capture_quality_plan(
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
        rdx_linux_capture_quality_plan(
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

    /// Some of the fits `desktop_capture_size_test.c` holds a Mac to, and the Windows host's
    /// test repeats: the one copy of the rules, compiled here, gives a Linux host the same
    /// answers through this glue, the composed box and the fit included.
    #[test]
    fn a_linux_host_fits_a_viewers_box_as_a_mac_does() {
        let retina = size(3456, 2234);
        let cases = [
            (retina, size(0, 0), 1000, size(3456, 2234)),
            (retina, size(1236, 800), 1000, size(1236, 798)),
            (retina, size(480, 300), 1000, size(960, 620)),
            (retina, size(2560, 1440), 500, size(1728, 1116)),
            (size(5120, 2880), size(16384, 16384), 1000, size(3840, 2160)),
        ];
        for (native, boxed, permille, captured) in cases {
            let plan = quality_plan(native, boxed, permille).unwrap();
            assert_eq!(
                plan.capture, captured,
                "{native:?} in {boxed:?} at {permille}"
            );
        }
        let plan = quality_plan(retina, size(2560, 1440), 500).unwrap();
        assert_eq!((plan.fit, plan.boxed), (size(2226, 1440), size(1728, 1117)));
        assert_eq!(quality_plan(retina, size(0, 800), 1000), None);
    }
}
