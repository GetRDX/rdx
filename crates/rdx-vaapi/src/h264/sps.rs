//! Sequence parameter sets (7.3.2.1.1, E.1.1): read from a stream for the decoder, and written
//! for the encoder.

use super::{nal_header, Profile};
use crate::annexb::NAL_SPS;
use crate::bits::{BitReader, BitWriter};
use crate::error::StreamError;
use crate::h264::level::MAX_FRAME_MBS;
use crate::nv12::Colour;

/// log2 of MaxFrameNum and of MaxPicOrderCntLsb in the encoder's SPS: frame_num and the picture
/// order count wrap at 256, which no reference a stream of one reference frame keeps reaches.
pub(crate) const ENCODER_LOG2_MAX_FRAME_NUM: u8 = 8;
pub(crate) const ENCODER_LOG2_MAX_POC_LSB: u8 = 8;

/// What the decoder needs of an SPS. Anything this crate does not decode is refused while it is
/// read, so an `Sps` is always one the decoder takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sps {
    pub id: u8,
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub log2_max_frame_num: u8,
    /// 0 or 2; type 1 is refused.
    pub poc_type: u8,
    pub log2_max_poc_lsb: u8,
    pub max_num_ref_frames: u8,
    pub gaps_allowed: bool,
    pub width_mbs: u32,
    pub height_mbs: u32,
    pub direct_8x8_inference: bool,
    /// Frame cropping in pixels: left, right, top, bottom.
    pub crop: [u32; 4],
    pub colour: Colour,
}

impl Sps {
    /// Reads an SPS NAL unit, header byte first, as it travels.
    pub(crate) fn parse(unit: &[u8]) -> Result<Sps, StreamError> {
        let mut bits = BitReader::new(unit);
        bits.bits(8)?;
        let profile_idc = bits.bits(8)? as u8;
        let constraint_flags = bits.bits(8)? as u8;
        let level_idc = bits.bits(8)? as u8;
        let id = bits.ue_max(31)? as u8;
        let profile = Profile::of_stream(profile_idc).ok_or(StreamError::Unsupported(
            "an H.264 profile other than Constrained Baseline, Main or High",
        ))?;
        if profile == Profile::High {
            read_high_profile_fields(&mut bits)?;
        }
        let log2_max_frame_num = bits.ue_max(12)? as u8 + 4;
        let poc_type = bits.ue_max(2)? as u8;
        let log2_max_poc_lsb = match poc_type {
            0 => bits.ue_max(12)? as u8 + 4,
            1 => return Err(StreamError::Unsupported("picture order count type 1")),
            _ => 0,
        };
        let max_num_ref_frames = bits.ue_max(16)? as u8;
        let gaps_allowed = bits.flag()?;
        let width_mbs = bits.ue_max(MAX_FRAME_MBS)? + 1;
        let height_mbs = bits.ue_max(MAX_FRAME_MBS)? + 1;
        if !bits.flag()? {
            return Err(StreamError::Unsupported("interlaced pictures"));
        }
        // A side may be sqrt(8 * MaxFS) macroblocks at most (A.3.1): 1055 at level 6.2, which also
        // keeps the sizes VA-API takes in 16 bits exact.
        let longest_side = u64::from(width_mbs.max(height_mbs));
        if u64::from(width_mbs) * u64::from(height_mbs) > u64::from(MAX_FRAME_MBS)
            || longest_side * longest_side > 8 * u64::from(MAX_FRAME_MBS)
        {
            return Err(StreamError::Unsupported(
                "pictures larger than H.264 level 6.2 allows",
            ));
        }
        let direct_8x8_inference = bits.flag()?;
        let crop = read_crop(&mut bits, width_mbs, height_mbs)?;
        let colour = if bits.flag()? {
            read_vui_colour(&mut bits)?
        } else {
            Colour::UNTAGGED
        };
        Ok(Sps {
            id,
            profile_idc,
            constraint_flags,
            level_idc,
            log2_max_frame_num,
            poc_type,
            log2_max_poc_lsb,
            max_num_ref_frames,
            gaps_allowed,
            width_mbs,
            height_mbs,
            direct_8x8_inference,
            crop,
            colour,
        })
    }

    /// The picture's size once cropped.
    pub(crate) fn display_size(&self) -> (u32, u32) {
        let [left, right, top, bottom] = self.crop;
        (
            self.width_mbs * 16 - left - right,
            self.height_mbs * 16 - top - bottom,
        )
    }
}

/// The fields High profile adds (7.3.2.1.1), of which only 4:2:0 at 8 bits without scaling
/// matrices is decoded.
fn read_high_profile_fields(bits: &mut BitReader<'_>) -> Result<(), StreamError> {
    if bits.ue_max(3)? != 1 {
        return Err(StreamError::Unsupported("chroma other than 4:2:0"));
    }
    let luma_depth = bits.ue_max(6)?;
    let chroma_depth = bits.ue_max(6)?;
    if luma_depth != 0 || chroma_depth != 0 {
        return Err(StreamError::Unsupported("more than 8 bits a sample"));
    }
    bits.flag()?; // qpprime_y_zero_transform_bypass_flag
    if bits.flag()? {
        return Err(StreamError::Unsupported("scaling matrices"));
    }
    Ok(())
}

/// frame_cropping in pixels, left, right, top, bottom: two pixels a unit both ways for 4:2:0
/// frames (Table 6-1, 7.4.2.1.1).
fn read_crop(
    bits: &mut BitReader<'_>,
    width_mbs: u32,
    height_mbs: u32,
) -> Result<[u32; 4], StreamError> {
    if !bits.flag()? {
        return Ok([0; 4]);
    }
    let mut crop = [0; 4];
    for offset in &mut crop {
        *offset = bits.ue_max(MAX_FRAME_MBS * 8)? * 2;
    }
    let [left, right, top, bottom] = crop;
    if left + right >= width_mbs * 16 || top + bottom >= height_mbs * 16 {
        return Err(StreamError::NeedsKeyFrame(
            "an SPS crops away its whole picture",
        ));
    }
    Ok(crop)
}

/// The VUI up to its colour description (E.1.1); what follows is not needed.
fn read_vui_colour(bits: &mut BitReader<'_>) -> Result<Colour, StreamError> {
    const EXTENDED_SAR: u32 = 255;
    if bits.flag()? && bits.bits(8)? == EXTENDED_SAR {
        bits.bits(16)?;
        bits.bits(16)?;
    }
    if bits.flag()? {
        bits.flag()?; // overscan_appropriate_flag
    }
    let mut colour = Colour::UNTAGGED;
    if bits.flag()? {
        bits.bits(3)?; // video_format
        colour.full_range = bits.flag()?;
        if bits.flag()? {
            colour.primaries = bits.bits(8)? as u8;
            colour.transfer = bits.bits(8)? as u8;
            colour.matrix = bits.bits(8)? as u8;
        }
    }
    Ok(colour)
}

/// The sequence an encoder session codes: its profile, level, picture size, and DPB reference
/// capacity. The size is even, as 4:2:0 cropping can only say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EncoderSequence {
    pub profile: Profile,
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    pub max_num_ref_frames: u8,
}

impl EncoderSequence {
    pub(crate) fn width_mbs(&self) -> u32 {
        self.width.div_ceil(16)
    }

    pub(crate) fn height_mbs(&self) -> u32 {
        self.height.div_ceil(16)
    }

    /// frame_crop_right_offset and frame_crop_bottom_offset, in 4:2:0's units of two pixels.
    pub(crate) fn crop_right_bottom(&self) -> (u32, u32) {
        (
            (self.width_mbs() * 16 - self.width) / 2,
            (self.height_mbs() * 16 - self.height) / 2,
        )
    }
}

/// The encoder's SPS NAL unit, header byte first, unescaped: one reference frame, frame_num and
/// picture order count type 0 wrapping at 256, BT.709 primaries and matrix with the sRGB
/// transfer function in video range (the colour description macOS hosts send, docs/direct.md
/// §8.1), and a bitstream restriction saying no picture is reordered, so a decoder shows each
/// as soon as it is decoded.
pub(crate) fn write(sequence: &EncoderSequence) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.bits(u32::from(nal_header(3, NAL_SPS)), 8);
    bits.bits(u32::from(sequence.profile.idc()), 8);
    bits.bits(u32::from(sequence.profile.constraint_flags()), 8);
    bits.bits(u32::from(sequence.level_idc), 8);
    bits.ue(0); // seq_parameter_set_id
    if sequence.profile == Profile::High {
        bits.ue(1); // chroma_format_idc 4:2:0
        bits.ue(0); // bit_depth_luma_minus8
        bits.ue(0); // bit_depth_chroma_minus8
        bits.flag(false); // qpprime_y_zero_transform_bypass_flag
        bits.flag(false); // seq_scaling_matrix_present_flag
    }
    bits.ue(u32::from(ENCODER_LOG2_MAX_FRAME_NUM - 4));
    bits.ue(0); // pic_order_cnt_type
    bits.ue(u32::from(ENCODER_LOG2_MAX_POC_LSB - 4));
    let max_refs = sequence.max_num_ref_frames.max(1);
    bits.ue(u32::from(max_refs)); // max_num_ref_frames
    bits.flag(false); // gaps_in_frame_num_value_allowed_flag
    bits.ue(sequence.width_mbs() - 1);
    bits.ue(sequence.height_mbs() - 1);
    bits.flag(true); // frame_mbs_only_flag
    bits.flag(true); // direct_8x8_inference_flag
    let (right, bottom) = sequence.crop_right_bottom();
    let is_cropped = right > 0 || bottom > 0;
    bits.flag(is_cropped);
    if is_cropped {
        bits.ue(0);
        bits.ue(right);
        bits.ue(0);
        bits.ue(bottom);
    }
    bits.flag(true); // vui_parameters_present_flag
    write_vui(&mut bits, max_refs);
    bits.trailing();
    bits.into_bytes()
}

/// The VUI (E.1.1): colour description and bitstream restriction only.
fn write_vui(bits: &mut BitWriter, max_dec_frame_buffering: u8) {
    /// video_format 5: unspecified (Table E-2).
    const UNSPECIFIED_FORMAT: u32 = 5;
    /// Table E-3, E-4, E-5: BT.709 primaries, IEC 61966-2-1 (sRGB) transfer, BT.709 matrix.
    const BT709: u32 = 1;
    const SRGB: u32 = 13;
    bits.flag(false); // aspect_ratio_info_present_flag
    bits.flag(false); // overscan_info_present_flag
    bits.flag(true); // video_signal_type_present_flag
    bits.bits(UNSPECIFIED_FORMAT, 3);
    bits.flag(false); // video_full_range_flag
    bits.flag(true); // colour_description_present_flag
    bits.bits(BT709, 8);
    bits.bits(SRGB, 8);
    bits.bits(BT709, 8);
    bits.flag(false); // chroma_loc_info_present_flag
    bits.flag(false); // timing_info_present_flag
    bits.flag(false); // nal_hrd_parameters_present_flag
    bits.flag(false); // vcl_hrd_parameters_present_flag
    bits.flag(false); // pic_struct_present_flag
    bits.flag(true); // bitstream_restriction_flag
    bits.flag(true); // motion_vectors_over_pic_boundaries_flag
    bits.ue(0); // max_bytes_per_pic_denom
    bits.ue(0); // max_bits_per_mb_denom
    bits.ue(15); // log2_max_mv_length_horizontal: no restriction
    bits.ue(15); // log2_max_mv_length_vertical
    bits.ue(0); // max_num_reorder_frames
    bits.ue(u32::from(max_dec_frame_buffering)); // max_dec_frame_buffering
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn a_videotoolbox_sps_reads_as_ffmpeg_traces_it() {
        // macOS hosts' encoder, 64x48 coded as 192x96 and cropped (ffmpeg trace_headers).
        let sps = Sps::parse(&hex("2764000bac56830de0418650")).unwrap();
        assert_eq!(
            sps,
            Sps {
                id: 0,
                profile_idc: 100,
                constraint_flags: 0,
                level_idc: 11,
                log2_max_frame_num: 5,
                poc_type: 0,
                log2_max_poc_lsb: 6,
                max_num_ref_frames: 1,
                gaps_allowed: false,
                width_mbs: 12,
                height_mbs: 6,
                direct_8x8_inference: true,
                crop: [0, 128, 0, 48],
                colour: Colour::UNTAGGED,
            }
        );
        assert_eq!(sps.display_size(), (64, 48));
    }

    #[test]
    fn an_x264_sps_with_vui_reads_as_ffmpeg_traces_it() {
        let sps = Sps::parse(&hex("6764000aacb208f60220000003002000000781e244c9")).unwrap();
        assert_eq!((sps.poc_type, sps.max_num_ref_frames), (2, 3));
        assert_eq!(
            (sps.width_mbs, sps.height_mbs, sps.display_size()),
            (4, 3, (64, 48))
        );
        assert_eq!(sps.log2_max_frame_num, 4);
    }

    #[test]
    fn interlaced_and_unknown_profile_streams_are_refused_as_unsupported() {
        // x264 with MBAFF: frame_mbs_only_flag 0.
        let interlaced = hex("67640015acd9444d8088000003000800000301e0f8a14cb0");
        assert!(matches!(
            Sps::parse(&interlaced),
            Err(StreamError::Unsupported(_))
        ));
        // The VideoToolbox SPS as High 10 (profile_idc 110).
        let mut high10 = hex("2764000bac56830de0418650");
        high10[1] = 110;
        assert!(matches!(
            Sps::parse(&high10),
            Err(StreamError::Unsupported(_))
        ));
    }

    #[test]
    fn the_encoder_sps_reads_back_as_the_sequence_it_was_written_for() {
        for (profile, width, height) in [
            (Profile::High, 1920, 1080),
            (Profile::Main, 1366, 768),
            (Profile::ConstrainedBaseline, 2, 2),
        ] {
            let sequence = EncoderSequence {
                profile,
                level_idc: 42,
                width,
                height,
                max_num_ref_frames: 4,
            };
            let unit = crate::bits::escape(&write(&sequence));
            let sps = Sps::parse(&unit).unwrap();
            assert_eq!(sps.profile_idc, profile.idc());
            assert_eq!(sps.constraint_flags, profile.constraint_flags());
            assert_eq!(sps.level_idc, 42);
            assert_eq!(sps.display_size(), (width, height), "{profile:?}");
            assert_eq!(sps.max_num_ref_frames, 4);
            assert_eq!(sps.log2_max_frame_num, ENCODER_LOG2_MAX_FRAME_NUM);
            assert_eq!(sps.log2_max_poc_lsb, ENCODER_LOG2_MAX_POC_LSB);
            assert_eq!(
                sps.colour,
                Colour {
                    full_range: false,
                    matrix: 1,
                    primaries: 1,
                    transfer: 13
                }
            );
        }
    }

    /// A decoder that reports no colour reads it from the access unit's own SPS, the last of
    /// them, behind start codes of either length; a last SPS this crate cannot read is untagged,
    /// whatever an SPS before it said, and a unit without one has none.
    #[test]
    fn an_access_units_colour_is_its_last_sps_one() {
        let tagged = crate::bits::escape(&write(&EncoderSequence {
            profile: Profile::High,
            level_idc: 40,
            width: 64,
            height: 48,
            max_num_ref_frames: 1,
        }));
        let untagged = hex("2764000bac56830de0418650");
        let slice = [0x65, 0x88, 0x84];
        let unit = |parts: &[&[u8]]| {
            let mut unit = Vec::new();
            for part in parts {
                unit.extend_from_slice(&[0, 0, 0, 1]);
                unit.extend_from_slice(part);
            }
            unit
        };
        let bt709 = Colour {
            full_range: false,
            matrix: 1,
            primaries: 1,
            transfer: 13,
        };
        assert_eq!(crate::sps_colour(&unit(&[&tagged, &slice])), Some(bt709));
        assert_eq!(
            crate::sps_colour(&unit(&[&tagged, &untagged, &slice])),
            Some(Colour::UNTAGGED)
        );
        let unreadable = [0x67, 0x64];
        assert_eq!(
            crate::sps_colour(&unit(&[&tagged, &unreadable, &slice])),
            Some(Colour::UNTAGGED)
        );
        assert_eq!(crate::sps_colour(&unit(&[&slice])), None);
    }

    #[test]
    fn the_encoder_sps_bytes_are_the_ones_ffmpeg_reads_as_intended() {
        // Checked with `ffmpeg -bsf:v trace_headers`: High, level 4.0, 1920x1080 coded as
        // 120x68 macroblocks cropped by 8 rows, POC type 0, one reference frame, VUI with
        // video_format 5, BT.709 / sRGB / BT.709 in video range, max_num_reorder_frames 0 and
        // max_dec_frame_buffering 1.
        let sequence = EncoderSequence {
            profile: Profile::High,
            level_idc: 40,
            width: 1920,
            height: 1080,
            max_num_ref_frames: 1,
        };
        assert_eq!(
            write(&sequence),
            hex("67640028ac2ca80780227e59a80868083c2010a8")
        );
    }

    #[test]
    fn a_picture_wider_or_higher_than_any_level_allows_is_refused() {
        // A side may be sqrt(8 * 139 264) = 1055 macroblocks at most (A.3.1), however few
        // macroblocks the picture has.
        for (width_mbs, height_mbs, is_taken) in
            [(1055, 1, true), (1056, 1, false), (1, 1056, false)]
        {
            let sequence = EncoderSequence {
                profile: Profile::High,
                level_idc: 62,
                width: width_mbs * 16,
                height: height_mbs * 16,
                max_num_ref_frames: 2,
            };
            let parsed = Sps::parse(&crate::bits::escape(&write(&sequence)));
            assert_eq!(parsed.is_ok(), is_taken, "{width_mbs}x{height_mbs}");
            if !is_taken {
                assert!(matches!(parsed, Err(StreamError::Unsupported(_))));
            }
        }
    }
}
