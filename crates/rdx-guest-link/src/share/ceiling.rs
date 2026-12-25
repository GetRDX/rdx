//! Automatic's ceiling: the most the pace's rate rises to in Automatic quality, from the picture
//! the guest asked for and the frame rate it asked for. Without it the rate climbs on busy
//! content, whose encoder spends whatever it is given, to the pace's most on a fast path (95 to
//! 107 Mbit/s measured on the real relay, about 300 MB in a 44 s session), and the relay is
//! metered. Manual is the person's own choice and has none.
//!
//! The reference is 24 Mbit/s for a 1554x1004 picture at 60 frames a second: the least rate at
//! which the scrolling-text workload (`direct_encoder_probe scroll`, the busiest content there
//! is) keeps a mean luma PSNR of 40 dB in H.264, the less efficient of the two codecs a guest
//! gets (H.264 38.89 dB at 20 Mbit/s and 40.24 dB at 25; HEVC 39.70 and 40.98). The encoder spends
//! every bit up to about 73 Mbit/s and gains about 3.5 dB per doubling, with no knee, so a
//! ceiling is a choice of quality and this is the one chosen.
//!
//! It grows with the pixel rate (pixels a frame times frames a second) to the power 2/3: equal
//! quality of the same screen was measured to need a rate of about pixels^0.62 to 0.73 (1036x670,
//! 1554x1004, 2304x1488) and about fps^0.5 to 0.6 (60 against 120 frames a second).

use rdx_input::quality::Settings;

use super::{
    pace::{asked_fps, bits_per_frame_for_pixels, BITS_PER_FRAME, LEAST_RATE, MOST_RATE},
    tier::full_size_rate,
    video_size,
};

/// The measured rate for the reference picture at the reference frame rate.
const REFERENCE_RATE: f64 = 24_000_000.0;
pub(super) const REFERENCE_PIXELS: f64 = 1554.0 * 1004.0;
const REFERENCE_FPS: f64 = 60.0;
/// The power of the pixel rate the ceiling grows with.
const GROWTH: f64 = 2.0 / 3.0;
/// Automatic's rate ceiling on non-fitted full desktop views never falls below 10 Mbit/s
/// (`docs/guest-latency.md`), keeping it above `START_RATE` (8 Mbit/s) even after lowering
/// Automatic's top tier bound.
const LEAST_CEILING: u32 = 10_000_000;

/// Automatic's ceiling on the rate, in bits a second, for a screen of `native` size; `None` in
/// Manual. When `fitted_viewport` is true (or `settings.scale_permille < 1000`), small phone and
/// window viewports are not forced up to the 10 Mbit/s desktop floor and instead scale with pixel
/// area down to `fps * bits_per_frame_for_pixels(pixels)` (floored at [`LEAST_RATE`]).
pub(super) fn of(settings: Settings, native: (u16, u16), fitted_viewport: bool) -> Option<u32> {
    if settings.manual {
        return None;
    }
    let fps = asked_fps(settings);
    let (width, height) = video_size(native, settings.scale_permille).unwrap_or(native);
    let pixels = u64::from(width) * u64::from(height);
    let pixel_rate = pixels as f64 * f64::from(fps);
    let grown = REFERENCE_RATE * (pixel_rate / (REFERENCE_PIXELS * REFERENCE_FPS)).powf(GROWTH);
    let floor = if fitted_viewport || settings.scale_permille < 1000 {
        fps.saturating_mul(bits_per_frame_for_pixels(pixels))
            .max(LEAST_RATE)
    } else {
        full_size_rate()
            .max(fps.saturating_mul(BITS_PER_FRAME))
            .max(LEAST_CEILING)
    };
    Some((grown.round() as u32).max(floor).min(MOST_RATE))
}

#[cfg(test)]
mod tests {
    use super::super::{
        pace::{bits_per_frame_for_pixels, MOST_RATE},
        tier::{effective_scale, Tier},
    };
    use super::*;

    const REFERENCE: (u16, u16) = (1554, 1004);
    const FULL_HD: (u16, u16) = (1920, 1080);
    const FOUR_K: (u16, u16) = (3840, 2160);

    fn automatic(max_fps: u8) -> Settings {
        Settings {
            manual: false,
            max_fps,
            ..Settings::default()
        }
    }

    fn ceiling(max_fps: u8, native: (u16, u16)) -> u32 {
        of(automatic(max_fps), native, false).expect("Automatic has a ceiling")
    }

    fn viewport_ceiling(max_fps: u8, native: (u16, u16)) -> u32 {
        of(automatic(max_fps), native, true).expect("Automatic has a ceiling")
    }

    /// The measured reference, a 1554x1004 picture at 60 frames a second, gets 24 Mbit/s.
    #[test]
    fn the_reference_picture_at_sixty_frames_gets_the_measured_rate() {
        let rate = ceiling(60, REFERENCE);
        assert!(
            rate.abs_diff(24_000_000) <= 1_000,
            "{rate} bit/s for the reference picture"
        );
    }

    /// More pixels, or more frames a second, get more rate but less than in proportion, since the
    /// same quality needs less than a doubling of the rate for a doubling of either.
    #[test]
    fn more_pixels_or_frames_get_more_rate_but_less_than_in_proportion() {
        let base = u64::from(ceiling(60, FULL_HD));
        let double_pixels = u64::from(ceiling(60, (FULL_HD.0, FULL_HD.1 * 2)));
        let double_frames = u64::from(ceiling(120, FULL_HD));
        for (name, more) in [("pixels", double_pixels), ("frames", double_frames)] {
            assert!(more > base, "double the {name}: {more} against {base}");
            assert!(more < 2 * base, "double the {name}: {more} against {base}");
        }
    }

    /// A small viewport-fitted picture keeps its requested frame rate and full-size tier relative
    /// to its own ceiling, without being forced up to a 10 Mbit/s desktop floor.
    #[test]
    fn a_tiny_picture_keeps_its_frame_rate_and_the_full_size_tier() {
        let tiny = (64, 64);
        let bpf = bits_per_frame_for_pixels(64 * 64);
        for fps in [30u8, 60, 240] {
            let rate = viewport_ceiling(fps, tiny);
            assert!(
                rate / bpf >= u32::from(fps),
                "{fps} frames a second at {rate} bit/s"
            );
            let tier = Tier::of(0).step_with_budget(rate, Some(rate), rate);
            assert_eq!(effective_scale(automatic(fps), tier), 1000, "{fps} fps");
        }
        // A phone viewport (e.g. 640x360 at 30 or 60 fps) is no longer floored at 10 Mbit/s.
        let phone = (640, 360);
        assert!(
            viewport_ceiling(30, phone) < 5_000_000,
            "30 fps phone ceiling {}",
            viewport_ceiling(30, phone)
        );
        assert!(
            viewport_ceiling(60, phone) < 8_000_000,
            "60 fps phone ceiling {}",
            viewport_ceiling(60, phone)
        );
    }

    /// A guest that names no limit counts as the 60 frames a second its encoder is given at most.
    #[test]
    fn no_frame_rate_limit_counts_as_sixty() {
        assert_eq!(ceiling(0, FOUR_K), ceiling(60, FOUR_K));
    }

    /// The picture is the one the guest asked for: a smaller scale of the same screen gets less.
    #[test]
    fn a_smaller_scale_gets_a_smaller_ceiling() {
        let half = Settings {
            scale_permille: 500,
            ..automatic(60)
        };
        assert!(of(half, FOUR_K, false).unwrap() < ceiling(60, FOUR_K));
    }

    /// Manual is the person's choice and has no ceiling.
    #[test]
    fn manual_has_no_ceiling() {
        let manual = Settings {
            manual: true,
            ..automatic(60)
        };
        assert_eq!(of(manual, FOUR_K, false), None);
        assert_eq!(of(manual, FOUR_K, true), None);
    }

    /// However large the picture and frame rate, the ceiling is no more than the pace's most.
    #[test]
    fn the_ceiling_is_never_above_the_most_the_pace_asks() {
        assert_eq!(ceiling(240, (4096, 4096)), MOST_RATE);
    }
}
