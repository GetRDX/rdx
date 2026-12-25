//! Portable HEVC (ITU-T H.265) bitstream headers, level selection, encoder multi-ref/RPI
//! planner, and decoder DPB/slice planner for VA-API.

use crate::annexb;
use crate::bits::{BitReader, BitWriter};
use crate::error::{Error, StreamError};
use crate::nv12::Colour;
use crate::plan::{EncoderSettings, Rate};
use std::num::NonZeroU32;

/// HEVC NAL unit types (Table 7-1).
pub(crate) const NAL_TRAIL_R: u8 = 1;
pub(crate) const NAL_IDR_W_RADL: u8 = 19;
pub(crate) const NAL_IDR_N_LP: u8 = 20;
pub(crate) const NAL_CRA_NUT: u8 = 21;
pub(crate) const NAL_VPS: u8 = 32;
pub(crate) const NAL_SPS: u8 = 33;
pub(crate) const NAL_PPS: u8 = 34;
pub(crate) const NAL_AUD: u8 = 35;

/// HEVC slice types (Table 7-7): 0 = B, 1 = P, 2 = I.
pub(crate) const SLICE_B: u8 = 0;
pub(crate) const SLICE_P: u8 = 1;
pub(crate) const SLICE_I: u8 = 2;

/// Encoder CTU / CU / TU geometry: 32x32 CTU, 8x8 min CB, 4x4 min TB, 16x16 max TB (widely
/// supported across Intel iHD, AMD Mesa RADV/radeonsi, and Nouveau VA-API encoders).
pub(crate) const LOG2_MIN_CB_SIZE: u8 = 3;
pub(crate) const LOG2_DIFF_MAX_MIN_CB: u8 = 2; // 32x32 CTU
pub(crate) const LOG2_MIN_TB_SIZE: u8 = 2;
pub(crate) const LOG2_DIFF_MAX_MIN_TB: u8 = 2; // 16x16 max TB
pub(crate) const CTU_SIZE: u32 = 1 << (LOG2_MIN_CB_SIZE + LOG2_DIFF_MAX_MIN_CB); // 32
pub(crate) const ENCODER_LOG2_MAX_POC_LSB: u8 = 8; // MaxPicOrderCntLsb = 256
const POC_MODULUS: i32 = 1 << 24;

/// Returns the 6-bit `nal_unit_type` from a 2-byte HEVC NAL header.
pub(crate) fn nal_type(unit: &[u8]) -> u8 {
    unit.first().map_or(0, |b| (b >> 1) & 0x3f)
}

/// Writes a 2-byte HEVC NAL header (`forbidden_zero_bit=0`, `nal_unit_type`, `nuh_layer_id=0`,
/// `nuh_temporal_id_plus1=1`).
fn write_nal_header(bits: &mut BitWriter, kind: u8) {
    bits.bits(0, 1);
    bits.bits(u32::from(kind & 0x3f), 6);
    bits.bits(0, 6); // nuh_layer_id
    bits.bits(1, 3); // nuh_temporal_id_plus1
}

/// Selects the lowest HEVC Main-tier `general_level_idc` (30 * level) that fits `width x height`
/// at `fps` and `bitrate_bps`, up to Level 6.2 (186).
pub(crate) fn hevc_level_idc(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Option<u8> {
    let samples = u64::from(width) * u64::from(height);
    let rate = samples * u64::from(fps);
    // (level_idc, max_luma_ps, max_luma_sr, max_br_main_kbps) from ITU-T H.265 Table A.8/A.9.
    const LEVELS: [(u8, u64, u64, u32); 11] = [
        (60, 122_880, 3_686_400, 1_500),
        (63, 245_760, 7_372_800, 3_000),
        (90, 552_960, 16_588_800, 6_000),
        (93, 983_040, 33_177_600, 10_000),
        (120, 2_228_224, 66_846_720, 12_000),
        (123, 2_228_224, 133_693_440, 20_000),
        (150, 8_912_896, 267_386_880, 25_000),
        (153, 8_912_896, 534_773_760, 40_000),
        (156, 8_912_896, 1_069_547_520, 60_000),
        (180, 35_651_584, 1_069_547_520, 60_000),
        (186, 35_651_584, 4_278_190_080, 240_000),
    ];
    let kbps = bitrate_bps.div_ceil(1000);
    LEVELS
        .iter()
        .find(|&&(_, max_ps, max_sr, max_br)| samples <= max_ps && rate <= max_sr && kbps <= max_br)
        .map(|&(idc, _, _, _)| idc)
}

/// Sequence parameters for the HEVC Main (8-bit 4:2:0) encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HevcEncoderSequence {
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    pub max_num_ref_frames: u8,
}

impl HevcEncoderSequence {
    /// Coded width rounded up to the minimum CU size (8 pixels).
    pub(crate) fn coded_width(&self) -> u32 {
        self.width.div_ceil(8) * 8
    }

    /// Coded height rounded up to the minimum CU size (8 pixels).
    pub(crate) fn coded_height(&self) -> u32 {
        self.height.div_ceil(8) * 8
    }

    pub(crate) fn width_ctus(&self) -> u32 {
        self.coded_width().div_ceil(CTU_SIZE)
    }

    pub(crate) fn height_ctus(&self) -> u32 {
        self.coded_height().div_ceil(CTU_SIZE)
    }
}

fn write_profile_tier_level(bits: &mut BitWriter, level_idc: u8) {
    bits.bits(0, 2); // general_profile_space
    bits.flag(false); // general_tier_flag (Main tier)
    bits.bits(1, 5); // general_profile_idc = 1 (Main)
    bits.bits(1 << 30, 32); // general_profile_compatibility_flag[1] = 1
    bits.flag(true); // general_progressive_source_flag
    bits.flag(false); // general_interlaced_source_flag
    bits.flag(true); // general_non_packed_constraint_flag
    bits.flag(true); // general_frame_only_constraint_flag
    bits.bits(0, 32); // general_reserved_zero_44bits (high 32)
    bits.bits(0, 12); // general_reserved_zero_44bits (low 12)
    bits.bits(u32::from(level_idc), 8); // general_level_idc
}

/// Writes an unescaped HEVC VPS NAL unit (Main profile, single layer, zero reorder).
pub(crate) fn write_vps(seq: &HevcEncoderSequence) -> Vec<u8> {
    let mut bits = BitWriter::new();
    write_nal_header(&mut bits, NAL_VPS);
    bits.bits(0, 4); // vps_video_parameter_set_id
    bits.flag(true); // vps_base_layer_internal_flag
    bits.flag(true); // vps_base_layer_available_flag
    bits.bits(0, 6); // vps_max_layers_minus1
    bits.bits(0, 3); // vps_max_sub_layers_minus1
    bits.flag(true); // vps_temporal_id_nesting_flag
    bits.bits(0xffff, 16); // vps_reserved_0xffff_16bits
    write_profile_tier_level(&mut bits, seq.level_idc);
    bits.flag(false); // vps_sub_layer_ordering_info_present_flag
    let max_dec = u32::from(seq.max_num_ref_frames.max(1));
    bits.ue(max_dec); // vps_max_dec_pic_buffering_minus1[0]
    bits.ue(0); // vps_max_num_reorder_pics[0]
    bits.ue(0); // vps_max_latency_increase_plus1[0]
    bits.bits(0, 6); // vps_max_layer_id
    bits.ue(0); // vps_num_layer_sets_minus1
    bits.flag(false); // vps_timing_info_present_flag
    bits.flag(false); // vps_extension_flag
    bits.trailing();
    bits.into_bytes()
}

/// Writes an unescaped HEVC SPS NAL unit (Main 8-bit 4:2:0, BT.709 / sRGB VUI, zero reorder).
pub(crate) fn write_sps(seq: &HevcEncoderSequence) -> Vec<u8> {
    let mut bits = BitWriter::new();
    write_nal_header(&mut bits, NAL_SPS);
    bits.bits(0, 4); // sps_video_parameter_set_id
    bits.bits(0, 3); // sps_max_sub_layers_minus1
    bits.flag(true); // sps_temporal_id_nesting_flag
    write_profile_tier_level(&mut bits, seq.level_idc);
    bits.ue(0); // sps_seq_parameter_set_id
    bits.ue(1); // chroma_format_idc = 1 (4:2:0)
    let coded_w = seq.coded_width();
    let coded_h = seq.coded_height();
    bits.ue(coded_w); // pic_width_in_luma_samples
    bits.ue(coded_h); // pic_height_in_luma_samples
    let crop_r = (coded_w - seq.width) / 2;
    let crop_b = (coded_h - seq.height) / 2;
    let has_crop = crop_r > 0 || crop_b > 0;
    bits.flag(has_crop);
    if has_crop {
        bits.ue(0);
        bits.ue(crop_r);
        bits.ue(0);
        bits.ue(crop_b);
    }
    bits.ue(0); // bit_depth_luma_minus8
    bits.ue(0); // bit_depth_chroma_minus8
    bits.ue(u32::from(ENCODER_LOG2_MAX_POC_LSB - 4));
    bits.flag(false); // sps_sub_layer_ordering_info_present_flag
    let max_dec = u32::from(seq.max_num_ref_frames.max(1));
    bits.ue(max_dec); // sps_max_dec_pic_buffering_minus1[0]
    bits.ue(0); // sps_max_num_reorder_pics[0]
    bits.ue(0); // sps_max_latency_increase_plus1[0]
    bits.ue(u32::from(LOG2_MIN_CB_SIZE - 3));
    bits.ue(u32::from(LOG2_DIFF_MAX_MIN_CB));
    bits.ue(u32::from(LOG2_MIN_TB_SIZE - 2));
    bits.ue(u32::from(LOG2_DIFF_MAX_MIN_TB));
    bits.ue(0); // max_transform_hierarchy_depth_inter
    bits.ue(0); // max_transform_hierarchy_depth_intra
    bits.flag(false); // scaling_list_enabled_flag
    bits.flag(false); // amp_enabled_flag
    bits.flag(false); // sample_adaptive_offset_enabled_flag
    bits.flag(false); // pcm_enabled_flag
    bits.ue(0); // num_short_term_ref_pic_sets (explicit per-slice RPS for flexible multi-ref/RPI)
    bits.flag(false); // long_term_ref_pics_present_flag
    bits.flag(false); // sps_temporal_mvp_enabled_flag
    bits.flag(true); // strong_intra_smoothing_enabled_flag
    bits.flag(true); // vui_parameters_present_flag
                     // VUI: video signal type (BT.709 / sRGB / BT.709 video range)
    bits.flag(false); // aspect_ratio_info_present_flag
    bits.flag(false); // overscan_info_present_flag
    bits.flag(true); // video_signal_type_present_flag
    bits.bits(5, 3); // video_format = unspecified
    bits.flag(false); // video_full_range_flag = video range
    bits.flag(true); // colour_description_present_flag
    bits.bits(1, 8); // colour_primaries = BT.709
    bits.bits(13, 8); // transfer_characteristics = sRGB
    bits.bits(1, 8); // matrix_coeffs = BT.709
    bits.flag(false); // chroma_loc_info_present_flag
    bits.flag(false); // neutral_chroma_indication_flag
    bits.flag(false); // field_seq_flag
    bits.flag(false); // frame_field_info_present_flag
    bits.flag(false); // default_display_window_flag
    bits.flag(false); // vui_timing_info_present_flag
    bits.flag(false); // bitstream_restriction_flag
    bits.flag(false); // sps_extension_present_flag
    bits.trailing();
    bits.into_bytes()
}

/// Writes an unescaped HEVC PPS NAL unit matching the encoder's defaults.
pub(crate) fn write_pps(max_num_ref_frames: u8) -> Vec<u8> {
    let mut bits = BitWriter::new();
    write_nal_header(&mut bits, NAL_PPS);
    bits.ue(0); // pps_pic_parameter_set_id
    bits.ue(0); // pps_seq_parameter_set_id
    bits.flag(false); // dependent_slice_segments_enabled_flag
    bits.flag(false); // output_flag_present_flag
    bits.bits(0, 3); // num_extra_slice_header_bits
    bits.flag(false); // sign_data_hiding_enabled_flag
    bits.flag(false); // cabac_init_present_flag
    bits.ue(u32::from(max_num_ref_frames.saturating_sub(1))); // num_ref_idx_l0_default_active_minus1
    bits.ue(0); // num_ref_idx_l1_default_active_minus1
    bits.se(0); // init_qp_minus26
    bits.flag(false); // constrained_intra_pred_flag
    bits.flag(false); // transform_skip_enabled_flag
    bits.flag(true); // cu_qp_delta_enabled_flag
    bits.ue(0); // diff_cu_qp_delta_depth
    bits.se(0); // pps_cb_qp_offset
    bits.se(0); // pps_cr_qp_offset
    bits.flag(false); // pps_slice_chroma_qp_offsets_present_flag
    bits.flag(false); // weighted_pred_flag
    bits.flag(false); // weighted_bipred_flag
    bits.flag(false); // transquant_bypass_enabled_flag
    bits.flag(false); // tiles_enabled_flag
    bits.flag(false); // entropy_coding_sync_enabled_flag
    bits.flag(true); // pps_loop_filter_across_slices_enabled_flag
    bits.flag(false); // deblocking_filter_control_present_flag
    bits.flag(false); // pps_scaling_list_data_present_flag
    bits.flag(false); // lists_modification_present_flag
    bits.ue(0); // log2_parallel_merge_level_minus2
    bits.flag(false); // slice_segment_header_extension_present_flag
    bits.flag(false); // pps_extension_present_flag
    bits.trailing();
    bits.into_bytes()
}

/// Ensures every HEVC IDR access unit begins with VPS, SPS, and PPS.
#[derive(Default)]
pub(crate) struct HevcParameterSets {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl HevcParameterSets {
    pub(crate) fn complete(&mut self, access_unit: Vec<u8>) -> Result<Vec<u8>, ()> {
        let units = annexb::units(&access_unit);
        if units.is_empty() {
            return Err(());
        }
        let (mut has_vps, mut has_sps, mut has_pps, mut has_idr) = (false, false, false, false);
        for unit in &units {
            match nal_type(unit) {
                NAL_VPS => {
                    has_vps = true;
                    self.vps = Some(unit.to_vec());
                }
                NAL_SPS => {
                    has_sps = true;
                    self.sps = Some(unit.to_vec());
                }
                NAL_PPS => {
                    has_pps = true;
                    self.pps = Some(unit.to_vec());
                }
                NAL_IDR_W_RADL | NAL_IDR_N_LP | NAL_CRA_NUT => has_idr = true,
                _ => {}
            }
        }
        if !has_idr || (has_vps && has_sps && has_pps) {
            return Ok(access_unit);
        }
        let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) else {
            return Err(());
        };
        let mut out =
            Vec::with_capacity(access_unit.len() + vps.len() + sps.len() + pps.len() + 12);
        let mut added = false;
        for unit in units {
            let kind = nal_type(unit);
            if !added && kind != NAL_AUD {
                for ps in [vps, sps, pps] {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(ps);
                }
                added = true;
            }
            if matches!(kind, NAL_VPS | NAL_SPS | NAL_PPS) {
                continue;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
        }
        Ok(out)
    }
}

/// Active reference picture tracked by [`HevcPlanner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HevcPlannedRef {
    pub slot: usize,
    pub poc: i32,
    pub capture_us: i64,
    pub aliased: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HevcFramePlan {
    pub sequence: HevcEncoderSequence,
    pub is_new_size: bool,
    pub idr: bool,
    /// True when this picture is an IDR or an IDR-free RPI recovery P-frame.
    pub recovery: bool,
    pub poc: i32,
    pub recon_slot: usize,
    pub references: Vec<HevcPlannedRef>,
    /// Unescaped `(VPS, SPS, PPS)` to pack before an IDR picture when driver accepts packed headers.
    pub parameter_sets: Option<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    pub rate: Rate,
}

/// Multi-reference HEVC encoder planner with Reference Picture Invalidation (RPI).
pub(crate) struct HevcPlanner {
    packs_parameter_sets: bool,
    max_ref_frames: usize,
    intra_period: Option<NonZeroU32>,
    rate: Rate,
    sequence: Option<HevcEncoderSequence>,
    key_requested: bool,
    pending_recovery: bool,
    max_capture_us: Option<i64>,
    since_idr: u32,
    dpb: Vec<HevcPlannedRef>,
}

impl HevcPlanner {
    pub(crate) fn new(
        settings: &EncoderSettings,
        packs_parameter_sets: bool,
        max_ref_frames: u32,
    ) -> Result<Self, Error> {
        let max_ref_frames = (max_ref_frames as usize).clamp(1, 4);
        Ok(Self {
            packs_parameter_sets,
            max_ref_frames,
            intra_period: settings.intra_period,
            rate: Rate::new(settings.bitrate_bps, settings.fps, settings.max_qp)?,
            sequence: None,
            key_requested: false,
            pending_recovery: false,
            max_capture_us: None,
            since_idr: 0,
            dpb: Vec::with_capacity(max_ref_frames),
        })
    }

    pub(crate) fn recon_surface_count(&self) -> usize {
        self.max_ref_frames + 1
    }

    pub(crate) fn request_key_frame(&mut self) {
        self.key_requested = true;
        self.pending_recovery = false;
    }

    pub(crate) fn invalidate_after(&mut self, acked_capture_us: i64) -> bool {
        self.dpb.retain(|r| {
            r.capture_us < acked_capture_us || (r.capture_us == acked_capture_us && !r.aliased)
        });
        if self.dpb.is_empty() {
            self.key_requested = true;
            self.pending_recovery = false;
            false
        } else {
            self.pending_recovery = true;
            true
        }
    }

    pub(crate) fn set_rate(&mut self, bitrate_bps: u32, fps: u32, max_qp: u8) -> Result<(), Error> {
        let rate = Rate::new(bitrate_bps, fps, max_qp)?;
        if let Some(open) = self.sequence {
            hevc_level_idc(
                open.coded_width(),
                open.coded_height(),
                rate.fps,
                rate.bitrate_bps,
            )
            .ok_or(Error::Invalid(
                "this frame rate at the current size is beyond HEVC level 6.2",
            ))?;
        }
        self.rate = rate;
        Ok(())
    }

    pub(crate) fn restart(&mut self) {
        self.sequence = None;
        self.pending_recovery = false;
        self.max_capture_us = None;
        self.dpb.clear();
    }

    pub(crate) fn plan_tagged(
        &mut self,
        width: u32,
        height: u32,
        capture_us: i64,
    ) -> Result<HevcFramePlan, Error> {
        let (width, height) = (width & !1, height & !1);
        if width < 16 || height < 16 {
            return Err(Error::Invalid(
                "an HEVC frame must be at least 16 pixels wide and high",
            ));
        }
        let coded_w = width.div_ceil(8) * 8;
        let coded_h = height.div_ceil(8) * 8;
        let needed_level = hevc_level_idc(coded_w, coded_h, self.rate.fps, self.rate.bitrate_bps)
            .ok_or(Error::Invalid(
            "a frame of this size at this frame rate is beyond HEVC level 6.2",
        ))?;
        let is_new_size = self
            .sequence
            .is_none_or(|open| (open.width, open.height) != (width, height));
        let sequence = match self.sequence {
            Some(open) if !is_new_size => HevcEncoderSequence {
                level_idc: open.level_idc.max(needed_level),
                ..open
            },
            _ => HevcEncoderSequence {
                level_idc: needed_level,
                width,
                height,
                max_num_ref_frames: self.max_ref_frames as u8,
            },
        };
        let is_period_due = self
            .intra_period
            .is_some_and(|period| self.since_idr >= period.get());
        let idr = self.dpb.is_empty()
            || is_new_size
            || self.key_requested
            || is_period_due
            || self
                .sequence
                .is_some_and(|open| open.level_idc != sequence.level_idc);
        if idr {
            self.since_idr = 0;
            self.key_requested = false;
            self.pending_recovery = false;
            self.max_capture_us = None;
            self.dpb.clear();
        }
        let recovery = idr || std::mem::take(&mut self.pending_recovery);
        let poc = (self.since_idr as i32) % POC_MODULUS;
        let references: Vec<HevcPlannedRef> = if idr {
            Vec::new()
        } else {
            self.dpb.iter().rev().copied().collect()
        };
        let recon_slot = (0..self.recon_surface_count())
            .find(|slot| !self.dpb.iter().any(|r| r.slot == *slot))
            .unwrap_or(0);
        let parameter_sets = (idr && self.packs_parameter_sets).then(|| {
            (
                write_vps(&sequence),
                write_sps(&sequence),
                write_pps(sequence.max_num_ref_frames),
            )
        });
        let (track_us, aliased) = match self.max_capture_us {
            Some(max_us) if capture_us <= max_us => {
                for r in &mut self.dpb {
                    if r.capture_us >= capture_us {
                        r.aliased = true;
                    }
                }
                (max_us, true)
            }
            _ => {
                self.max_capture_us = Some(capture_us);
                (capture_us, false)
            }
        };
        self.sequence = Some(sequence);
        self.since_idr = self.since_idr.wrapping_add(1);
        if self.dpb.len() >= self.max_ref_frames {
            self.dpb.remove(0);
        }
        self.dpb.push(HevcPlannedRef {
            slot: recon_slot,
            poc,
            capture_us: track_us,
            aliased,
        });
        Ok(HevcFramePlan {
            sequence,
            is_new_size,
            idr,
            recovery,
            poc,
            recon_slot,
            references,
            parameter_sets,
            rate: self.rate,
        })
    }
}

// ---------------------------------------------------------------------------
// Portable HEVC Decoder Parsers & DPB Planner
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShortTermRps {
    pub num_negative_pics: usize,
    pub num_positive_pics: usize,
    pub delta_poc: Vec<i32>,
    pub used_by_curr_pic: Vec<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HevcSps {
    pub id: u8,
    pub chroma_format_idc: u8,
    pub width: u32,
    pub height: u32,
    pub crop: [u32; 4], // left, right, top, bottom in luma pixels
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub log2_max_poc_lsb_minus4: u8,
    pub sps_max_dec_pic_buffering_minus1: u8,
    pub log2_min_cb_size_minus3: u8,
    pub log2_diff_max_min_cb_size: u8,
    pub log2_min_tb_size_minus2: u8,
    pub log2_diff_max_min_tb_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub scaling_list_enabled: bool,
    pub amp_enabled: bool,
    pub sao_enabled: bool,
    pub pcm_enabled: bool,
    pub pcm_sample_bit_depth_luma_minus1: u8,
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    pub log2_min_pcm_cb_size_minus3: u8,
    pub log2_diff_max_min_pcm_cb_size: u8,
    pub pcm_loop_filter_disabled: bool,
    pub st_rps: Vec<ShortTermRps>,
    pub long_term_ref_pics_present: bool,
    pub num_long_term_ref_pics_sps: u8,
    pub sps_temporal_mvp_enabled: bool,
    pub strong_intra_smoothing_enabled: bool,
    pub colour: Colour,
}

impl HevcSps {
    pub(crate) fn display_size(&self) -> (u32, u32) {
        let [l, r, t, b] = self.crop;
        (self.width - l - r, self.height - t - b)
    }

    pub(crate) fn ctu_count(&self) -> u32 {
        let ctu = 1u32 << (self.log2_min_cb_size_minus3 + 3 + self.log2_diff_max_min_cb_size);
        self.width.div_ceil(ctu) * self.height.div_ceil(ctu)
    }

    pub(crate) fn parse(unit: &[u8]) -> Result<Self, StreamError> {
        if unit.len() < 3 {
            return Err(StreamError::NeedsKeyFrame("HEVC SPS is truncated"));
        }
        let mut bits = BitReader::new(unit);
        bits.skip(16)?; // 2-byte NAL header
        let _vps_id = bits.bits(4)?;
        let max_sub_layers_minus1 = bits.bits(3)? as usize;
        let _temporal_id_nesting = bits.flag()?;
        skip_profile_tier_level(&mut bits, max_sub_layers_minus1)?;
        let id = bits.ue_max(15)? as u8;
        let chroma_format_idc = bits.ue_max(3)? as u8;
        if chroma_format_idc != 1 {
            return Err(StreamError::Unsupported("HEVC chroma other than 4:2:0"));
        }
        let width = bits.ue_max(8192)?;
        let height = bits.ue_max(8192)?;
        if width < 8 || height < 8 {
            return Err(StreamError::NeedsKeyFrame("HEVC SPS dimensions too small"));
        }
        let mut crop = [0u32; 4];
        if bits.flag()? {
            for offset in &mut crop {
                *offset = bits.ue_max(4096)? * 2; // SubWidthC = SubHeightC = 2 for 4:2:0
            }
            if crop[0] + crop[1] >= width || crop[2] + crop[3] >= height {
                return Err(StreamError::NeedsKeyFrame("HEVC SPS crops away picture"));
            }
        }
        let bit_depth_luma_minus8 = bits.ue_max(6)? as u8;
        let bit_depth_chroma_minus8 = bits.ue_max(6)? as u8;
        if bit_depth_luma_minus8 != 0 || bit_depth_chroma_minus8 != 0 {
            return Err(StreamError::Unsupported("HEVC >8-bit streams"));
        }
        let log2_max_poc_lsb_minus4 = bits.ue_max(12)? as u8;
        let sub_layer_ordering = bits.flag()?;
        let start = if sub_layer_ordering {
            0
        } else {
            max_sub_layers_minus1
        };
        let mut sps_max_dec_pic_buffering_minus1 = 0u8;
        for _ in start..=max_sub_layers_minus1 {
            sps_max_dec_pic_buffering_minus1 = bits.ue_max(15)? as u8;
            let _max_reorder = bits.ue_max(16)?;
            let _max_latency = bits.ue()?;
        }
        let log2_min_cb_size_minus3 = bits.ue_max(3)? as u8;
        let log2_diff_max_min_cb_size = bits.ue_max(3)? as u8;
        if log2_min_cb_size_minus3 + log2_diff_max_min_cb_size > 3 {
            return Err(StreamError::NeedsKeyFrame("HEVC SPS CTU size exceeds 64"));
        }
        let min_cb_size = 1u32 << (log2_min_cb_size_minus3 + 3);
        if !width.is_multiple_of(min_cb_size) || !height.is_multiple_of(min_cb_size) {
            return Err(StreamError::NeedsKeyFrame(
                "HEVC SPS dimensions are not a multiple of MinCbSizeY",
            ));
        }
        let log2_min_tb_size_minus2 = bits.ue_max(3)? as u8;
        let log2_diff_max_min_tb_size = bits.ue_max(3)? as u8;
        let max_transform_hierarchy_depth_inter = bits.ue_max(4)? as u8;
        let max_transform_hierarchy_depth_intra = bits.ue_max(4)? as u8;
        let scaling_list_enabled = bits.flag()?;
        if scaling_list_enabled && bits.flag()? {
            return Err(StreamError::Unsupported("HEVC custom scaling lists"));
        }
        let amp_enabled = bits.flag()?;
        let sao_enabled = bits.flag()?;
        let pcm_enabled = bits.flag()?;
        let (
            mut pcm_sample_bit_depth_luma_minus1,
            mut pcm_sample_bit_depth_chroma_minus1,
            mut log2_min_pcm_cb_size_minus3,
            mut log2_diff_max_min_pcm_cb_size,
            mut pcm_loop_filter_disabled,
        ) = (0, 0, 0, 0, false);
        if pcm_enabled {
            pcm_sample_bit_depth_luma_minus1 = bits.bits(4)? as u8;
            pcm_sample_bit_depth_chroma_minus1 = bits.bits(4)? as u8;
            log2_min_pcm_cb_size_minus3 = bits.ue_max(2)? as u8;
            log2_diff_max_min_pcm_cb_size = bits.ue_max(2)? as u8;
            pcm_loop_filter_disabled = bits.flag()?;
        }
        let num_st_rps = bits.ue_max(64)? as usize;
        let mut st_rps = Vec::with_capacity(num_st_rps);
        for idx in 0..num_st_rps {
            let rps = parse_st_rps(&mut bits, &st_rps, idx, num_st_rps)?;
            st_rps.push(rps);
        }
        let long_term_ref_pics_present = bits.flag()?;
        let mut num_long_term_ref_pics_sps = 0u8;
        if long_term_ref_pics_present {
            num_long_term_ref_pics_sps = bits.ue_max(32)? as u8;
            let poc_bits = log2_max_poc_lsb_minus4 + 4;
            for _ in 0..num_long_term_ref_pics_sps {
                let _ = bits.bits(poc_bits)?;
                let _ = bits.flag()?;
            }
        }
        let sps_temporal_mvp_enabled = bits.flag()?;
        let strong_intra_smoothing_enabled = bits.flag()?;
        let colour = if bits.flag()? {
            read_hevc_vui_colour(&mut bits)?
        } else {
            Colour::UNTAGGED
        };
        Ok(Self {
            id,
            chroma_format_idc,
            width,
            height,
            crop,
            bit_depth_luma_minus8,
            bit_depth_chroma_minus8,
            log2_max_poc_lsb_minus4,
            sps_max_dec_pic_buffering_minus1,
            log2_min_cb_size_minus3,
            log2_diff_max_min_cb_size,
            log2_min_tb_size_minus2,
            log2_diff_max_min_tb_size,
            max_transform_hierarchy_depth_inter,
            max_transform_hierarchy_depth_intra,
            scaling_list_enabled,
            amp_enabled,
            sao_enabled,
            pcm_enabled,
            pcm_sample_bit_depth_luma_minus1,
            pcm_sample_bit_depth_chroma_minus1,
            log2_min_pcm_cb_size_minus3,
            log2_diff_max_min_pcm_cb_size,
            pcm_loop_filter_disabled,
            st_rps,
            long_term_ref_pics_present,
            num_long_term_ref_pics_sps,
            sps_temporal_mvp_enabled,
            strong_intra_smoothing_enabled,
            colour,
        })
    }
}

fn skip_profile_tier_level(
    bits: &mut BitReader<'_>,
    max_sub_layers_minus1: usize,
) -> Result<(), StreamError> {
    bits.skip(88)?; // general_profile_space..general_reserved_zero_44bits
    let _level_idc = bits.bits(8)?;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub_layers_minus1 {
        sub_profile[i] = bits.flag()?;
        sub_level[i] = bits.flag()?;
    }
    if max_sub_layers_minus1 > 0 {
        bits.skip((8 - max_sub_layers_minus1) * 2)?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile[i] {
            bits.skip(88)?;
        }
        if sub_level[i] {
            bits.skip(8)?;
        }
    }
    Ok(())
}

fn parse_st_rps(
    bits: &mut BitReader<'_>,
    existing: &[ShortTermRps],
    st_rps_idx: usize,
    num_st_rps: usize,
) -> Result<ShortTermRps, StreamError> {
    let inter_pred = if st_rps_idx != 0 { bits.flag()? } else { false };
    if inter_pred {
        let delta_idx_minus1 = if st_rps_idx == num_st_rps {
            bits.ue_max(st_rps_idx as u32 - 1)? as usize
        } else {
            0
        };
        let ref_idx = st_rps_idx - 1 - delta_idx_minus1;
        let ref_rps = existing
            .get(ref_idx)
            .ok_or(StreamError::NeedsKeyFrame("bad HEVC RPS reference"))?;
        let delta_rps_sign = bits.flag()?;
        let abs_delta_rps_minus1 = bits.ue_max(32767)? as i32;
        let delta_rps = (1 - 2 * i32::from(delta_rps_sign)) * (abs_delta_rps_minus1 + 1);
        let ref_total = ref_rps.num_negative_pics + ref_rps.num_positive_pics;
        let mut neg = Vec::new();
        let mut pos = Vec::new();
        for base_poc in ref_rps
            .delta_poc
            .iter()
            .copied()
            .take(ref_total)
            .chain(std::iter::once(0))
        {
            let used = bits.flag()?;
            let use_delta = if !used { bits.flag()? } else { true };
            if use_delta {
                let d_poc = base_poc + delta_rps;
                if d_poc < 0 {
                    neg.push((d_poc, used));
                } else {
                    pos.push((d_poc, used));
                }
            }
        }
        neg.sort_by_key(|a| std::cmp::Reverse(a.0));
        pos.sort_by_key(|a| a.0);
        let num_negative_pics = neg.len();
        let num_positive_pics = pos.len();
        let mut delta_poc = Vec::with_capacity(num_negative_pics + num_positive_pics);
        let mut used_by_curr_pic = Vec::with_capacity(num_negative_pics + num_positive_pics);
        for (d, u) in neg.into_iter().chain(pos) {
            delta_poc.push(d);
            used_by_curr_pic.push(u);
        }
        return Ok(ShortTermRps {
            num_negative_pics,
            num_positive_pics,
            delta_poc,
            used_by_curr_pic,
        });
    }
    let num_negative_pics = bits.ue_max(16)? as usize;
    let num_positive_pics = bits.ue_max(16)? as usize;
    let mut delta_poc = Vec::with_capacity(num_negative_pics + num_positive_pics);
    let mut used_by_curr_pic = Vec::with_capacity(num_negative_pics + num_positive_pics);
    let mut prev = 0i32;
    for _ in 0..num_negative_pics {
        let delta = bits.ue_max(32767)? as i32 + 1;
        prev -= delta;
        delta_poc.push(prev);
        used_by_curr_pic.push(bits.flag()?);
    }
    let mut prev = 0i32;
    for _ in 0..num_positive_pics {
        let delta = bits.ue_max(32767)? as i32 + 1;
        prev += delta;
        delta_poc.push(prev);
        used_by_curr_pic.push(bits.flag()?);
    }
    Ok(ShortTermRps {
        num_negative_pics,
        num_positive_pics,
        delta_poc,
        used_by_curr_pic,
    })
}

fn read_hevc_vui_colour(bits: &mut BitReader<'_>) -> Result<Colour, StreamError> {
    if bits.flag()? && bits.bits(8)? == 255 {
        bits.skip(32)?;
    }
    if bits.flag()? {
        let _ = bits.flag()?;
    }
    let mut colour = Colour::UNTAGGED;
    if bits.flag()? {
        let _video_format = bits.bits(3)?;
        colour.full_range = bits.flag()?;
        if bits.flag()? {
            colour.primaries = bits.bits(8)? as u8;
            colour.transfer = bits.bits(8)? as u8;
            colour.matrix = bits.bits(8)? as u8;
        }
    }
    Ok(colour)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HevcPps {
    pub id: u8,
    pub sps_id: u8,
    pub dependent_slice_segments_enabled: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u8,
    pub sign_data_hiding_enabled: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub init_qp_minus26: i8,
    pub constrained_intra_pred: bool,
    pub transform_skip_enabled: bool,
    pub cu_qp_delta_enabled: bool,
    pub diff_cu_qp_delta_depth: u8,
    pub cb_qp_offset: i8,
    pub cr_qp_offset: i8,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass_enabled: bool,
    pub tiles_enabled: bool,
    pub entropy_coding_sync_enabled: bool,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub uniform_spacing: bool,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub loop_filter_across_tiles_enabled: bool,
    pub loop_filter_across_slices_enabled: bool,
    pub deblocking_filter_override_enabled: bool,
    pub deblocking_filter_disabled: bool,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level_minus2: u8,
    pub slice_segment_header_extension_present: bool,
}

impl HevcPps {
    pub(crate) fn parse(unit: &[u8]) -> Result<Self, StreamError> {
        if unit.len() < 3 {
            return Err(StreamError::NeedsKeyFrame("HEVC PPS is truncated"));
        }
        let mut bits = BitReader::new(unit);
        bits.skip(16)?;
        let id = bits.ue_max(63)? as u8;
        let sps_id = bits.ue_max(15)? as u8;
        let dependent_slice_segments_enabled = bits.flag()?;
        let output_flag_present = bits.flag()?;
        let num_extra_slice_header_bits = bits.bits(3)? as u8;
        let sign_data_hiding_enabled = bits.flag()?;
        let cabac_init_present = bits.flag()?;
        let num_ref_idx_l0_default_active_minus1 = bits.ue_max(14)? as u8;
        let num_ref_idx_l1_default_active_minus1 = bits.ue_max(14)? as u8;
        let init_qp_minus26 = bits.se()?.clamp(-26, 25) as i8;
        let constrained_intra_pred = bits.flag()?;
        let transform_skip_enabled = bits.flag()?;
        let cu_qp_delta_enabled = bits.flag()?;
        let diff_cu_qp_delta_depth = if cu_qp_delta_enabled {
            bits.ue_max(3)? as u8
        } else {
            0
        };
        let cb_qp_offset = bits.se()?.clamp(-12, 12) as i8;
        let cr_qp_offset = bits.se()?.clamp(-12, 12) as i8;
        let slice_chroma_qp_offsets_present = bits.flag()?;
        let weighted_pred = bits.flag()?;
        let weighted_bipred = bits.flag()?;
        let transquant_bypass_enabled = bits.flag()?;
        let tiles_enabled = bits.flag()?;
        let entropy_coding_sync_enabled = bits.flag()?;
        let mut num_tile_columns_minus1 = 0u8;
        let mut num_tile_rows_minus1 = 0u8;
        let mut uniform_spacing = true;
        let mut column_width_minus1 = [0u16; 19];
        let mut row_height_minus1 = [0u16; 21];
        let mut loop_filter_across_tiles_enabled = true;
        if tiles_enabled {
            num_tile_columns_minus1 = bits.ue_max(19)? as u8;
            num_tile_rows_minus1 = bits.ue_max(21)? as u8;
            uniform_spacing = bits.flag()?;
            if !uniform_spacing {
                for w in column_width_minus1
                    .iter_mut()
                    .take(usize::from(num_tile_columns_minus1))
                {
                    *w = bits.ue_max(u16::MAX as u32)? as u16;
                }
                for h in row_height_minus1
                    .iter_mut()
                    .take(usize::from(num_tile_rows_minus1))
                {
                    *h = bits.ue_max(u16::MAX as u32)? as u16;
                }
            }
            loop_filter_across_tiles_enabled = bits.flag()?;
        }
        let loop_filter_across_slices_enabled = bits.flag()?;
        let mut deblocking_filter_override_enabled = false;
        let mut deblocking_filter_disabled = false;
        let mut beta_offset_div2 = 0i8;
        let mut tc_offset_div2 = 0i8;
        if bits.flag()? {
            deblocking_filter_override_enabled = bits.flag()?;
            deblocking_filter_disabled = bits.flag()?;
            if !deblocking_filter_disabled {
                beta_offset_div2 = bits.se()?.clamp(-6, 6) as i8;
                tc_offset_div2 = bits.se()?.clamp(-6, 6) as i8;
            }
        }
        if bits.flag()? {
            return Err(StreamError::Unsupported("HEVC PPS custom scaling lists"));
        }
        let lists_modification_present = bits.flag()?;
        let log2_parallel_merge_level_minus2 = bits.ue_max(4)? as u8;
        let slice_segment_header_extension_present = bits.flag()?;
        Ok(Self {
            id,
            sps_id,
            dependent_slice_segments_enabled,
            output_flag_present,
            num_extra_slice_header_bits,
            sign_data_hiding_enabled,
            cabac_init_present,
            num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1,
            init_qp_minus26,
            constrained_intra_pred,
            transform_skip_enabled,
            cu_qp_delta_enabled,
            diff_cu_qp_delta_depth,
            cb_qp_offset,
            cr_qp_offset,
            slice_chroma_qp_offsets_present,
            weighted_pred,
            weighted_bipred,
            transquant_bypass_enabled,
            tiles_enabled,
            entropy_coding_sync_enabled,
            num_tile_columns_minus1,
            num_tile_rows_minus1,
            uniform_spacing,
            column_width_minus1,
            row_height_minus1,
            loop_filter_across_tiles_enabled,
            loop_filter_across_slices_enabled,
            deblocking_filter_override_enabled,
            deblocking_filter_disabled,
            beta_offset_div2,
            tc_offset_div2,
            lists_modification_present,
            log2_parallel_merge_level_minus2,
            slice_segment_header_extension_present,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct HevcSliceHeader {
    pub dependent_slice_segment: bool,
    pub slice_segment_address: u32,
    pub slice_type: u8,
    pub pic_order_cnt_lsb: u32,
    pub st_rps: Option<ShortTermRps>,
    pub st_rps_bits: u32,
    pub slice_sao_luma_flag: bool,
    pub slice_sao_chroma_flag: bool,
    pub slice_temporal_mvp_enabled: bool,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub cabac_init_flag: bool,
    pub mvd_l1_zero_flag: bool,
    pub collocated_from_l0_flag: bool,
    pub collocated_ref_idx: u8,
    pub five_minus_max_num_merge_cand: u8,
    pub slice_qp_delta: i8,
    pub slice_cb_qp_offset: i8,
    pub slice_cr_qp_offset: i8,
    pub slice_deblocking_filter_disabled: bool,
    pub slice_beta_offset_div2: i8,
    pub slice_tc_offset_div2: i8,
    pub slice_loop_filter_across_slices_enabled: bool,
    pub slice_data_byte_offset: u32,
    pub slice_data_num_emu_prevn_bytes: u32,
}

impl HevcSliceHeader {
    pub(crate) fn parse(
        unit: &[u8],
        sps: &HevcSps,
        pps: &HevcPps,
        prev_independent: Option<&HevcSliceHeader>,
    ) -> Result<Self, StreamError> {
        let kind = nal_type(unit);
        let is_irap = (16..=23).contains(&kind);
        let is_idr = matches!(kind, NAL_IDR_W_RADL | NAL_IDR_N_LP);
        let mut bits = BitReader::new(unit);
        bits.skip(16)?;
        let first_slice_segment_in_pic = bits.flag()?;
        if is_irap {
            let _no_output_of_prior_pics = bits.flag()?;
        }
        let _pps_id = bits.ue_max(63)? as u8;
        let dependent_slice_segment =
            !first_slice_segment_in_pic && pps.dependent_slice_segments_enabled && bits.flag()?;
        let slice_segment_address = if !first_slice_segment_in_pic {
            let ctu_count = sps.ctu_count();
            let addr_bits = (32 - ctu_count.saturating_sub(1).leading_zeros()) as u8;
            if addr_bits > 0 {
                bits.bits(addr_bits)?
            } else {
                0
            }
        } else {
            0
        };
        if dependent_slice_segment {
            let prev = prev_independent.ok_or(StreamError::NeedsKeyFrame(
                "HEVC dependent slice without preceding independent slice",
            ))?;
            // byte_alignment(): alignment_bit_equal_to_one followed by 0s to byte boundary.
            let _ = bits.flag()?;
            bits.byte_align()?;
            return Ok(Self {
                dependent_slice_segment: true,
                slice_segment_address,
                slice_data_byte_offset: bits.raw_byte_position() as u32,
                slice_data_num_emu_prevn_bytes: bits.emu_prev_skipped(),
                ..prev.clone()
            });
        }
        bits.skip(usize::from(pps.num_extra_slice_header_bits))?;
        let slice_type = bits.ue_max(2)? as u8;
        if pps.output_flag_present {
            let _ = bits.flag()?;
        }
        let mut pic_order_cnt_lsb = 0u32;
        let mut st_rps = None;
        let mut st_rps_bits = 0u32;
        let mut slice_temporal_mvp_enabled = false;
        if !is_idr {
            pic_order_cnt_lsb = bits.bits(sps.log2_max_poc_lsb_minus4 + 4)?;
            let from_sps = bits.flag()?;
            if !from_sps {
                let rps_start = bits.position();
                let rps = parse_st_rps(&mut bits, &sps.st_rps, sps.st_rps.len(), sps.st_rps.len())?;
                st_rps_bits = (bits.position() - rps_start) as u32;
                st_rps = Some(rps);
            } else {
                let idx = if sps.st_rps.len() > 1 {
                    let b = (32 - (sps.st_rps.len() as u32 - 1).leading_zeros()) as u8;
                    bits.bits(b)? as usize
                } else {
                    0
                };
                st_rps = sps.st_rps.get(idx).cloned();
            }
            if sps.long_term_ref_pics_present {
                let num_lt_sps = if sps.num_long_term_ref_pics_sps > 0 {
                    bits.ue_max(u32::from(sps.num_long_term_ref_pics_sps))?
                } else {
                    0
                };
                let num_lt_pics = bits.ue_max(16)?;
                if num_lt_sps > 0 || num_lt_pics > 0 {
                    return Err(StreamError::Unsupported(
                        "HEVC long-term references in slice",
                    ));
                }
            }
            if sps.sps_temporal_mvp_enabled {
                slice_temporal_mvp_enabled = bits.flag()?;
            }
        }
        let mut slice_sao_luma_flag = false;
        let mut slice_sao_chroma_flag = false;
        if sps.sao_enabled {
            slice_sao_luma_flag = bits.flag()?;
            slice_sao_chroma_flag = bits.flag()?;
        }
        let mut num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
        let mut num_ref_idx_l1_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
        let mut cabac_init_flag = false;
        let mut mvd_l1_zero_flag = false;
        let mut collocated_from_l0_flag = true;
        let mut collocated_ref_idx = 0u8;
        let mut five_minus_max_num_merge_cand = 0u8;
        let num_pic_total_curr = st_rps
            .as_ref()
            .map_or(0, |rps| rps.used_by_curr_pic.iter().filter(|&&u| u).count());
        if slice_type != SLICE_I {
            if bits.flag()? {
                num_ref_idx_l0_active_minus1 = bits.ue_max(14)? as u8;
                if slice_type == SLICE_B {
                    num_ref_idx_l1_active_minus1 = bits.ue_max(14)? as u8;
                }
            }
            if pps.lists_modification_present && num_pic_total_curr > 1 {
                let _l0_mod = bits.flag()?;
                if _l0_mod {
                    return Err(StreamError::Unsupported("HEVC ref_pic_list_modification"));
                }
                if slice_type == SLICE_B && bits.flag()? {
                    return Err(StreamError::Unsupported("HEVC ref_pic_list_modification"));
                }
            }
            if slice_type == SLICE_B {
                mvd_l1_zero_flag = bits.flag()?;
            }
            if pps.cabac_init_present {
                cabac_init_flag = bits.flag()?;
            }
            if slice_temporal_mvp_enabled {
                if slice_type == SLICE_B {
                    collocated_from_l0_flag = bits.flag()?;
                }
                let active = if collocated_from_l0_flag {
                    num_ref_idx_l0_active_minus1
                } else {
                    num_ref_idx_l1_active_minus1
                };
                if active > 0 {
                    collocated_ref_idx = bits.ue_max(u32::from(active))? as u8;
                }
            }
            if (pps.weighted_pred && slice_type == SLICE_P)
                || (pps.weighted_bipred && slice_type == SLICE_B)
            {
                return Err(StreamError::Unsupported("HEVC weighted prediction"));
            }
            five_minus_max_num_merge_cand = bits.ue_max(4)? as u8;
        }
        let slice_qp_delta = bits.se()?.clamp(-51, 51) as i8;
        let (mut slice_cb_qp_offset, mut slice_cr_qp_offset) = (0i8, 0i8);
        if pps.slice_chroma_qp_offsets_present {
            slice_cb_qp_offset = bits.se()?.clamp(-12, 12) as i8;
            slice_cr_qp_offset = bits.se()?.clamp(-12, 12) as i8;
        }
        let mut slice_deblocking_filter_disabled = pps.deblocking_filter_disabled;
        let mut slice_beta_offset_div2 = pps.beta_offset_div2;
        let mut slice_tc_offset_div2 = pps.tc_offset_div2;
        let mut deblocking_override = false;
        if pps.deblocking_filter_override_enabled {
            deblocking_override = bits.flag()?;
            if deblocking_override {
                slice_deblocking_filter_disabled = bits.flag()?;
                if !slice_deblocking_filter_disabled {
                    slice_beta_offset_div2 = bits.se()?.clamp(-6, 6) as i8;
                    slice_tc_offset_div2 = bits.se()?.clamp(-6, 6) as i8;
                }
            }
        }
        let slice_loop_filter_across_slices_enabled = if pps.loop_filter_across_slices_enabled
            && (slice_sao_luma_flag || slice_sao_chroma_flag || !slice_deblocking_filter_disabled)
        {
            bits.flag()?
        } else {
            pps.loop_filter_across_slices_enabled
        };
        if pps.tiles_enabled || pps.entropy_coding_sync_enabled {
            let num_entry_points = bits.ue_max(1024)? as usize;
            if num_entry_points > 0 {
                let offset_len_minus1 = bits.ue_max(31)? as u8;
                bits.skip(num_entry_points * usize::from(offset_len_minus1 + 1))?;
            }
        }
        if pps.slice_segment_header_extension_present {
            let ext_len = bits.ue_max(256)? as usize;
            bits.skip(ext_len * 8)?;
        }
        let _ = deblocking_override;
        // byte_alignment(): alignment_bit_equal_to_one followed by 0s to byte boundary.
        let _ = bits.flag()?;
        bits.byte_align()?;
        Ok(Self {
            dependent_slice_segment,
            slice_segment_address,
            slice_type,
            pic_order_cnt_lsb,
            st_rps,
            st_rps_bits,
            slice_sao_luma_flag,
            slice_sao_chroma_flag,
            slice_temporal_mvp_enabled,
            num_ref_idx_l0_active_minus1,
            num_ref_idx_l1_active_minus1,
            cabac_init_flag,
            mvd_l1_zero_flag,
            collocated_from_l0_flag,
            collocated_ref_idx,
            five_minus_max_num_merge_cand,
            slice_qp_delta,
            slice_cb_qp_offset,
            slice_cr_qp_offset,
            slice_deblocking_filter_disabled,
            slice_beta_offset_div2,
            slice_tc_offset_div2,
            slice_loop_filter_across_slices_enabled,
            slice_data_byte_offset: bits.raw_byte_position() as u32,
            slice_data_num_emu_prevn_bytes: bits.emu_prev_skipped(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HevcDecodeSequence {
    pub width: u32,
    pub height: u32,
    pub slots: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HevcReference {
    pub slot: usize,
    pub poc: i32,
    pub rps_flags: u32,
}

pub(crate) struct HevcSlicePlan<'a> {
    pub header: HevcSliceHeader,
    pub unit: &'a [u8],
    pub ref_pic_list: [[u8; 15]; 2],
}

pub(crate) struct HevcPicturePlan<'a> {
    pub sequence: HevcDecodeSequence,
    pub is_new_sequence: bool,
    pub sps: HevcSps,
    pub pps: HevcPps,
    pub slot: usize,
    pub poc: i32,
    pub is_idr: bool,
    pub is_irap: bool,
    pub is_intra: bool,
    pub references: Vec<HevcReference>,
    pub slices: Vec<HevcSlicePlan<'a>>,
    pub st_rps_bits: u32,
}

/// Decoder state machine for HEVC Main 4:2:0 Annex-B streams.
#[derive(Default)]
pub(crate) struct HevcStreamState {
    sps: Vec<HevcSps>,
    pps: Vec<HevcPps>,
    open: Option<HevcDecodeSequence>,
    dpb: Vec<(usize, i32)>,
    prev_tid0_poc_msb: i32,
    prev_tid0_poc_lsb: u32,
    synced: bool,
}

impl HevcStreamState {
    pub(crate) fn reset(&mut self) {
        self.dpb.clear();
        self.prev_tid0_poc_msb = 0;
        self.prev_tid0_poc_lsb = 0;
        self.synced = false;
    }

    #[cfg(test)]
    pub(crate) fn plan<'a>(
        &mut self,
        access_unit: &'a [u8],
    ) -> Result<Option<HevcPicturePlan<'a>>, StreamError> {
        let res = self.plan_excluding_inner(access_unit, 0, 0);
        if res.is_err() {
            self.reset();
        }
        res
    }

    pub(crate) fn plan_excluding<'a>(
        &mut self,
        access_unit: &'a [u8],
        pinned_mask: u64,
        extra_slots: usize,
    ) -> Result<Option<HevcPicturePlan<'a>>, StreamError> {
        let res = self.plan_excluding_inner(access_unit, pinned_mask, extra_slots);
        if res.is_err() && pinned_mask == 0 {
            self.reset();
        }
        res
    }

    fn plan_excluding_inner<'a>(
        &mut self,
        access_unit: &'a [u8],
        pinned_mask: u64,
        extra_slots: usize,
    ) -> Result<Option<HevcPicturePlan<'a>>, StreamError> {
        let mut slice_units = Vec::new();
        for unit in annexb::units(access_unit) {
            match nal_type(unit) {
                NAL_SPS => {
                    let parsed = HevcSps::parse(unit)?;
                    self.sps.retain(|s| s.id != parsed.id);
                    self.sps.push(parsed);
                }
                NAL_PPS => {
                    let parsed = HevcPps::parse(unit)?;
                    self.pps.retain(|p| p.id != parsed.id);
                    self.pps.push(parsed);
                }
                kind if kind <= 21 => slice_units.push(unit),
                _ => {}
            }
        }
        if slice_units.is_empty() {
            return Ok(None);
        }
        let first_kind = nal_type(slice_units[0]);
        let is_idr = matches!(first_kind, NAL_IDR_W_RADL | NAL_IDR_N_LP);
        let is_irap = (16..=23).contains(&first_kind);
        if !self.synced && !is_irap {
            return Err(StreamError::NeedsKeyFrame(
                "waiting for an HEVC IRAP/IDR key frame",
            ));
        }
        // Peek pps_id from the first slice header.
        let pps_id = {
            let mut b = BitReader::new(slice_units[0]);
            b.skip(16)?;
            let _first = b.flag()?;
            if is_irap {
                let _no_out = b.flag()?;
            }
            b.ue_max(63)? as u8
        };
        let mut pps = self
            .pps
            .iter()
            .find(|p| p.id == pps_id)
            .cloned()
            .ok_or(StreamError::NeedsKeyFrame("HEVC PPS not received yet"))?;
        let sps = self
            .sps
            .iter()
            .find(|s| s.id == pps.sps_id)
            .cloned()
            .ok_or(StreamError::NeedsKeyFrame("HEVC SPS not received yet"))?;
        if pps.tiles_enabled && pps.uniform_spacing {
            let ctu = 1u32 << (sps.log2_min_cb_size_minus3 + 3 + sps.log2_diff_max_min_cb_size);
            let pic_w = sps.width.div_ceil(ctu);
            let pic_h = sps.height.div_ceil(ctu);
            let cols = u32::from(pps.num_tile_columns_minus1) + 1;
            let rows = u32::from(pps.num_tile_rows_minus1) + 1;
            for i in 0..usize::from(pps.num_tile_columns_minus1).min(pps.column_width_minus1.len())
            {
                let idx = i as u32;
                let w = ((idx + 1) * pic_w) / cols - (idx * pic_w) / cols;
                pps.column_width_minus1[i] = w.saturating_sub(1) as u16;
            }
            for i in 0..usize::from(pps.num_tile_rows_minus1).min(pps.row_height_minus1.len()) {
                let idx = i as u32;
                let h = ((idx + 1) * pic_h) / rows - (idx * pic_h) / rows;
                pps.row_height_minus1[i] = h.saturating_sub(1) as u16;
            }
        }

        let mut headers = Vec::with_capacity(slice_units.len());
        let mut last_independent: Option<HevcSliceHeader> = None;
        for &unit in &slice_units {
            let parsed = HevcSliceHeader::parse(unit, &sps, &pps, last_independent.as_ref())?;
            if !parsed.dependent_slice_segment {
                last_independent = Some(parsed.clone());
            }
            headers.push(parsed);
        }
        let slots = (usize::from(sps.sps_max_dec_pic_buffering_minus1) + 2).clamp(3, 18);
        let sequence = HevcDecodeSequence {
            width: sps.width,
            height: sps.height,
            slots,
        };
        let is_new_sequence = self.open.as_ref() != Some(&sequence);
        if is_new_sequence && !is_irap {
            return Err(StreamError::NeedsKeyFrame(
                "HEVC sequence parameters changed without an IRAP key frame",
            ));
        }

        let first = &headers[0];
        let is_intra = headers.iter().all(|h| h.slice_type == SLICE_I);
        let max_poc_lsb = 1u32 << (sps.log2_max_poc_lsb_minus4 + 4);
        let poc = if is_idr {
            0
        } else {
            let (prev_msb, prev_lsb) = if is_new_sequence {
                (0, 0)
            } else {
                (self.prev_tid0_poc_msb, self.prev_tid0_poc_lsb)
            };
            let lsb = first.pic_order_cnt_lsb;
            let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_poc_lsb / 2 {
                prev_msb + max_poc_lsb as i32
            } else if lsb > prev_lsb && lsb - prev_lsb > max_poc_lsb / 2 {
                prev_msb - max_poc_lsb as i32
            } else {
                prev_msb
            };
            msb + lsb as i32
        };

        // Build ReferenceFrames[15] and RefPicList[2][15] from active RPS (H.265 §8.3.4).
        // Never reference DPB slots from a prior sequence whose surface pool will be replaced.
        const RPS_ST_CURR_BEFORE: u32 = 0x10;
        const RPS_ST_CURR_AFTER: u32 = 0x20;
        let active_dpb: &[(usize, i32)] = if is_idr || is_new_sequence {
            &[]
        } else {
            &self.dpb
        };
        let mut references = Vec::new();
        let mut st_curr_before = Vec::new();
        let mut st_curr_after = Vec::new();
        if !is_idr {
            if let Some(rps) = &first.st_rps {
                for (i, (&delta, &used)) in
                    rps.delta_poc.iter().zip(&rps.used_by_curr_pic).enumerate()
                {
                    let ref_poc = poc + delta;
                    let Some(&(slot, _)) = active_dpb.iter().find(|&&(_, p)| p == ref_poc) else {
                        if used {
                            return Err(StreamError::NeedsKeyFrame(
                                "HEVC reference picture missing from DPB",
                            ));
                        }
                        continue;
                    };
                    if references.len() < 15 {
                        let flag = if !used {
                            0
                        } else if i < rps.num_negative_pics {
                            RPS_ST_CURR_BEFORE
                        } else {
                            RPS_ST_CURR_AFTER
                        };
                        let idx = references.len() as u8;
                        references.push(HevcReference {
                            slot,
                            poc: ref_poc,
                            rps_flags: flag,
                        });
                        if used {
                            if i < rps.num_negative_pics {
                                st_curr_before.push(idx);
                            } else {
                                st_curr_after.push(idx);
                            }
                        }
                    }
                }
            }
        }
        let l0_indices: Vec<u8> = st_curr_before
            .iter()
            .chain(st_curr_after.iter())
            .copied()
            .collect();
        let l1_indices: Vec<u8> = st_curr_after
            .iter()
            .chain(st_curr_before.iter())
            .copied()
            .collect();
        let total_slots = slots + if is_new_sequence { 0 } else { extra_slots };
        let pinned = if is_new_sequence { 0 } else { pinned_mask };
        let slot = (0..total_slots)
            .find(|&s| {
                (s >= 64 || (pinned & (1u64 << s)) == 0) && !references.iter().any(|r| r.slot == s)
            })
            .ok_or(StreamError::NeedsKeyFrame(
                "no free HEVC decode surface slot",
            ))?;

        let mut slices = Vec::with_capacity(slice_units.len());
        let st_rps_bits = first.st_rps_bits;
        for (unit, header) in slice_units.into_iter().zip(headers) {
            let mut ref_pic_list = [[0xffu8; 15]; 2];
            if header.slice_type != SLICE_I {
                if l0_indices.is_empty() {
                    return Err(StreamError::NeedsKeyFrame(
                        "HEVC inter slice has no active L0 reference",
                    ));
                }
                let count = usize::from(header.num_ref_idx_l0_active_minus1) + 1;
                for (i, dst) in ref_pic_list[0].iter_mut().take(count).enumerate() {
                    *dst = l0_indices[i % l0_indices.len()];
                }
            }
            if header.slice_type == SLICE_B {
                if l1_indices.is_empty() {
                    return Err(StreamError::NeedsKeyFrame(
                        "HEVC B slice has no active L1 reference",
                    ));
                }
                let count = usize::from(header.num_ref_idx_l1_active_minus1) + 1;
                for (i, dst) in ref_pic_list[1].iter_mut().take(count).enumerate() {
                    *dst = l1_indices[i % l1_indices.len()];
                }
            }
            slices.push(HevcSlicePlan {
                header,
                unit,
                ref_pic_list,
            });
        }

        Ok(Some(HevcPicturePlan {
            sequence,
            is_new_sequence,
            sps,
            pps,
            slot,
            poc,
            is_idr,
            is_irap,
            is_intra,
            references,
            slices,
            st_rps_bits,
        }))
    }

    pub(crate) fn commit(&mut self, plan: HevcPicturePlan<'_>) {
        if plan.is_new_sequence || plan.is_idr {
            self.dpb.clear();
        }
        self.open = Some(plan.sequence);
        self.synced = true;
        let max_poc_lsb = 1u32 << (plan.sps.log2_max_poc_lsb_minus4 + 4);
        let lsb = (plan.poc.rem_euclid(max_poc_lsb as i32)) as u32;
        self.prev_tid0_poc_lsb = lsb;
        self.prev_tid0_poc_msb = plan.poc - lsb as i32;
        // Retain only pictures still in RPS plus the newly decoded picture.
        let keep: Vec<usize> = plan.references.iter().map(|r| r.slot).collect();
        self.dpb.retain(|(s, _)| keep.contains(s));
        self.dpb.retain(|(s, _)| *s != plan.slot);
        self.dpb.push((plan.slot, plan.poc));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::escape;

    /// HEVC encoder SPS and PPS round-trip cleanly through our HEVC decoder parsers, preserving
    /// display cropping, multi-ref buffering, and BT.709 / sRGB colour metadata.
    #[test]
    fn hevc_encoder_headers_round_trip_through_decoder_parsers() {
        let seq = HevcEncoderSequence {
            level_idc: 120,
            width: 1920,
            height: 1080,
            max_num_ref_frames: 4,
        };
        let vps = write_vps(&seq);
        assert_eq!(nal_type(&vps), NAL_VPS);
        let sps_raw = write_sps(&seq);
        assert_eq!(nal_type(&sps_raw), NAL_SPS);
        let pps_raw = write_pps(seq.max_num_ref_frames);
        assert_eq!(nal_type(&pps_raw), NAL_PPS);

        let sps = HevcSps::parse(&escape(&sps_raw)).unwrap();
        assert_eq!(sps.display_size(), (1920, 1080));
        assert_eq!(sps.width, 1920);
        assert_eq!(sps.height, 1084 - 4 + 8 - 8); // 1080 -> coded 1080 (already multiple of 8)
        assert_eq!(sps.sps_max_dec_pic_buffering_minus1, 4);
        assert_eq!(
            sps.colour,
            Colour {
                full_range: false,
                matrix: 1,
                primaries: 1,
                transfer: 13,
            }
        );

        let pps = HevcPps::parse(&escape(&pps_raw)).unwrap();
        assert_eq!(pps.num_ref_idx_l0_default_active_minus1, 3);
        assert!(pps.cu_qp_delta_enabled);

        // Non-multiple-of-8 height (e.g. 1082 -> coded 1088, cropped by 6 bottom pixels).
        let odd = HevcEncoderSequence {
            level_idc: 120,
            width: 1920,
            height: 1082,
            max_num_ref_frames: 2,
        };
        let sps_odd = HevcSps::parse(&escape(&write_sps(&odd))).unwrap();
        assert_eq!((sps_odd.width, sps_odd.height), (1920, 1088));
        assert_eq!(sps_odd.display_size(), (1920, 1082));
    }

    /// HEVC encoder planner maintains multi-ref DPB slots and recovers via RPI without an IDR
    /// whenever an acknowledged reference survives.
    #[test]
    fn hevc_planner_supports_multi_ref_and_rpi_recovery() {
        let settings = EncoderSettings {
            bitrate_bps: 6_000_000,
            fps: 60,
            max_qp: 36,
            intra_period: None,
        };
        let mut planner = HevcPlanner::new(&settings, true, 4).unwrap();
        let f0 = planner.plan_tagged(1920, 1080, 100).unwrap();
        assert!(f0.idr && f0.recovery && f0.parameter_sets.is_some() && f0.references.is_empty());
        let f1 = planner.plan_tagged(1920, 1080, 200).unwrap();
        let _f2 = planner.plan_tagged(1920, 1080, 300).unwrap();
        assert!(!f1.idr && !f1.recovery && f1.references.len() == 1);

        assert!(planner.invalidate_after(200));
        let rec = planner.plan_tagged(1920, 1080, 400).unwrap();
        assert!(!rec.idr && rec.recovery);
        assert_eq!(rec.references[0].capture_us, 200);

        // Idle refresh reusing capture_us = 400 aliases the earlier frame at 400, so invalidating
        // after 400 drops both aliased entries and falls back to the earlier unaliased ref (200).
        let idle = planner.plan_tagged(1920, 1080, 400).unwrap();
        assert!(!idle.idr && !idle.recovery);
        assert!(planner.invalidate_after(400));
        let rec_alias = planner.plan_tagged(1920, 1080, 450).unwrap();
        assert!(!rec_alias.idr && rec_alias.recovery);
        assert_eq!(rec_alias.references[0].capture_us, 200);

        assert!(!planner.invalidate_after(50));
        let key = planner.plan_tagged(1920, 1080, 500).unwrap();
        assert!(key.idr && key.recovery);
    }

    /// Invalidating after T1 after encoding T2 must not unwind `max_capture_us` downward to T1:
    /// an idle recovery re-encoding T2 stays aliased so a late feedback for T2 cannot treat the
    /// unreceived recovery frame as acknowledged.
    #[test]
    fn hevc_planner_keeps_max_capture_us_monotonic_across_invalidation() {
        let settings = EncoderSettings {
            bitrate_bps: 6_000_000,
            fps: 60,
            max_qp: 36,
            intra_period: None,
        };
        let mut planner = HevcPlanner::new(&settings, true, 4).unwrap();
        let _f1 = planner.plan_tagged(1920, 1080, 100).unwrap();
        let _f2 = planner.plan_tagged(1920, 1080, 200).unwrap();

        assert!(planner.invalidate_after(100));
        let rec_idle = planner.plan_tagged(1920, 1080, 200).unwrap();
        assert!(!rec_idle.idr && rec_idle.recovery);
        assert_eq!(rec_idle.references[0].capture_us, 100);

        // Late feedback for frame 2 (T2=200) must drop the aliased recovery frame at T2 and fall
        // back to the earlier unaliased reference at T1=100.
        assert!(planner.invalidate_after(200));
        let next = planner.plan_tagged(1920, 1080, 300).unwrap();
        assert!(!next.idr && next.recovery);
        assert_eq!(next.references.len(), 1);
        assert_eq!(next.references[0].capture_us, 100);
    }

    fn annexb_au(units: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for u in units {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&escape(u));
        }
        out
    }

    fn write_test_hevc_slice(
        nal_kind: u8,
        slice_type: u8,
        poc_lsb: u32,
        neg_deltas: &[u32],
        pos_deltas: &[u32],
    ) -> Vec<u8> {
        let is_irap = (16..=23).contains(&nal_kind);
        let is_idr = matches!(nal_kind, NAL_IDR_W_RADL | NAL_IDR_N_LP);
        let mut bits = BitWriter::new();
        write_nal_header(&mut bits, nal_kind);
        bits.flag(true); // first_slice_segment_in_pic_flag
        if is_irap {
            bits.flag(false); // no_output_of_prior_pics_flag
        }
        bits.ue(0); // slice_pic_parameter_set_id
        bits.ue(u32::from(slice_type));
        if !is_idr {
            bits.bits(poc_lsb, ENCODER_LOG2_MAX_POC_LSB);
            bits.flag(false); // short_term_ref_pic_set_sps_flag = 0 (inline RPS)
            bits.ue(neg_deltas.len() as u32);
            bits.ue(pos_deltas.len() as u32);
            for &d in neg_deltas {
                bits.ue(d - 1);
                bits.flag(true);
            }
            for &d in pos_deltas {
                bits.ue(d - 1);
                bits.flag(true);
            }
        }
        if slice_type != SLICE_I {
            bits.flag(false); // num_ref_idx_active_override_flag
            if slice_type == SLICE_B {
                bits.flag(false); // mvd_l1_zero_flag
            }
            bits.ue(0); // five_minus_max_num_merge_cand
        }
        bits.se(0); // slice_qp_delta
        bits.flag(true); // slice_loop_filter_across_slices_enabled_flag
        bits.trailing(); // byte_alignment()
        bits.bits(0xaa, 8); // dummy slice payload
        bits.into_bytes()
    }

    /// Low-Delay-B (GPB) slices carry only past references (`StCurrBefore`); per H.265 §8.3.4,
    /// `RefPicList1` must fall back to `[StCurrAfter, StCurrBefore]` rather than failing empty.
    #[test]
    fn hevc_decoder_builds_cross_lists_for_low_delay_b_and_bidirectional_slices() {
        let seq = HevcEncoderSequence {
            level_idc: 120,
            width: 320,
            height: 240,
            max_num_ref_frames: 4,
        };
        let mut state = HevcStreamState::default();
        let idr = annexb_au(&[
            write_sps(&seq),
            write_pps(2),
            write_test_hevc_slice(NAL_IDR_W_RADL, SLICE_I, 0, &[], &[]),
        ]);
        let p0 = state.plan(&idr).unwrap().unwrap();
        state.commit(p0);

        // Low-Delay-B at POC=1 referencing only POC=0 (StCurrBefore): both L0 and L1 must be valid.
        let ldb = annexb_au(&[write_test_hevc_slice(NAL_TRAIL_R, SLICE_B, 1, &[1], &[])]);
        let p1 = state.plan(&ldb).unwrap().unwrap();
        assert_eq!(p1.references.len(), 1);
        assert_eq!(p1.slices[0].ref_pic_list[0][0], 0);
        assert_eq!(p1.slices[0].ref_pic_list[1][0], 0);
        state.commit(p1);

        // B-frame at POC=2 after a future anchor at POC=3: L0 = [Before, After], L1 = [After, Before].
        let p3_au = annexb_au(&[write_test_hevc_slice(NAL_TRAIL_R, SLICE_P, 3, &[2], &[])]);
        let p3 = state.plan(&p3_au).unwrap().unwrap();
        state.commit(p3);

        let b2_au = annexb_au(&[write_test_hevc_slice(NAL_TRAIL_R, SLICE_B, 2, &[1], &[1])]);
        let p2 = state.plan(&b2_au).unwrap().unwrap();
        assert_eq!(p2.references.len(), 2);
        // idx 0 is POC=1 (StCurrBefore), idx 1 is POC=3 (StCurrAfter).
        assert_eq!(p2.references[0].poc, 1);
        assert_eq!(p2.references[1].poc, 3);
        assert_eq!(p2.references[0].rps_flags, 0x10);
        assert_eq!(p2.references[1].rps_flags, 0x20);
        assert_eq!(p2.slices[0].ref_pic_list[0][0], 0);
        assert_eq!(p2.slices[0].ref_pic_list[0][1], 1);
        assert_eq!(p2.slices[0].ref_pic_list[1][0], 1);
        state.commit(p2);
    }

    /// Changing HEVC SPS geometry/buffering mid-stream without an IRAP must be refused so the
    /// decoder never indexes old DPB slots into a freshly reallocated surface pool; a CRA on a new
    /// sequence must start with an empty DPB.
    #[test]
    fn hevc_sequence_change_requires_irap_and_drops_old_dpb_slots() {
        let big = HevcEncoderSequence {
            level_idc: 120,
            width: 320,
            height: 240,
            max_num_ref_frames: 4, // 6 slots
        };
        let small = HevcEncoderSequence {
            level_idc: 93,
            width: 160,
            height: 128,
            max_num_ref_frames: 1, // 3 slots
        };
        let mut state = HevcStreamState::default();
        let idr = annexb_au(&[
            write_sps(&big),
            write_pps(4),
            write_test_hevc_slice(NAL_IDR_W_RADL, SLICE_I, 0, &[], &[]),
        ]);
        let p0 = state.plan(&idr).unwrap().unwrap();
        state.commit(p0);
        for poc in 1..=4 {
            let p_au = annexb_au(&[write_test_hevc_slice(NAL_TRAIL_R, SLICE_P, poc, &[1], &[])]);
            let plan = state.plan(&p_au).unwrap().unwrap();
            state.commit(plan);
        }

        // Mid-sequence SPS change on a non-IRAP P-slice must be rejected cleanly.
        let bad_p = annexb_au(&[
            write_sps(&small),
            write_pps(1),
            write_test_hevc_slice(NAL_TRAIL_R, SLICE_P, 5, &[1], &[]),
        ]);
        assert!(matches!(
            state.plan(&bad_p),
            Err(StreamError::NeedsKeyFrame(_))
        ));

        // Re-sync on `big`, then switch to `small` with an intra CRA (IRAP but not IDR):
        // references from the old pool must not leak into the new sequence plan.
        let resync = annexb_au(&[
            write_sps(&big),
            write_pps(4),
            write_test_hevc_slice(NAL_IDR_W_RADL, SLICE_I, 0, &[], &[]),
        ]);
        let p = state.plan(&resync).unwrap().unwrap();
        state.commit(p);

        let cra = annexb_au(&[
            write_sps(&small),
            write_pps(1),
            write_test_hevc_slice(NAL_CRA_NUT, SLICE_I, 0, &[], &[]),
        ]);
        let p_cra = state.plan(&cra).unwrap().unwrap();
        assert!(p_cra.is_new_sequence);
        assert!(p_cra.references.is_empty());
        assert_eq!(p_cra.slot, 0);
        state.commit(p_cra);
    }

    /// H.265 §7.4.3.2.1 requires `pic_width_in_luma_samples` and `pic_height_in_luma_samples` to
    /// be integer multiples of `MinCbSizeY`.
    #[test]
    fn hevc_sps_rejects_dimensions_not_divisible_by_min_cb_size() {
        let mut bits = BitWriter::new();
        write_nal_header(&mut bits, NAL_SPS);
        bits.bits(0, 4); // vps_id
        bits.bits(0, 3); // max_sub_layers_minus1
        bits.flag(true); // temporal_id_nesting
        write_profile_tier_level(&mut bits, 90);
        bits.ue(0); // sps_id
        bits.ue(1); // chroma_format_idc = 4:2:0
        bits.ue(100); // not a multiple of MinCbSizeY = 8
        bits.ue(64);
        bits.flag(false); // conformance_window_flag
        bits.ue(0); // bit_depth_luma_minus8
        bits.ue(0); // bit_depth_chroma_minus8
        bits.ue(4); // log2_max_poc_lsb_minus4
        bits.flag(false); // sub_layer_ordering
        bits.ue(1); // max_dec_pic_buffering_minus1
        bits.ue(0);
        bits.ue(0);
        bits.ue(0); // log2_min_luma_coding_block_size_minus3 => MinCbSizeY = 8
        bits.ue(2); // log2_diff_max_min_luma_coding_block_size
        bits.ue(0);
        bits.ue(2);
        bits.ue(0);
        bits.ue(0);
        bits.flag(false); // scaling_list_enabled
        bits.flag(false); // amp
        bits.flag(false); // sao
        bits.flag(false); // pcm
        bits.ue(0); // num_st_rps
        bits.flag(false); // long_term_ref_pics
        bits.flag(false); // temporal_mvp
        bits.flag(false); // strong_intra_smoothing
        bits.flag(false); // vui
        bits.flag(false); // sps_extension
        bits.trailing();
        assert!(matches!(
            HevcSps::parse(&escape(&bits.into_bytes())),
            Err(StreamError::NeedsKeyFrame(_))
        ));
    }
}
