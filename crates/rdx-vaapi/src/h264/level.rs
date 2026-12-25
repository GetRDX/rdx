//! The level an encoded stream names in its SPS (A.3, Table A-1): the lowest whose frame size,
//! macroblock rate and bit rate limits the stream keeps, up to level 6.2, the level every RDX host
//! encodes within (docs/direct.md §8.1).

use super::Profile;

struct Limits {
    level_idc: u8,
    /// MaxMBPS, macroblocks a second.
    max_mbps: u64,
    /// MaxFS, macroblocks a frame.
    max_fs: u32,
    /// MaxBR in units of the profile's cpbBrVclFactor bits a second (A.3.1, Table A-1).
    max_br: u64,
}

const fn limits(level_idc: u8, max_mbps: u64, max_fs: u32, max_br: u64) -> Limits {
    Limits {
        level_idc,
        max_mbps,
        max_fs,
        max_br,
    }
}

/// Table A-1, without level 1b.
const LEVELS: [Limits; 19] = [
    limits(10, 1_485, 99, 64),
    limits(11, 3_000, 396, 192),
    limits(12, 6_000, 396, 384),
    limits(13, 11_880, 396, 768),
    limits(20, 11_880, 396, 2_000),
    limits(21, 19_800, 792, 4_000),
    limits(22, 20_250, 1_620, 4_000),
    limits(30, 40_500, 1_620, 10_000),
    limits(31, 108_000, 3_600, 14_000),
    limits(32, 216_000, 5_120, 20_000),
    limits(40, 245_760, 8_192, 20_000),
    limits(41, 245_760, 8_192, 50_000),
    limits(42, 522_240, 8_704, 50_000),
    limits(50, 589_824, 22_080, 135_000),
    limits(51, 983_040, 36_864, 240_000),
    limits(52, 2_073_600, 36_864, 240_000),
    limits(60, 4_177_920, 139_264, 240_000),
    limits(61, 8_355_840, 139_264, 480_000),
    limits(62, 16_711_680, 139_264, 800_000),
];

/// The most macroblocks a picture may have at any level.
pub(crate) const MAX_FRAME_MBS: u32 = 139_264;

/// level_idc for a picture of `width_mbs` x `height_mbs` macroblocks at `fps` frames and
/// `bitrate_bps` bits a second; None for a stream beyond level 6.2, which no SPS can name.
pub(crate) fn level_idc(
    width_mbs: u32,
    height_mbs: u32,
    fps: u32,
    bitrate_bps: u32,
    profile: Profile,
) -> Option<u8> {
    let frame_mbs = u64::from(width_mbs) * u64::from(height_mbs);
    let mbps = frame_mbs * u64::from(fps);
    // cpbBrVclFactor (Table A-2): 1250 for High, 1000 for Main and Baseline.
    let factor: u64 = if profile == Profile::High { 1250 } else { 1000 };
    // A side may be at most sqrt(8 * MaxFS) macroblocks (A.3.1 f, g).
    let longest_side = u64::from(width_mbs.max(height_mbs));
    LEVELS
        .iter()
        .find(|level| {
            frame_mbs <= u64::from(level.max_fs)
                && longest_side * longest_side <= 8 * u64::from(level.max_fs)
                && mbps <= level.max_mbps
                && u64::from(bitrate_bps) <= level.max_br * factor
        })
        .map(|level| level.level_idc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level_of(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        profile: Profile,
    ) -> Option<u8> {
        level_idc(
            width.div_ceil(16),
            height.div_ceil(16),
            fps,
            bitrate_bps,
            profile,
        )
    }

    #[test]
    fn the_level_is_the_lowest_whose_table_a1_limits_hold() {
        let cases = [
            // 3600 macroblocks at 30: exactly level 3.1's 108 000 a second.
            ((1280, 720, 30, 5_000_000, Profile::High), 31),
            // 8160 macroblocks: 30 fits level 4's 245 760 a second, 60 needs 4.2.
            ((1920, 1080, 30, 20_000_000, Profile::High), 40),
            ((1920, 1080, 60, 20_000_000, Profile::High), 42),
            // Level 4's 20 000 kbit/s is 25 Mbit/s for High (factor 1250) but 20 for Main.
            ((1920, 1080, 30, 24_000_000, Profile::High), 40),
            ((1920, 1080, 30, 24_000_000, Profile::Main), 41),
            ((3840, 2160, 60, 40_000_000, Profile::High), 52),
            ((3840, 2160, 120, 40_000_000, Profile::High), 60),
            // 256 macroblocks wide needs sqrt(8 * MaxFS) >= 256, so MaxFS >= 8192: level 4.
            ((4096, 64, 30, 2_000_000, Profile::Main), 40),
        ];
        for ((width, height, fps, bitrate, profile), expected) in cases {
            assert_eq!(
                level_of(width, height, fps, bitrate, profile),
                Some(expected),
                "{width}x{height}@{fps} {bitrate} {profile:?}"
            );
        }
    }

    #[test]
    fn a_stream_beyond_every_level_has_none() {
        assert_eq!(level_of(7680, 4320, 240, 100_000_000, Profile::High), None);
    }
}
