//! Slice headers (7.3.3) of I and P slices, read for the decoder's slice parameter buffers.

use super::pps::Pps;
use super::sps::Sps;
use crate::annexb::NAL_IDR;
use crate::bits::BitReader;
use crate::error::StreamError;

/// The most reference indices a frame's slice may use (num_ref_idx_l0_active_minus1 <= 15 for
/// frames, 7.4.3).
pub(crate) const MAX_REF_IDX: u8 = 16;
/// More memory management operations than this in one slice is not a stream any encoder makes.
const MAX_MMCO: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliceKind {
    P,
    I,
}

/// ref_pic_list_modification (7.3.3.1), one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Modification {
    /// modification_of_pic_nums_idc 0: abs_diff_pic_num_minus1 subtracted.
    Subtract(u32),
    /// modification_of_pic_nums_idc 1: abs_diff_pic_num_minus1 added.
    Add(u32),
    /// modification_of_pic_nums_idc 2: long_term_pic_num.
    LongTerm(u32),
}

/// memory_management_control_operation (7.3.3.3), one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mmco {
    /// 1: a short-term picture is no longer used for reference.
    ForgetShort { difference_minus1: u32 },
    /// 2: a long-term picture is no longer used for reference.
    ForgetLong { long_term_pic_num: u32 },
    /// 3: a short-term picture becomes long-term.
    ShortToLong {
        difference_minus1: u32,
        long_term_frame_idx: u32,
    },
    /// 4: the long-term indices from max_long_term_frame_idx_plus1 on are forgotten.
    MaxLongTerm { plus1: u32 },
    /// 5: every reference is forgotten.
    ForgetAll,
    /// 6: the current picture becomes long-term.
    CurrentToLong { long_term_frame_idx: u32 },
}

/// One reference's explicit weights (7.3.3.2); None where its flag is 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Weights {
    pub luma: Option<(i16, i16)>,
    pub chroma: Option<[(i16, i16); 2]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WeightTable {
    pub luma_log2_denom: u8,
    pub chroma_log2_denom: u8,
    pub l0: Vec<Weights>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SliceHeader {
    pub nal_ref_idc: u8,
    pub idr: bool,
    pub first_mb: u32,
    pub kind: SliceKind,
    /// slice_type as written, 0 to 9.
    pub slice_type: u8,
    pub pps_id: u8,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    pub redundant_pic_cnt: u32,
    pub num_ref_idx_l0_active_minus1: u8,
    pub modifications: Vec<Modification>,
    pub weights: Option<WeightTable>,
    pub long_term_reference: bool,
    /// Some when adaptive_ref_pic_marking_mode_flag is 1.
    pub mmco: Option<Vec<Mmco>>,
    pub cabac_init_idc: u8,
    pub qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub alpha_offset_div2: i8,
    pub beta_offset_div2: i8,
    /// Unescaped bits from the NAL header's first bit to slice_data(), before any
    /// cabac_alignment_one_bit: VA-API's slice_data_bit_offset.
    pub data_bit_offset: u32,
}

/// Reads the header of a slice NAL unit (header byte first, as it travels). `parameters` gives
/// the PPS of an id and the SPS it is read with; None when either is unknown.
pub(crate) fn parse<'p>(
    unit: &[u8],
    parameters: impl FnOnce(u8) -> Option<(&'p Pps, &'p Sps)>,
) -> Result<SliceHeader, StreamError> {
    let mut bits = BitReader::new(unit);
    let header = bits.bits(8)?;
    let nal_ref_idc = ((header >> 5) & 3) as u8;
    let idr = header & 0x1f == u32::from(NAL_IDR);
    let first_mb = bits.ue()?;
    let slice_type = bits.ue_max(9)? as u8;
    let kind = match slice_type % 5 {
        0 => SliceKind::P,
        2 => SliceKind::I,
        1 => return Err(StreamError::Unsupported("B slices")),
        _ => return Err(StreamError::Unsupported("SP and SI slices")),
    };
    if idr && kind != SliceKind::I {
        return Err(StreamError::NeedsKeyFrame("an IDR picture holds a P slice"));
    }
    if idr && nal_ref_idc == 0 {
        // 7.4.1: an IDR picture is always a reference; one marked otherwise is damaged, and its
        // header would be read without the marking fields it should carry.
        return Err(StreamError::NeedsKeyFrame(
            "an IDR slice is marked as no reference",
        ));
    }
    let pps_id = bits.ue_max(255)? as u8;
    let (pps, sps) = parameters(pps_id).ok_or(StreamError::NeedsKeyFrame(
        "a slice names a parameter set that has not arrived",
    ))?;
    let frame_num = bits.bits(sps.log2_max_frame_num)?;
    let idr_pic_id = if idr { bits.ue_max(65535)? } else { 0 };
    let (mut poc_lsb, mut delta_poc_bottom) = (0, 0);
    if sps.poc_type == 0 {
        poc_lsb = bits.bits(sps.log2_max_poc_lsb)?;
        if pps.bottom_field_pic_order_in_frame_present {
            delta_poc_bottom = bits.se()?;
        }
    }
    let redundant_pic_cnt = if pps.redundant_pic_cnt_present {
        bits.ue_max(127)?
    } else {
        0
    };
    let mut num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_minus1;
    let mut modifications = Vec::new();
    let mut weights = None;
    if kind == SliceKind::P {
        if bits.flag()? {
            num_ref_idx_l0_active_minus1 = bits.ue_max(31)? as u8;
        }
        if num_ref_idx_l0_active_minus1 >= MAX_REF_IDX {
            return Err(StreamError::NeedsKeyFrame(
                "a P slice uses more than 16 references",
            ));
        }
        modifications = read_modifications(&mut bits, num_ref_idx_l0_active_minus1)?;
        if pps.weighted_pred {
            weights = Some(read_weights(&mut bits, num_ref_idx_l0_active_minus1)?);
        }
    }
    let (mut long_term_reference, mut mmco) = (false, None);
    if nal_ref_idc != 0 {
        if idr {
            bits.flag()?; // no_output_of_prior_pics_flag
            long_term_reference = bits.flag()?;
        } else if bits.flag()? {
            mmco = Some(read_mmco(&mut bits)?);
        }
    }
    let cabac_init_idc = if pps.cabac && kind != SliceKind::I {
        bits.ue_max(2)? as u8
    } else {
        0
    };
    let qp_delta = bits.se()?;
    // Summed in i64: slice_qp_delta is read as any 32-bit value, and only the sum is bounded.
    let qp = 26 + i64::from(pps.pic_init_qp_minus26) + i64::from(qp_delta);
    if !(0..=51).contains(&qp) {
        return Err(StreamError::NeedsKeyFrame("a slice's QP is out of range"));
    }
    let (mut disable_deblocking_filter_idc, mut alpha_offset_div2, mut beta_offset_div2) =
        (0, 0, 0);
    if pps.deblocking_filter_control_present {
        disable_deblocking_filter_idc = bits.ue_max(2)? as u8;
        if disable_deblocking_filter_idc != 1 {
            alpha_offset_div2 = offset_div2(bits.se()?)?;
            beta_offset_div2 = offset_div2(bits.se()?)?;
        }
    }
    let data_bit_offset = u32::try_from(bits.position())
        .map_err(|_| StreamError::NeedsKeyFrame("a slice header is too long"))?;
    Ok(SliceHeader {
        nal_ref_idc,
        idr,
        first_mb,
        kind,
        slice_type,
        pps_id,
        frame_num,
        idr_pic_id,
        poc_lsb,
        delta_poc_bottom,
        redundant_pic_cnt,
        num_ref_idx_l0_active_minus1,
        modifications,
        weights,
        long_term_reference,
        mmco,
        cabac_init_idc,
        // QP 0 to 51 from pic_init_qp_minus26 -26 to 25 leaves the delta within -51 to 51.
        qp_delta: qp_delta as i8,
        disable_deblocking_filter_idc,
        alpha_offset_div2,
        beta_offset_div2,
        data_bit_offset,
    })
}

fn offset_div2(value: i32) -> Result<i8, StreamError> {
    if (-6..=6).contains(&value) {
        Ok(value as i8)
    } else {
        Err(StreamError::NeedsKeyFrame(
            "a deblocking offset is out of range",
        ))
    }
}

/// ref_pic_list_modification() for list 0 (7.3.3.1): at most one operation per active
/// reference.
fn read_modifications(
    bits: &mut BitReader<'_>,
    active_minus1: u8,
) -> Result<Vec<Modification>, StreamError> {
    let mut modifications = Vec::new();
    if !bits.flag()? {
        return Ok(modifications);
    }
    loop {
        let modification = match bits.ue_max(5)? {
            0 => Modification::Subtract(bits.ue()?),
            1 => Modification::Add(bits.ue()?),
            2 => Modification::LongTerm(bits.ue()?),
            3 => return Ok(modifications),
            _ => {
                return Err(StreamError::Unsupported(
                    "multiview reference list modifications",
                ))
            }
        };
        if modifications.len() > usize::from(active_minus1) {
            return Err(StreamError::NeedsKeyFrame(
                "a reference list is modified too often",
            ));
        }
        modifications.push(modification);
    }
}

/// pred_weight_table() for list 0 of a 4:2:0 P slice (7.3.3.2).
fn read_weights(bits: &mut BitReader<'_>, active_minus1: u8) -> Result<WeightTable, StreamError> {
    let luma_log2_denom = bits.ue_max(7)? as u8;
    let chroma_log2_denom = bits.ue_max(7)? as u8;
    let mut l0 = Vec::with_capacity(usize::from(active_minus1) + 1);
    for _ in 0..=active_minus1 {
        let mut entry = Weights::default();
        if bits.flag()? {
            entry.luma = Some((weight(bits.se()?)?, weight(bits.se()?)?));
        }
        if bits.flag()? {
            let mut chroma = [(0, 0); 2];
            for pair in &mut chroma {
                *pair = (weight(bits.se()?)?, weight(bits.se()?)?);
            }
            entry.chroma = Some(chroma);
        }
        l0.push(entry);
    }
    Ok(WeightTable {
        luma_log2_denom,
        chroma_log2_denom,
        l0,
    })
}

/// A weight or offset, -128 ..= 127 at 8 bits.
fn weight(value: i32) -> Result<i16, StreamError> {
    if (-128..=127).contains(&value) {
        Ok(value as i16)
    } else {
        Err(StreamError::NeedsKeyFrame(
            "a prediction weight is out of range",
        ))
    }
}

/// dec_ref_pic_marking()'s operations of a non-IDR picture (7.3.3.3).
fn read_mmco(bits: &mut BitReader<'_>) -> Result<Vec<Mmco>, StreamError> {
    let mut operations = Vec::new();
    loop {
        let operation = match bits.ue_max(6)? {
            0 => return Ok(operations),
            1 => Mmco::ForgetShort {
                difference_minus1: bits.ue()?,
            },
            2 => Mmco::ForgetLong {
                long_term_pic_num: bits.ue()?,
            },
            3 => Mmco::ShortToLong {
                difference_minus1: bits.ue()?,
                long_term_frame_idx: bits.ue_max(15)?,
            },
            4 => Mmco::MaxLongTerm {
                plus1: bits.ue_max(16)?,
            },
            5 => Mmco::ForgetAll,
            _ => Mmco::CurrentToLong {
                long_term_frame_idx: bits.ue_max(15)?,
            },
        };
        if operations.len() == MAX_MMCO {
            return Err(StreamError::NeedsKeyFrame(
                "a slice holds too many marking operations",
            ));
        }
        operations.push(operation);
    }
}
