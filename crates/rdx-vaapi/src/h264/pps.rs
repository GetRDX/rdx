//! Picture parameter sets (7.3.2.2): read for the decoder, written for the encoder.

use super::{nal_header, Profile};
use crate::annexb::NAL_PPS;
use crate::bits::{BitReader, BitWriter};
use crate::error::StreamError;

/// What the decoder needs of a PPS. Slice groups and scaling matrices are refused while it is
/// read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pps {
    pub id: u8,
    pub sps_id: u8,
    pub cabac: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_ref_idx_l0_default_minus1: u8,
    pub num_ref_idx_l1_default_minus1: u8,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8: bool,
    pub second_chroma_qp_index_offset: i8,
}

impl Pps {
    /// Reads a PPS NAL unit, header byte first, as it travels.
    pub(crate) fn parse(unit: &[u8]) -> Result<Pps, StreamError> {
        let mut bits = BitReader::new(unit);
        bits.bits(8)?;
        let id = bits.ue_max(255)? as u8;
        let sps_id = bits.ue_max(31)? as u8;
        let cabac = bits.flag()?;
        let bottom_field_pic_order_in_frame_present = bits.flag()?;
        if bits.ue_max(7)? != 0 {
            return Err(StreamError::Unsupported("slice groups"));
        }
        let num_ref_idx_l0_default_minus1 = bits.ue_max(31)? as u8;
        let num_ref_idx_l1_default_minus1 = bits.ue_max(31)? as u8;
        let weighted_pred = bits.flag()?;
        let weighted_bipred_idc = bits.bits(2)? as u8;
        let pic_init_qp_minus26 = signed(bits.se()?, 26)?;
        let pic_init_qs_minus26 = signed(bits.se()?, 26)?;
        let chroma_qp_index_offset = signed(bits.se()?, 12)?;
        let deblocking_filter_control_present = bits.flag()?;
        let constrained_intra_pred = bits.flag()?;
        let redundant_pic_cnt_present = bits.flag()?;
        let (transform_8x8, second_chroma_qp_index_offset) = if bits.more_data() {
            let transform_8x8 = bits.flag()?;
            if bits.flag()? {
                return Err(StreamError::Unsupported("scaling matrices"));
            }
            (transform_8x8, signed(bits.se()?, 12)?)
        } else {
            (false, chroma_qp_index_offset)
        };
        Ok(Pps {
            id,
            sps_id,
            cabac,
            bottom_field_pic_order_in_frame_present,
            num_ref_idx_l0_default_minus1,
            num_ref_idx_l1_default_minus1,
            weighted_pred,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present,
            constrained_intra_pred,
            redundant_pic_cnt_present,
            transform_8x8,
            second_chroma_qp_index_offset,
        })
    }
}

/// A signed field that must lie within -`bound` ..= `bound`. (pic_init_qp_minus26 may go
/// lower, to -(26 + QpBdOffset), but at 8 bits the offset is 0.)
fn signed(value: i32, bound: i32) -> Result<i8, StreamError> {
    if (-bound..=bound).contains(&value) {
        Ok(value as i8)
    } else {
        Err(StreamError::NeedsKeyFrame("a PPS field is out of range"))
    }
}

/// The encoder's PPS NAL unit, header byte first, unescaped: CABAC and the 8x8 transform where
/// the profile has them, one reference by default, QP 26 to start, the deblocking filter's
/// controls in the slice header.
pub(crate) fn write(profile: Profile) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.bits(u32::from(nal_header(3, NAL_PPS)), 8);
    bits.ue(0); // pic_parameter_set_id
    bits.ue(0); // seq_parameter_set_id
    bits.flag(profile.is_cabac());
    bits.flag(false); // bottom_field_pic_order_in_frame_present_flag
    bits.ue(0); // num_slice_groups_minus1
    bits.ue(0); // num_ref_idx_l0_default_active_minus1
    bits.ue(0); // num_ref_idx_l1_default_active_minus1
    bits.flag(false); // weighted_pred_flag
    bits.bits(0, 2); // weighted_bipred_idc
    bits.se(0); // pic_init_qp_minus26
    bits.se(0); // pic_init_qs_minus26
    bits.se(0); // chroma_qp_index_offset
    bits.flag(true); // deblocking_filter_control_present_flag
    bits.flag(false); // constrained_intra_pred_flag
    bits.flag(false); // redundant_pic_cnt_present_flag
    if profile.has_transform_8x8() {
        bits.flag(true); // transform_8x8_mode_flag
        bits.flag(false); // pic_scaling_matrix_present_flag
        bits.se(0); // second_chroma_qp_index_offset
    }
    bits.trailing();
    bits.into_bytes()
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
    fn an_x264_pps_reads_as_ffmpeg_traces_it() {
        let pps = Pps::parse(&hex("68eb83cb22c0")).unwrap();
        assert_eq!(
            pps,
            Pps {
                id: 0,
                sps_id: 0,
                cabac: true,
                bottom_field_pic_order_in_frame_present: false,
                num_ref_idx_l0_default_minus1: 2,
                num_ref_idx_l1_default_minus1: 0,
                weighted_pred: false,
                weighted_bipred_idc: 0,
                pic_init_qp_minus26: -3,
                pic_init_qs_minus26: 0,
                chroma_qp_index_offset: -2,
                deblocking_filter_control_present: true,
                constrained_intra_pred: false,
                redundant_pic_cnt_present: false,
                transform_8x8: true,
                second_chroma_qp_index_offset: -2,
            }
        );
    }

    #[test]
    fn a_pps_without_the_high_profile_tail_reads_without_it() {
        // x264 Main: no transform_8x8_mode_flag, so more_rbsp_data() is false after
        // redundant_pic_cnt_present_flag.
        let pps = Pps::parse(&hex("68ebe3cb20")).unwrap();
        assert!(!pps.transform_8x8);
        assert_eq!(
            pps.second_chroma_qp_index_offset,
            pps.chroma_qp_index_offset
        );
    }

    #[test]
    fn the_encoder_pps_reads_back_with_its_profile_tools() {
        for profile in [Profile::ConstrainedBaseline, Profile::Main, Profile::High] {
            let pps = Pps::parse(&crate::bits::escape(&write(profile))).unwrap();
            assert_eq!(pps.cabac, profile.is_cabac(), "{profile:?}");
            assert_eq!(
                pps.transform_8x8,
                profile.has_transform_8x8(),
                "{profile:?}"
            );
            assert_eq!(
                (pps.id, pps.sps_id, pps.num_ref_idx_l0_default_minus1),
                (0, 0, 0)
            );
            assert_eq!(pps.pic_init_qp_minus26, 0);
            assert!(pps.deblocking_filter_control_present);
        }
    }
}
