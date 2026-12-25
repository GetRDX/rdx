//! Portable AV1 OBU headers, level selection, encoder multi-ref/RPI planner, and decoder OBU /
//! tile-group / 8-slot reference planner for VA-API.

use crate::error::{Error, StreamError};
use crate::nv12::Colour;
use crate::plan::{EncoderSettings, Rate};
use std::num::NonZeroU32;

/// AV1 OBU types (AV1 Spec §6.2.2).
pub(crate) const OBU_SEQUENCE_HEADER: u8 = 1;
pub(crate) const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub(crate) const OBU_FRAME_HEADER: u8 = 3;
pub(crate) const OBU_TILE_GROUP: u8 = 4;
pub(crate) const OBU_FRAME: u8 = 6;

/// AV1 frame types (AV1 Spec §6.8.2).
pub(crate) const KEY_FRAME: u8 = 0;
pub(crate) const INTER_FRAME: u8 = 1;
pub(crate) const INTRA_ONLY_FRAME: u8 = 2;
pub(crate) const SWITCH_FRAME: u8 = 3;

pub(crate) const NUM_REF_FRAMES: usize = 8;
pub(crate) const PRIMARY_REF_NONE: u8 = 7;

/// Maximum decoded AV1 frame width/height accepted from an untrusted bitstream.
const MAX_AV1_DIM: u32 = 8192;
/// Hard caps on untrusted temporal unit structure before submitting VA buffers.
const MAX_TILE_GROUPS_PER_FRAME: usize = 256;
const MAX_TILES_PER_FRAME: usize = 4096;
const MAX_FRAMES_PER_TU: usize = 8;

/// AV1 §5.9.11 default `loop_filter_ref_deltas` from `setup_past_independence()`.
pub(crate) const DEFAULT_LOOP_FILTER_REF_DELTAS: [i8; 8] = [1, 0, 0, 0, 0, -1, -1, -1];
/// AV1 §5.9.11 default `loop_filter_mode_deltas` from `setup_past_independence()`.
const DEFAULT_LOOP_FILTER_MODE_DELTAS: [i8; 2] = [0, 0];
/// AV1 §5.9.20 `Remap_Lr_Type[4]` mapping coded 2-bit values to `FrameRestorationType`.
const REMAP_LR_TYPE: [u16; 4] = [0, 3, 1, 2];

/// Selects the lowest AV1 Main-tier `seq_level_idx` (0..=19) for `width x height` at `fps` and
/// `bitrate_bps`, up to Level 6.3.
pub(crate) fn av1_level_idx(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Option<u8> {
    let samples = u64::from(width) * u64::from(height);
    let rate = samples * u64::from(fps);
    let kbps = bitrate_bps.div_ceil(1000);
    // (seq_level_idx, max_pic_size, max_display_rate, max_bitrate_main_kbps) from AV1 Annex A.3.
    const LEVELS: [(u8, u64, u64, u32); 11] = [
        (0, 147_456, 4_423_680, 1_500),           // 2.0
        (1, 278_784, 8_363_520, 3_000),           // 2.1
        (4, 665_856, 19_975_680, 6_000),          // 3.0
        (5, 1_065_024, 31_950_720, 10_000),       // 3.1
        (8, 2_359_296, 70_778_880, 12_000),       // 4.0
        (9, 2_359_296, 141_557_760, 20_000),      // 4.1
        (12, 8_912_896, 267_386_880, 30_000),     // 5.0
        (13, 8_912_896, 534_773_760, 40_000),     // 5.1
        (14, 8_912_896, 1_069_547_520, 60_000),   // 5.2
        (16, 35_651_584, 1_069_547_520, 60_000),  // 6.0
        (19, 35_651_584, 4_278_190_080, 160_000), // 6.3
    ];
    LEVELS
        .iter()
        .find(|&&(_, max_ps, max_dr, max_br)| samples <= max_ps && rate <= max_dr && kbps <= max_br)
        .map(|&(idx, _, _, _)| idx)
}

/// Encodes an unsigned LEB128 integer (AV1 §4.10.5).
pub(crate) fn write_leb128(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Decodes an unsigned LEB128 integer, returning `(value, bytes_consumed)`.
pub(crate) fn read_leb128(data: &[u8]) -> Result<(u64, usize), StreamError> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 {
            return Ok((value, i + 1));
        }
    }
    Err(StreamError::NeedsKeyFrame("invalid AV1 leb128"))
}

/// One OBU parsed from an AV1 temporal unit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Obu<'a> {
    pub kind: u8,
    /// Full OBU bytes (header + optional extension + size + payload).
    pub raw: &'a [u8],
    /// Payload slice inside `raw`.
    pub payload: &'a [u8],
}

/// Splits an AV1 temporal unit into its constituent OBUs.
pub(crate) fn split_obus(data: &[u8]) -> Result<Vec<Obu<'_>>, StreamError> {
    let mut obus = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let header = data[pos];
        if header & 0x80 != 0 {
            return Err(StreamError::NeedsKeyFrame("AV1 OBU forbidden bit set"));
        }
        let kind = (header >> 3) & 0x0f;
        let has_extension = (header & 0x04) != 0;
        let has_size = (header & 0x02) != 0;
        pos += 1;
        if has_extension {
            if pos >= data.len() {
                return Err(StreamError::NeedsKeyFrame("truncated AV1 OBU extension"));
            }
            pos += 1;
        }
        let payload_len = if has_size {
            let (len, consumed) = read_leb128(&data[pos..])?;
            pos += consumed;
            usize::try_from(len).map_err(|_| StreamError::NeedsKeyFrame("AV1 OBU too large"))?
        } else {
            data.len() - pos
        };
        let end = pos
            .checked_add(payload_len)
            .filter(|&e| e <= data.len())
            .ok_or(StreamError::NeedsKeyFrame("truncated AV1 OBU payload"))?;
        obus.push(Obu {
            kind,
            raw: &data[start..end],
            payload: &data[pos..end],
        });
        pos = end;
    }
    Ok(obus)
}

/// Simple MSB-first bit writer without H.264 emulation prevention (AV1 OBUs use raw bits).
#[derive(Default)]
struct RawBitWriter {
    bytes: Vec<u8>,
    used: u8,
}

impl RawBitWriter {
    fn bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            self.flag((value >> shift) & 1 == 1);
        }
    }

    fn flag(&mut self, value: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if value {
            let last = self.bytes.len() - 1;
            self.bytes[last] |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) % 8;
    }

    fn trailing_bits(&mut self) {
        self.flag(true);
        self.used = 0;
    }

    fn bit_len(&self) -> usize {
        if self.used == 0 {
            self.bytes.len() * 8
        } else {
            (self.bytes.len() - 1) * 8 + usize::from(self.used)
        }
    }
}

/// Simple MSB-first bit reader without emulation prevention (AV1 OBUs).
struct RawBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> RawBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn bits(&mut self, count: u8) -> Result<u32, StreamError> {
        let total = self.data.len() * 8;
        if self.bit_pos + usize::from(count) > total {
            return Err(StreamError::NeedsKeyFrame("AV1 header truncated"));
        }
        let mut val = 0u32;
        for _ in 0..count {
            let byte = self.data[self.bit_pos / 8];
            let bit = (byte >> (7 - (self.bit_pos % 8))) & 1;
            val = (val << 1) | u32::from(bit);
            self.bit_pos += 1;
        }
        Ok(val)
    }

    fn flag(&mut self) -> Result<bool, StreamError> {
        Ok(self.bits(1)? != 0)
    }

    fn skip(&mut self, count: usize) -> Result<(), StreamError> {
        if self.bit_pos + count > self.data.len() * 8 {
            return Err(StreamError::NeedsKeyFrame("AV1 header truncated"));
        }
        self.bit_pos += count;
        Ok(())
    }

    fn byte_align(&mut self) -> Result<(), StreamError> {
        let rem = self.bit_pos % 8;
        if rem != 0 {
            self.skip(8 - rem)?;
        }
        Ok(())
    }

    fn byte_pos(&self) -> usize {
        self.bit_pos / 8
    }

    fn uvlc(&mut self) -> Result<u32, StreamError> {
        let mut leading = 0u8;
        while !self.flag()? {
            leading += 1;
            if leading >= 32 {
                return Ok(u32::MAX);
            }
        }
        if leading == 0 {
            return Ok(0);
        }
        let val = self.bits(leading)?;
        Ok(val + (1u32 << leading) - 1)
    }

    fn ns(&mut self, n: u32) -> Result<u32, StreamError> {
        let w = (32 - n.leading_zeros()) as u8;
        let m = (1u32 << w) - n;
        let v = self.bits(w - 1)?;
        if v < m {
            return Ok(v);
        }
        let extra = self.bits(1)?;
        Ok((v << 1) - m + extra)
    }

    fn su(&mut self, n: u8) -> Result<i32, StreamError> {
        let v = self.bits(n)? as i32;
        let sign = 1i32 << (n - 1);
        Ok(if v & sign != 0 { v - 2 * sign } else { v })
    }
}

/// Writes an AV1 Temporal Delimiter OBU (`[0x12, 0x00]`).
pub(crate) fn write_temporal_delimiter() -> [u8; 2] {
    [(OBU_TEMPORAL_DELIMITER << 3) | 0x02, 0x00]
}

/// Sequence parameters for the AV1 Main Profile 0 (8-bit 4:2:0) encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Av1EncoderSequence {
    pub level_idx: u8,
    pub width: u32,
    pub height: u32,
}

/// Writes a complete AV1 `OBU_SEQUENCE_HEADER` (Profile 0, 8-bit 4:2:0, BT.709 / sRGB colour,
/// 64x64 superblocks, `enable_order_hint = 1`, `order_hint_bits_minus_1 = 7`).
pub(crate) fn write_sequence_header_obu(seq: &Av1EncoderSequence) -> Vec<u8> {
    let mut w = RawBitWriter::default();
    w.bits(0, 3); // seq_profile = 0 (Main)
    w.flag(false); // still_picture
    w.flag(false); // reduced_still_picture_header
    w.flag(false); // timing_info_present_flag
    w.flag(false); // initial_display_delay_present_flag
    w.bits(0, 5); // operating_points_cnt_minus_1 = 0
    w.bits(0, 12); // operating_point_idc[0]
    w.bits(u32::from(seq.level_idx), 5); // seq_level_idx[0]
    if seq.level_idx > 7 {
        w.flag(false); // seq_tier[0] = Main tier
    }
    let width_bits = (32 - (seq.width - 1).leading_zeros()).max(1) as u8;
    let height_bits = (32 - (seq.height - 1).leading_zeros()).max(1) as u8;
    w.bits(u32::from(width_bits - 1), 4);
    w.bits(u32::from(height_bits - 1), 4);
    w.bits(seq.width - 1, width_bits);
    w.bits(seq.height - 1, height_bits);
    w.flag(false); // frame_id_numbers_present_flag
    w.flag(false); // use_128x128_superblock (64x64 for broadest HW support)
    w.flag(false); // enable_filter_intra
    w.flag(false); // enable_intra_edge_filter
    w.flag(false); // enable_interintra_compound
    w.flag(false); // enable_masked_compound
    w.flag(false); // enable_warped_motion
    w.flag(false); // enable_dual_filter
    w.flag(true); // enable_order_hint
    w.flag(false); // enable_jnt_comp
    w.flag(false); // enable_ref_frame_mvs
    w.flag(true); // seq_choose_screen_content_tools
    w.flag(true); // seq_choose_integer_mv
    w.bits(7, 3); // order_hint_bits_minus_1 = 7 (8-bit order hint)
    w.flag(false); // enable_superres
    w.flag(true); // enable_cdef
    w.flag(false); // enable_restoration
                   // color_config()
    w.flag(false); // high_bitdepth (8-bit)
    w.flag(false); // mono_chrome
    w.flag(true); // color_description_present_flag
    w.bits(1, 8); // color_primaries = BT.709
    w.bits(13, 8); // transfer_characteristics = sRGB
    w.bits(1, 8); // matrix_coefficients = BT.709
    w.flag(false); // color_range = studio/video range
    w.bits(0, 2); // chroma_sample_position = unknown
    w.flag(false); // separate_uv_delta_q
    w.flag(false); // film_grain_params_present
    w.trailing_bits();

    let mut obu = Vec::with_capacity(w.bytes.len() + 4);
    obu.push((OBU_SEQUENCE_HEADER << 3) | 0x02); // obu_has_size_field = 1
    write_leb128(w.bytes.len() as u64, &mut obu);
    obu.extend_from_slice(&w.bytes);
    obu
}

/// Packed `OBU_FRAME_HEADER` plus exact bit/byte offsets required by
/// `VAEncPictureParameterBufferAV1` for hardware rate control back-annotation.
pub(crate) struct PackedAv1FrameHeader {
    pub obu: Vec<u8>,
    pub tile_cols: u8,
    pub tile_rows: u8,
    pub width_in_sbs_minus_1: [u16; 63],
    pub height_in_sbs_minus_1: [u16; 63],
    pub bit_offset_qindex: u32,
    pub bit_offset_segmentation: u32,
    pub bit_offset_loopfilter_params: u32,
    pub bit_offset_cdef_params: u32,
    pub size_in_bits_cdef_params: u32,
    pub byte_offset_frame_hdr_obu_size: u32,
    pub size_in_bits_frame_hdr_obu: u32,
}

/// Writes a complete AV1 `OBU_FRAME_HEADER` matching [`write_sequence_header_obu`] and the
/// `VAEncPictureParameterBufferAV1` encoder parameters, returning the OBU bytes and bit offsets.
pub(crate) fn write_frame_header_obu(
    plan: &Av1FramePlan,
    base_q_idx: u8,
    filter_level: [u8; 2],
    cdef_damping_minus_3: u8,
) -> PackedAv1FrameHeader {
    let mut w = RawBitWriter::default();
    w.flag(false); // show_existing_frame = 0
    let frame_type = if plan.is_key { KEY_FRAME } else { INTER_FRAME };
    w.bits(u32::from(frame_type), 2);
    w.flag(true); // show_frame = 1 (showable_frame omitted)
    if !plan.is_key {
        w.flag(false); // error_resilient_mode = 0 (key+show implies 1, omitted)
    }
    w.flag(false); // disable_cdf_update = 0
    w.flag(false); // allow_screen_content_tools = 0 (force_integer_mv omitted)
    w.flag(false); // frame_size_override_flag = 0 (use sequence max_frame_width/height)
    w.bits(u32::from(plan.order_hint), 8); // order_hint (order_hint_bits_minus_1 = 7)
    if !plan.is_key {
        w.bits(u32::from(plan.primary_ref_frame), 3);
        w.bits(u32::from(plan.refresh_frame_flags), 8);
    }
    if plan.is_key {
        w.flag(false); // render_and_frame_size_different = 0
    } else {
        w.flag(false); // frame_refs_short_signaling = 0
        for &slot in &plan.ref_frame_idx {
            w.bits(u32::from(slot & 0x7), 3);
        }
        w.flag(false); // render_and_frame_size_different = 0
        w.flag(false); // allow_high_precision_mv = 0
        w.flag(false); // is_filter_switchable = 0
        w.bits(0, 2); // interpolation_filter = EIGHTTAP
        w.flag(false); // is_motion_mode_switchable = 0
    }
    w.flag(false); // disable_frame_end_update_cdf = 0

    // tile_info() for 64x64 superblocks (sb_shift = 6): minimal legal uniform tile grid.
    let sb_cols = plan.sequence.width.div_ceil(64);
    let sb_rows = plan.sequence.height.div_ceil(64);
    let max_tile_width_sb = 4096u32 >> 6;
    let min_log2_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_cols = tile_log2(1, sb_cols.min(64));
    let min_log2_tiles = min_log2_cols.max(tile_log2((4096 * 2304) >> 12, sb_cols * sb_rows));
    let min_log2_rows = min_log2_tiles.saturating_sub(min_log2_cols);
    let max_log2_rows = tile_log2(1, sb_rows.min(64));

    w.flag(true); // uniform_tile_spacing_flag = 1
    if min_log2_cols < max_log2_cols {
        w.flag(false); // increment_tile_cols_log2 = 0
    }
    if min_log2_rows < max_log2_rows {
        w.flag(false); // increment_tile_rows_log2 = 0
    }
    let mut width_in_sbs_minus_1 = [0u16; 63];
    let tile_w = sb_cols.div_ceil(1 << min_log2_cols);
    let mut tile_cols = 0usize;
    let mut start = 0u32;
    while start < sb_cols && tile_cols < 64 {
        let cur = tile_w.min(sb_cols - start);
        if tile_cols < width_in_sbs_minus_1.len() {
            width_in_sbs_minus_1[tile_cols] = cur.saturating_sub(1) as u16;
        }
        start += cur;
        tile_cols += 1;
    }
    let mut height_in_sbs_minus_1 = [0u16; 63];
    let tile_h = sb_rows.div_ceil(1 << min_log2_rows);
    let mut tile_rows = 0usize;
    let mut r_start = 0u32;
    while r_start < sb_rows && tile_rows < 64 {
        let cur = tile_h.min(sb_rows - r_start);
        if tile_rows < height_in_sbs_minus_1.len() {
            height_in_sbs_minus_1[tile_rows] = cur.saturating_sub(1) as u16;
        }
        r_start += cur;
        tile_rows += 1;
    }
    if min_log2_cols > 0 || min_log2_rows > 0 {
        w.bits(0, (min_log2_cols + min_log2_rows) as u8); // context_update_tile_id = 0
        w.bits(3, 2); // tile_size_bytes_minus_1 = 3 (4-byte tile sizes)
    }

    // quantization_params()
    let rel_qindex = w.bit_len();
    w.bits(u32::from(base_q_idx), 8);
    w.flag(false); // DeltaQYDc coded = 0
    w.flag(false); // DeltaQUDc coded = 0
    w.flag(false); // DeltaQUAc coded = 0 (separate_uv_delta_q = 0)
    w.flag(false); // using_qmatrix = 0

    // segmentation_params()
    let rel_segmentation = w.bit_len();
    w.flag(false); // segmentation_enabled = 0

    // delta_q_params()
    if base_q_idx > 0 {
        w.flag(false); // delta_q_present = 0
    }

    // loop_filter_params()
    let rel_loopfilter = w.bit_len();
    let lf0 = filter_level[0] & 0x3f;
    let lf1 = filter_level[1] & 0x3f;
    w.bits(u32::from(lf0), 6);
    w.bits(u32::from(lf1), 6);
    if lf0 > 0 || lf1 > 0 {
        w.bits(0, 6); // filter_level_u = 0
        w.bits(0, 6); // filter_level_v = 0
    }
    w.bits(0, 3); // loop_filter_sharpness = 0
    w.flag(false); // loop_filter_delta_enabled = 0

    // cdef_params() (enable_cdef = 1, cdef_bits = 0 => 16 bits)
    let rel_cdef_start = w.bit_len();
    w.bits(u32::from(cdef_damping_minus_3 & 0x3), 2);
    w.bits(0, 2); // cdef_bits = 0
    w.bits(0, 4); // cdef_y_pri_strength[0]
    w.bits(0, 2); // cdef_y_sec_strength[0]
    w.bits(0, 4); // cdef_uv_pri_strength[0]
    w.bits(0, 2); // cdef_uv_sec_strength[0]
    let size_in_bits_cdef_params = (w.bit_len() - rel_cdef_start) as u32;

    // tx_mode(), frame_reference_mode(), reduced_tx_set, global_motion_params()
    w.flag(true); // tx_mode_select = 1 (TX_MODE_SELECT)
    if !plan.is_key {
        w.flag(false); // reference_select = 0 (SINGLE_REFERENCE)
    }
    w.flag(true); // reduced_tx_set = 1
    if !plan.is_key {
        for _ in 0..7 {
            w.flag(false); // is_global[i] = 0
        }
    }
    w.trailing_bits();

    let mut obu = Vec::with_capacity(w.bytes.len() + 3);
    obu.push((OBU_FRAME_HEADER << 3) | 0x02); // obu_has_size_field = 1
    let byte_offset_frame_hdr_obu_size = obu.len() as u32;
    write_leb128(w.bytes.len() as u64, &mut obu);
    let prefix_bits = obu.len() * 8;
    obu.extend_from_slice(&w.bytes);
    let size_in_bits_frame_hdr_obu = (obu.len() * 8) as u32;

    PackedAv1FrameHeader {
        obu,
        tile_cols: tile_cols as u8,
        tile_rows: tile_rows as u8,
        width_in_sbs_minus_1,
        height_in_sbs_minus_1,
        bit_offset_qindex: (prefix_bits + rel_qindex) as u32,
        bit_offset_segmentation: (prefix_bits + rel_segmentation) as u32,
        bit_offset_loopfilter_params: (prefix_bits + rel_loopfilter) as u32,
        bit_offset_cdef_params: (prefix_bits + rel_cdef_start) as u32,
        size_in_bits_cdef_params,
        byte_offset_frame_hdr_obu_size,
        size_in_bits_frame_hdr_obu,
    }
}

/// Ensures every AV1 keyframe temporal unit starts with a Temporal Delimiter + Sequence Header OBU.
#[derive(Default)]
pub(crate) struct Av1SequenceHeaderCache {
    seq_obu: Option<Vec<u8>>,
}

impl Av1SequenceHeaderCache {
    pub(crate) fn complete(&mut self, temporal_unit: Vec<u8>, is_key: bool) -> Result<Vec<u8>, ()> {
        let obus = split_obus(&temporal_unit).map_err(|_| ())?;
        if obus.is_empty() {
            return Err(());
        }
        let mut has_seq = false;
        let mut has_td = false;
        for obu in &obus {
            if obu.kind == OBU_SEQUENCE_HEADER {
                has_seq = true;
                self.seq_obu = Some(obu.raw.to_vec());
            } else if obu.kind == OBU_TEMPORAL_DELIMITER {
                has_td = true;
            }
        }
        if !is_key || (has_seq && has_td) {
            return Ok(temporal_unit);
        }
        let seq = self.seq_obu.as_ref().ok_or(())?;
        let mut out = Vec::with_capacity(temporal_unit.len() + seq.len() + 2);
        if !has_td {
            out.extend_from_slice(&write_temporal_delimiter());
            if !has_seq {
                out.extend_from_slice(seq);
            }
            out.extend_from_slice(&temporal_unit);
        } else {
            // Preserve the existing Temporal Delimiter OBU first (AV1 §7.5), then insert the
            // cached sequence header right after it.
            let mut inserted = has_seq;
            for obu in &obus {
                out.extend_from_slice(obu.raw);
                if !inserted && obu.kind == OBU_TEMPORAL_DELIMITER {
                    out.extend_from_slice(seq);
                    inserted = true;
                }
            }
            if !inserted {
                out.extend_from_slice(seq);
            }
        }
        Ok(out)
    }
}

/// Active reference picture in the AV1 encoder's 8-slot DPB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Av1PlannedRef {
    pub slot: usize,
    pub order_hint: u8,
    pub capture_us: i64,
    pub aliased: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Av1FramePlan {
    pub sequence: Av1EncoderSequence,
    pub is_new_size: bool,
    pub is_key: bool,
    /// True when this picture is a key frame or an IDR-free RPI recovery P-frame.
    pub recovery: bool,
    pub order_hint: u8,
    pub recon_slot: usize,
    /// Bitmask of AV1 reference slots refreshed with `recon_slot`.
    pub refresh_frame_flags: u8,
    /// Index into `ref_frame_idx[0..=6]` (`0 = LAST_FRAME`), or `PRIMARY_REF_NONE` (`7`) on keyframes.
    pub primary_ref_frame: u8,
    /// 8-slot reference map (surface indices in encoder surface pool, or `None` if empty).
    pub ref_slots: [Option<usize>; NUM_REF_FRAMES],
    /// `ref_frame_idx[0..7]` indices into `ref_slots` (LAST..ALTREF).
    pub ref_frame_idx: [u8; 7],
    /// Packed `OBU_SEQUENCE_HEADER` to send on keyframes when driver accepts packed sequence headers.
    pub sequence_header_obu: Option<Vec<u8>>,
    pub rate: Rate,
}

/// Multi-reference AV1 encoder planner with 8-slot DPB & Reference Picture Invalidation (RPI).
pub(crate) struct Av1Planner {
    packs_sequence_header: bool,
    max_ref_frames: usize,
    intra_period: Option<NonZeroU32>,
    rate: Rate,
    sequence: Option<Av1EncoderSequence>,
    key_requested: bool,
    pending_recovery: bool,
    max_capture_us: Option<i64>,
    since_key: u32,
    dpb: [Option<Av1PlannedRef>; NUM_REF_FRAMES],
    active_order: Vec<usize>, // indices into dpb (0..max_ref_frames), oldest first
}

impl Av1Planner {
    pub(crate) fn new(
        settings: &EncoderSettings,
        packs_sequence_header: bool,
        max_ref_frames: u32,
    ) -> Result<Self, Error> {
        let max_ref_frames = (max_ref_frames as usize).clamp(1, 4);
        Ok(Self {
            packs_sequence_header,
            max_ref_frames,
            intra_period: settings.intra_period,
            rate: Rate::new(settings.bitrate_bps, settings.fps, settings.max_qp)?,
            sequence: None,
            key_requested: false,
            pending_recovery: false,
            max_capture_us: None,
            since_key: 0,
            dpb: [None; NUM_REF_FRAMES],
            active_order: Vec::with_capacity(max_ref_frames),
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
        for slot in &mut self.dpb {
            if slot.is_some_and(|r| {
                r.capture_us > acked_capture_us || (r.capture_us == acked_capture_us && r.aliased)
            }) {
                *slot = None;
            }
        }
        self.active_order
            .retain(|&dpb_idx| self.dpb[dpb_idx].is_some());
        if self.active_order.is_empty() {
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
            av1_level_idx(open.width, open.height, rate.fps, rate.bitrate_bps).ok_or(
                Error::Invalid("this frame rate at the current size is beyond AV1 level 6.3"),
            )?;
        }
        self.rate = rate;
        Ok(())
    }

    pub(crate) fn restart(&mut self) {
        self.sequence = None;
        self.pending_recovery = false;
        self.max_capture_us = None;
        self.dpb = [None; NUM_REF_FRAMES];
        self.active_order.clear();
    }

    pub(crate) fn plan_tagged(
        &mut self,
        width: u32,
        height: u32,
        capture_us: i64,
    ) -> Result<Av1FramePlan, Error> {
        let (width, height) = (width & !1, height & !1);
        if width < 16 || height < 16 {
            return Err(Error::Invalid(
                "an AV1 frame must be at least 16 pixels wide and high",
            ));
        }
        let needed_level = av1_level_idx(width, height, self.rate.fps, self.rate.bitrate_bps)
            .ok_or(Error::Invalid(
                "a frame of this size at this frame rate is beyond AV1 level 6.3",
            ))?;
        let is_new_size = self
            .sequence
            .is_none_or(|open| (open.width, open.height) != (width, height));
        let sequence = match self.sequence {
            Some(open) if !is_new_size => Av1EncoderSequence {
                level_idx: open.level_idx.max(needed_level),
                ..open
            },
            _ => Av1EncoderSequence {
                level_idx: needed_level,
                width,
                height,
            },
        };
        let is_period_due = self
            .intra_period
            .is_some_and(|period| self.since_key >= period.get());
        let is_key = self.active_order.is_empty()
            || is_new_size
            || self.key_requested
            || is_period_due
            || self
                .sequence
                .is_some_and(|open| open.level_idx != sequence.level_idx);
        if is_key {
            self.since_key = 0;
            self.key_requested = false;
            self.pending_recovery = false;
            self.max_capture_us = None;
            self.dpb = [None; NUM_REF_FRAMES];
            self.active_order.clear();
        }
        let recovery = is_key || std::mem::take(&mut self.pending_recovery);
        let order_hint = (self.since_key & 0xff) as u8;
        let mut ref_slots = [None; NUM_REF_FRAMES];
        for &dpb_idx in &self.active_order {
            ref_slots[dpb_idx] = self.dpb[dpb_idx].map(|r| r.slot);
        }
        let recon_slot = (0..self.recon_surface_count())
            .find(|slot| !ref_slots.iter().flatten().any(|active| active == slot))
            .unwrap_or(0);

        let (refresh_frame_flags, primary_ref_frame, ref_frame_idx) = if is_key {
            self.max_capture_us = Some(capture_us);
            let entry = Some(Av1PlannedRef {
                slot: recon_slot,
                order_hint,
                capture_us,
                aliased: false,
            });
            self.dpb = [None; NUM_REF_FRAMES];
            self.dpb[0] = entry;
            self.active_order.clear();
            self.active_order.push(0);
            (0xffu8, PRIMARY_REF_NONE, [0u8; 7])
        } else {
            let (track_us, aliased) = match self.max_capture_us {
                Some(max_us) if capture_us <= max_us => {
                    for slot in self.dpb.iter_mut().flatten() {
                        if slot.capture_us >= capture_us {
                            slot.aliased = true;
                        }
                    }
                    (max_us, true)
                }
                _ => {
                    self.max_capture_us = Some(capture_us);
                    (capture_us, false)
                }
            };
            // Pick primary reference = newest surviving acknowledged reference.
            let primary_dpb_idx = *self.active_order.last().unwrap_or(&0) as u8;
            let mut idx = [primary_dpb_idx; 7];
            for (pos, &dpb_idx) in self.active_order.iter().rev().take(7).enumerate() {
                idx[pos] = dpb_idx as u8;
            }
            // Pick target DPB slot to refresh (unused slot in 0..max_ref_frames, else oldest).
            let target_dpb = (0..self.max_ref_frames)
                .find(|i| !self.active_order.contains(i))
                .unwrap_or_else(|| self.active_order.remove(0));
            self.dpb[target_dpb] = Some(Av1PlannedRef {
                slot: recon_slot,
                order_hint,
                capture_us: track_us,
                aliased,
            });
            self.active_order.retain(|&i| i != target_dpb);
            self.active_order.push(target_dpb);
            // AV1 §6.8.2: primary_ref_frame indexes `ref_frame_idx[0..=6]` (0 = LAST_FRAME),
            // where `idx[0]` already holds `primary_dpb_idx` (the newest surviving ref).
            (1u8 << target_dpb, 0u8, idx)
        };
        let sequence_header_obu =
            (is_key && self.packs_sequence_header).then(|| write_sequence_header_obu(&sequence));
        self.sequence = Some(sequence);
        self.since_key = self.since_key.wrapping_add(1);
        Ok(Av1FramePlan {
            sequence,
            is_new_size,
            is_key,
            recovery,
            order_hint,
            recon_slot,
            refresh_frame_flags,
            primary_ref_frame,
            ref_slots,
            ref_frame_idx,
            sequence_header_obu,
            rate: self.rate,
        })
    }
}

// ---------------------------------------------------------------------------
// Portable AV1 Decoder Parsers & 8-Slot DPB Planner
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Av1SequenceHeader {
    pub profile: u8,
    pub reduced_still_picture_header: bool,
    pub frame_width_bits_minus_1: u8,
    pub frame_height_bits_minus_1: u8,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub frame_id_numbers_present: bool,
    pub delta_frame_id_length_minus_2: u8,
    pub additional_frame_id_length_minus_1: u8,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub seq_force_screen_content_tools: u8, // 2 = SELECT_SCREEN_CONTENT_TOOLS
    pub seq_force_integer_mv: u8,           // 2 = SELECT_INTEGER_MV
    pub order_hint_bits_minus_1: u8,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub mono_chrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub separate_uv_delta_q: bool,
    pub film_grain_params_present: bool,
    pub colour: Colour,
}

impl Av1SequenceHeader {
    pub(crate) fn parse(payload: &[u8]) -> Result<Self, StreamError> {
        let mut r = RawBitReader::new(payload);
        let profile = r.bits(3)? as u8;
        if profile != 0 {
            return Err(StreamError::Unsupported("AV1 profile other than Main (0)"));
        }
        let _still_picture = r.flag()?;
        let reduced_still_picture_header = r.flag()?;
        if !reduced_still_picture_header {
            let timing_info = r.flag()?;
            let mut decoder_model_info = false;
            let mut buffer_delay_length_minus_1 = 0u8;
            if timing_info {
                r.skip(64)?; // num_units_in_display_tick + time_scale
                if r.flag()? {
                    let _ = r.uvlc()?;
                }
                decoder_model_info = r.flag()?;
                if decoder_model_info {
                    buffer_delay_length_minus_1 = r.bits(5)? as u8;
                    r.skip(32 + 5 + 5)?;
                }
            }
            let initial_display_delay = r.flag()?;
            let op_cnt = r.bits(5)? as usize + 1;
            for _ in 0..op_cnt {
                r.skip(12)?; // operating_point_idc
                let level_idx = r.bits(5)?;
                if level_idx > 7 {
                    let _ = r.flag()?;
                }
                if decoder_model_info && r.flag()? {
                    let n = usize::from(buffer_delay_length_minus_1) + 1;
                    r.skip(n * 2 + 1)?;
                }
                if initial_display_delay && r.flag()? {
                    r.skip(4)?;
                }
            }
        } else {
            r.skip(5)?; // seq_level_idx[0]
        }
        let frame_width_bits_minus_1 = r.bits(4)? as u8;
        let frame_height_bits_minus_1 = r.bits(4)? as u8;
        let max_frame_width = r.bits(frame_width_bits_minus_1 + 1)? + 1;
        let max_frame_height = r.bits(frame_height_bits_minus_1 + 1)? + 1;
        if !(2..=MAX_AV1_DIM).contains(&max_frame_width)
            || !(2..=MAX_AV1_DIM).contains(&max_frame_height)
        {
            return Err(StreamError::NeedsKeyFrame(
                "AV1 sequence dimensions out of supported range",
            ));
        }
        let mut frame_id_numbers_present = false;
        let mut delta_frame_id_length_minus_2 = 0u8;
        let mut additional_frame_id_length_minus_1 = 0u8;
        if !reduced_still_picture_header {
            frame_id_numbers_present = r.flag()?;
            if frame_id_numbers_present {
                delta_frame_id_length_minus_2 = r.bits(4)? as u8;
                additional_frame_id_length_minus_1 = r.bits(3)? as u8;
            }
        }
        let use_128x128_superblock = r.flag()?;
        let enable_filter_intra = r.flag()?;
        let enable_intra_edge_filter = r.flag()?;
        let (
            mut enable_interintra_compound,
            mut enable_masked_compound,
            mut enable_warped_motion,
            mut enable_dual_filter,
            mut enable_order_hint,
            mut enable_jnt_comp,
            mut enable_ref_frame_mvs,
            mut seq_force_screen_content_tools,
            mut seq_force_integer_mv,
            mut order_hint_bits_minus_1,
        ) = (false, false, false, false, false, false, false, 2, 2, 0);
        if !reduced_still_picture_header {
            enable_interintra_compound = r.flag()?;
            enable_masked_compound = r.flag()?;
            enable_warped_motion = r.flag()?;
            enable_dual_filter = r.flag()?;
            enable_order_hint = r.flag()?;
            if enable_order_hint {
                enable_jnt_comp = r.flag()?;
                enable_ref_frame_mvs = r.flag()?;
            }
            seq_force_screen_content_tools = if r.flag()? { 2 } else { u8::from(r.flag()?) };
            if seq_force_screen_content_tools > 0 {
                seq_force_integer_mv = if r.flag()? { 2 } else { u8::from(r.flag()?) };
            }
            if enable_order_hint {
                order_hint_bits_minus_1 = r.bits(3)? as u8;
            }
        }
        let enable_superres = r.flag()?;
        let enable_cdef = r.flag()?;
        let enable_restoration = r.flag()?;
        // color_config()
        let high_bitdepth = r.flag()?;
        if high_bitdepth {
            return Err(StreamError::Unsupported("AV1 10/12-bit streams"));
        }
        let mono_chrome = r.flag()?;
        if mono_chrome {
            return Err(StreamError::Unsupported("AV1 monochrome streams"));
        }
        let mut colour = Colour::UNTAGGED;
        if r.flag()? {
            colour.primaries = r.bits(8)? as u8;
            colour.transfer = r.bits(8)? as u8;
            colour.matrix = r.bits(8)? as u8;
        }
        if colour.primaries == 1 && colour.transfer == 13 && colour.matrix == 0 {
            return Err(StreamError::Unsupported("AV1 RGB identity matrix"));
        }
        colour.full_range = r.flag()?;
        let chroma_sample_position = r.bits(2)? as u8;
        let separate_uv_delta_q = r.flag()?;
        let film_grain_params_present = r.flag()?;
        Ok(Self {
            profile,
            reduced_still_picture_header,
            frame_width_bits_minus_1,
            frame_height_bits_minus_1,
            max_frame_width,
            max_frame_height,
            frame_id_numbers_present,
            delta_frame_id_length_minus_2,
            additional_frame_id_length_minus_1,
            use_128x128_superblock,
            enable_filter_intra,
            enable_intra_edge_filter,
            enable_interintra_compound,
            enable_masked_compound,
            enable_warped_motion,
            enable_dual_filter,
            enable_order_hint,
            enable_jnt_comp,
            enable_ref_frame_mvs,
            seq_force_screen_content_tools,
            seq_force_integer_mv,
            order_hint_bits_minus_1,
            enable_superres,
            enable_cdef,
            enable_restoration,
            mono_chrome,
            subsampling_x: true,
            subsampling_y: true,
            chroma_sample_position,
            separate_uv_delta_q,
            film_grain_params_present,
            colour,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Av1TileSlice {
    pub data_offset: u32,
    pub data_size: u32,
    pub tile_row: u16,
    pub tile_column: u16,
}

#[derive(Clone, Debug)]
pub(crate) struct Av1FrameHeader {
    pub frame_type: u8,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub error_resilient_mode: bool,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub disable_frame_end_update_cdf: bool,
    pub width: u32,
    pub height: u32,
    pub order_hint: u8,
    pub primary_ref_frame: u8,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; 7],
    pub allow_high_precision_mv: bool,
    pub interp_filter: u8,
    pub is_motion_mode_switchable: bool,
    pub use_ref_frame_mvs: bool,
    pub allow_intrabc: bool,
    pub uniform_tile_spacing: bool,
    pub tile_cols: u8,
    pub tile_rows: u8,
    pub width_in_sbs_minus_1: [u16; 63],
    pub height_in_sbs_minus_1: [u16; 63],
    pub context_update_tile_id: u16,
    pub tile_size_bytes_minus_1: u8,
    pub base_q_idx: u8,
    pub y_dc_delta_q: i8,
    pub u_dc_delta_q: i8,
    pub u_ac_delta_q: i8,
    pub v_dc_delta_q: i8,
    pub v_ac_delta_q: i8,
    pub using_qmatrix: bool,
    pub qm_y: u8,
    pub qm_u: u8,
    pub qm_v: u8,
    pub delta_q_present: bool,
    pub delta_q_res: u8,
    pub delta_lf_present: bool,
    pub delta_lf_res: u8,
    pub delta_lf_multi: bool,
    pub filter_level: [u8; 2],
    pub filter_level_u: u8,
    pub filter_level_v: u8,
    pub sharpness_level: u8,
    pub mode_ref_delta_enabled: bool,
    pub mode_ref_delta_update: bool,
    pub ref_deltas: [i8; 8],
    pub mode_deltas: [i8; 2],
    pub cdef_damping_minus_3: u8,
    pub cdef_bits: u8,
    pub cdef_y_strengths: [u8; 8],
    pub cdef_uv_strengths: [u8; 8],
    pub loop_restoration_fields: u16,
    pub tx_mode: u8,
    pub reference_select: bool,
    pub skip_mode_present: bool,
    pub allow_warped_motion: bool,
    pub reduced_tx_set: bool,
    /// Byte offset inside the OBU payload where tile_group_obu starts (for OBU_FRAME).
    pub tile_group_offset: usize,
}

fn av1_relative_dist(a: u8, b: u8, order_hint_bits: u8) -> i32 {
    if order_hint_bits == 0 {
        return 0;
    }
    let diff = i32::from(a) - i32::from(b);
    let m = 1i32 << (order_hint_bits - 1);
    (diff & (m - 1)) - (diff & m)
}

/// AV1 §7.8 `set_frame_refs()` mapping `(last_frame_idx, gold_frame_idx)` plus reference
/// `order_hint`s into the 7 inter reference slots `[LAST, LAST2, LAST3, GOLDEN, BWDREF, ALTREF2, ALTREF]`.
fn set_frame_refs(
    last_idx: u8,
    gold_idx: u8,
    order_hint: u8,
    order_hint_bits: u8,
    ref_order_hints: &[u8; NUM_REF_FRAMES],
) -> [u8; 7] {
    let mut ref_idx: [Option<u8>; 7] = [None; 7];
    let mut used = [false; NUM_REF_FRAMES];
    let last = usize::from(last_idx & 0x7);
    let gold = usize::from(gold_idx & 0x7);
    ref_idx[0] = Some(last as u8); // LAST_FRAME
    used[last] = true;
    ref_idx[3] = Some(gold as u8); // GOLDEN_FRAME
    used[gold] = true;

    let cur_hint = 1i32 << (order_hint_bits.saturating_sub(1));
    let mut shifted = [0i32; NUM_REF_FRAMES];
    for (dst, &oh) in shifted.iter_mut().zip(ref_order_hints.iter()) {
        *dst = cur_hint + av1_relative_dist(oh, order_hint, order_hint_bits);
    }

    let find_latest_backward = |used: &[bool; NUM_REF_FRAMES]| -> Option<usize> {
        let mut best: Option<(usize, i32)> = None;
        for (i, &hint) in shifted.iter().enumerate() {
            if !used[i] && hint >= cur_hint && best.is_none_or(|(_, b)| hint >= b) {
                best = Some((i, hint));
            }
        }
        best.map(|(i, _)| i)
    };
    let find_earliest_backward = |used: &[bool; NUM_REF_FRAMES]| -> Option<usize> {
        let mut best: Option<(usize, i32)> = None;
        for (i, &hint) in shifted.iter().enumerate() {
            if !used[i] && hint >= cur_hint && best.is_none_or(|(_, b)| hint < b) {
                best = Some((i, hint));
            }
        }
        best.map(|(i, _)| i)
    };
    let find_latest_forward = |used: &[bool; NUM_REF_FRAMES]| -> Option<usize> {
        let mut best: Option<(usize, i32)> = None;
        for (i, &hint) in shifted.iter().enumerate() {
            if !used[i] && hint < cur_hint && best.is_none_or(|(_, b)| hint >= b) {
                best = Some((i, hint));
            }
        }
        best.map(|(i, _)| i)
    };

    if let Some(r) = find_latest_backward(&used) {
        ref_idx[6] = Some(r as u8); // ALTREF_FRAME
        used[r] = true;
    }
    if let Some(r) = find_earliest_backward(&used) {
        ref_idx[4] = Some(r as u8); // BWDREF_FRAME
        used[r] = true;
    }
    if let Some(r) = find_earliest_backward(&used) {
        ref_idx[5] = Some(r as u8); // ALTREF2_FRAME
        used[r] = true;
    }
    // Ref_Frame_List = [LAST2, LAST3, BWDREF, ALTREF2, ALTREF]
    for &slot in &[1usize, 2, 4, 5, 6] {
        if ref_idx[slot].is_none() {
            if let Some(r) = find_latest_forward(&used) {
                ref_idx[slot] = Some(r as u8);
                used[r] = true;
            }
        }
    }
    let fallback = (0..NUM_REF_FRAMES).min_by_key(|&i| shifted[i]).unwrap_or(0) as u8;
    let mut out = [fallback; 7];
    for (dst, entry) in out.iter_mut().zip(ref_idx) {
        if let Some(r) = entry {
            *dst = r;
        }
    }
    out
}

impl Av1FrameHeader {
    pub(crate) fn parse(
        seq: &Av1SequenceHeader,
        payload: &[u8],
        ref_order_hints: &[u8; NUM_REF_FRAMES],
        ref_dims: &[(u32, u32); NUM_REF_FRAMES],
        ref_lf_deltas: &[([i8; 8], [i8; 2]); NUM_REF_FRAMES],
    ) -> Result<Self, StreamError> {
        let mut r = RawBitReader::new(payload);
        let mut frame_type = KEY_FRAME;
        let mut show_frame = true;
        let mut showable_frame = false;
        let mut error_resilient_mode = false;
        let mut disable_cdf_update = false;
        let mut allow_screen_content_tools = false;
        let mut force_integer_mv = false;
        let mut disable_frame_end_update_cdf = false;
        let mut width = seq.max_frame_width;
        let mut height = seq.max_frame_height;
        let mut order_hint = 0u8;
        let mut primary_ref_frame = PRIMARY_REF_NONE;
        let mut refresh_frame_flags = 0xffu8;
        let mut ref_frame_idx = [0u8; 7];
        let mut allow_high_precision_mv = false;
        let mut interp_filter = 0u8;
        let mut is_motion_mode_switchable = false;
        let mut use_ref_frame_mvs = false;
        let mut allow_intrabc = false;
        let mut effective_ref_order_hints = *ref_order_hints;

        if !seq.reduced_still_picture_header {
            let show_existing = r.flag()?;
            if show_existing {
                return Err(StreamError::Unsupported("AV1 show_existing_frame"));
            }
            frame_type = r.bits(2)? as u8;
            show_frame = r.flag()?;
            showable_frame = if show_frame {
                frame_type != KEY_FRAME
            } else {
                r.flag()?
            };
            error_resilient_mode =
                if frame_type == SWITCH_FRAME || (frame_type == KEY_FRAME && show_frame) {
                    true
                } else {
                    r.flag()?
                };
            disable_cdf_update = r.flag()?;
            allow_screen_content_tools = if seq.seq_force_screen_content_tools == 2 {
                r.flag()?
            } else {
                seq.seq_force_screen_content_tools != 0
            };
            if allow_screen_content_tools {
                force_integer_mv = if seq.seq_force_integer_mv == 2 {
                    r.flag()?
                } else {
                    seq.seq_force_integer_mv != 0
                };
            }
            if seq.frame_id_numbers_present {
                let id_len =
                    seq.additional_frame_id_length_minus_1 + seq.delta_frame_id_length_minus_2 + 3;
                r.skip(usize::from(id_len))?;
            }
            let frame_size_override = if frame_type == SWITCH_FRAME {
                true
            } else {
                r.flag()?
            };
            if seq.enable_order_hint {
                order_hint = r.bits(seq.order_hint_bits_minus_1 + 1)? as u8;
            }
            let frame_is_intra = matches!(frame_type, KEY_FRAME | INTRA_ONLY_FRAME);
            if !frame_is_intra && !error_resilient_mode {
                primary_ref_frame = r.bits(3)? as u8;
            }
            refresh_frame_flags =
                if frame_type == SWITCH_FRAME || (frame_type == KEY_FRAME && show_frame) {
                    0xff
                } else {
                    r.bits(8)? as u8
                };
            // AV1 §5.9.2: coded for non-intra frames AND intra-only/hidden-key frames when
            // refresh_frame_flags != 0xff.
            if (!frame_is_intra || refresh_frame_flags != 0xff)
                && error_resilient_mode
                && seq.enable_order_hint
            {
                let oh_bits = seq.order_hint_bits_minus_1 + 1;
                for slot in &mut effective_ref_order_hints {
                    *slot = r.bits(oh_bits)? as u8;
                }
            }
            if frame_is_intra {
                if frame_size_override {
                    width = r.bits(seq.frame_width_bits_minus_1 + 1)? + 1;
                    height = r.bits(seq.frame_height_bits_minus_1 + 1)? + 1;
                }
                if seq.enable_superres && r.flag()? {
                    return Err(StreamError::Unsupported("AV1 superres"));
                }
                if r.flag()? {
                    // render_and_frame_size_different
                    r.skip(32)?;
                }
                if allow_screen_content_tools {
                    allow_intrabc = r.flag()?;
                }
            } else {
                let frame_refs_short_signaling = seq.enable_order_hint && r.flag()?;
                if frame_refs_short_signaling {
                    let last = r.bits(3)? as u8;
                    let gold = r.bits(3)? as u8;
                    ref_frame_idx = set_frame_refs(
                        last,
                        gold,
                        order_hint,
                        seq.order_hint_bits_minus_1 + 1,
                        &effective_ref_order_hints,
                    );
                } else {
                    for slot in &mut ref_frame_idx {
                        *slot = r.bits(3)? as u8;
                        if seq.frame_id_numbers_present {
                            r.skip(usize::from(seq.delta_frame_id_length_minus_2 + 2))?;
                        }
                    }
                }
                let mut found_ref = false;
                if frame_size_override && !error_resilient_mode {
                    for &slot in &ref_frame_idx {
                        if r.flag()? {
                            let (rw, rh) = ref_dims[usize::from(slot)];
                            if rw >= 2 && rh >= 2 {
                                width = rw;
                                height = rh;
                            }
                            found_ref = true;
                            break;
                        }
                    }
                    if !found_ref {
                        width = r.bits(seq.frame_width_bits_minus_1 + 1)? + 1;
                        height = r.bits(seq.frame_height_bits_minus_1 + 1)? + 1;
                    }
                } else if frame_size_override {
                    width = r.bits(seq.frame_width_bits_minus_1 + 1)? + 1;
                    height = r.bits(seq.frame_height_bits_minus_1 + 1)? + 1;
                }
                if seq.enable_superres && r.flag()? {
                    return Err(StreamError::Unsupported("AV1 superres"));
                }
                // AV1 §5.9.7: frame_size_with_refs() omits render_size() when found_ref == 1.
                if !found_ref && r.flag()? {
                    r.skip(32)?;
                }
                allow_high_precision_mv = !force_integer_mv && r.flag()?;
                interp_filter = if r.flag()? { 4 } else { r.bits(2)? as u8 };
                is_motion_mode_switchable = r.flag()?;
                use_ref_frame_mvs =
                    !error_resilient_mode && seq.enable_ref_frame_mvs && r.flag()?;
            }
            // AV1 §5.9.2: if disable_cdf_update is 1, disable_frame_end_update_cdf is implicitly 1.
            disable_frame_end_update_cdf = disable_cdf_update || r.flag()?;
        } else {
            if seq.enable_superres && r.flag()? {
                return Err(StreamError::Unsupported("AV1 superres"));
            }
            if r.flag()? {
                r.skip(32)?;
            }
        }
        if !(2..=MAX_AV1_DIM).contains(&width)
            || !(2..=MAX_AV1_DIM).contains(&height)
            || width > seq.max_frame_width
            || height > seq.max_frame_height
        {
            return Err(StreamError::NeedsKeyFrame(
                "AV1 frame dimensions out of range",
            ));
        }

        // tile_info() (AV1 §5.9.15): up to 64 cols/rows; VA-API arrays store the first 63.
        let sb_shift = if seq.use_128x128_superblock { 7 } else { 6 };
        let sb_cols = width.div_ceil(1 << sb_shift);
        let sb_rows = height.div_ceil(1 << sb_shift);
        let max_tile_width_sb = 4096u32 >> sb_shift;
        let min_log2_cols = tile_log2(max_tile_width_sb, sb_cols);
        let max_log2_cols = tile_log2(1, sb_cols.min(64));
        let max_log2_rows = tile_log2(1, sb_rows.min(64));
        let uniform_tile_spacing = r.flag()?;
        let mut width_in_sbs_minus_1 = [0u16; 63];
        let mut height_in_sbs_minus_1 = [0u16; 63];
        let (tile_cols, tile_rows, tile_cols_log2, tile_rows_log2);
        if uniform_tile_spacing {
            let mut log2_c = min_log2_cols;
            while log2_c < max_log2_cols && r.flag()? {
                log2_c += 1;
            }
            let tile_w = sb_cols.div_ceil(1 << log2_c);
            let mut c = 0usize;
            let mut start = 0u32;
            while start < sb_cols && c < 64 {
                let w = tile_w.min(sb_cols - start);
                if c < width_in_sbs_minus_1.len() {
                    width_in_sbs_minus_1[c] = (w - 1) as u16;
                }
                start += w;
                c += 1;
            }
            if start < sb_cols || c == 0 {
                return Err(StreamError::NeedsKeyFrame("AV1 tile columns out of range"));
            }
            tile_cols = c as u8;
            tile_cols_log2 = log2_c;

            let min_log2_tiles = min_log2_cols.max(tile_log2(
                (4096u32 * 2304u32) >> (2 * sb_shift),
                sb_cols * sb_rows,
            ));
            let min_log2_rows = min_log2_tiles.saturating_sub(log2_c);
            let mut log2_r = min_log2_rows;
            while log2_r < max_log2_rows && r.flag()? {
                log2_r += 1;
            }
            let tile_h = sb_rows.div_ceil(1 << log2_r);
            let mut row = 0usize;
            let mut r_start = 0u32;
            while r_start < sb_rows && row < 64 {
                let h = tile_h.min(sb_rows - r_start);
                if row < height_in_sbs_minus_1.len() {
                    height_in_sbs_minus_1[row] = (h - 1) as u16;
                }
                r_start += h;
                row += 1;
            }
            if r_start < sb_rows || row == 0 {
                return Err(StreamError::NeedsKeyFrame("AV1 tile rows out of range"));
            }
            tile_rows = row as u8;
            tile_rows_log2 = log2_r;
        } else {
            let mut widest = 0u32;
            let mut start = 0u32;
            let mut c = 0usize;
            while start < sb_cols && c < 64 {
                let max_w = (sb_cols - start).min(max_tile_width_sb);
                let w = r.ns(max_w)? + 1;
                if c < width_in_sbs_minus_1.len() {
                    width_in_sbs_minus_1[c] = (w - 1) as u16;
                }
                widest = widest.max(w);
                start += w;
                c += 1;
            }
            if start < sb_cols || c == 0 {
                return Err(StreamError::NeedsKeyFrame("AV1 tile columns out of range"));
            }
            tile_cols = c as u8;
            tile_cols_log2 = tile_log2(1, tile_cols as u32);
            let max_area = ((4096u32 * 2304u32) >> (2 * sb_shift)) / widest.max(1);
            let mut r_start = 0u32;
            let mut row = 0usize;
            while r_start < sb_rows && row < 64 {
                let max_h = (sb_rows - r_start).min(max_area.max(1));
                let h = r.ns(max_h)? + 1;
                if row < height_in_sbs_minus_1.len() {
                    height_in_sbs_minus_1[row] = (h - 1) as u16;
                }
                r_start += h;
                row += 1;
            }
            if r_start < sb_rows || row == 0 {
                return Err(StreamError::NeedsKeyFrame("AV1 tile rows out of range"));
            }
            tile_rows = row as u8;
            tile_rows_log2 = tile_log2(1, tile_rows as u32);
        }
        let mut context_update_tile_id = 0u16;
        let mut tile_size_bytes_minus_1 = 0u8;
        if tile_cols_log2 > 0 || tile_rows_log2 > 0 {
            context_update_tile_id = r.bits((tile_cols_log2 + tile_rows_log2) as u8)? as u16;
            if usize::from(context_update_tile_id)
                >= usize::from(tile_cols) * usize::from(tile_rows)
            {
                return Err(StreamError::NeedsKeyFrame(
                    "AV1 context_update_tile_id out of range",
                ));
            }
            tile_size_bytes_minus_1 = r.bits(2)? as u8;
        }

        // quantization_params()
        let base_q_idx = r.bits(8)? as u8;
        let read_delta_q = |r: &mut RawBitReader<'_>| -> Result<i8, StreamError> {
            Ok(if r.flag()? { r.su(7)? as i8 } else { 0 })
        };
        let y_dc_delta_q = read_delta_q(&mut r)?;
        let mut u_dc_delta_q = 0i8;
        let mut u_ac_delta_q = 0i8;
        let mut v_dc_delta_q = 0i8;
        let mut v_ac_delta_q = 0i8;
        if !seq.mono_chrome {
            let diff_uv = seq.separate_uv_delta_q && r.flag()?;
            u_dc_delta_q = read_delta_q(&mut r)?;
            u_ac_delta_q = read_delta_q(&mut r)?;
            if diff_uv {
                v_dc_delta_q = read_delta_q(&mut r)?;
                v_ac_delta_q = read_delta_q(&mut r)?;
            } else {
                v_dc_delta_q = u_dc_delta_q;
                v_ac_delta_q = u_ac_delta_q;
            }
        }
        let using_qmatrix = r.flag()?;
        let (mut qm_y, mut qm_u, mut qm_v) = (15u8, 15u8, 15u8);
        if using_qmatrix {
            qm_y = r.bits(4)? as u8;
            qm_u = r.bits(4)? as u8;
            qm_v = if !seq.separate_uv_delta_q {
                qm_u
            } else {
                r.bits(4)? as u8
            };
        }

        // segmentation_params()
        if r.flag()? {
            return Err(StreamError::Unsupported("AV1 segmentation"));
        }

        // delta_q_params() & delta_lf_params()
        let mut delta_q_present = false;
        let mut delta_q_res = 0u8;
        if base_q_idx > 0 {
            delta_q_present = r.flag()?;
            if delta_q_present {
                delta_q_res = r.bits(2)? as u8;
            }
        }
        let mut delta_lf_present = false;
        let mut delta_lf_res = 0u8;
        let mut delta_lf_multi = false;
        if delta_q_present && !allow_intrabc {
            delta_lf_present = r.flag()?;
            if delta_lf_present {
                delta_lf_res = r.bits(2)? as u8;
                delta_lf_multi = r.flag()?;
            }
        }
        let coded_lossless = base_q_idx == 0
            && y_dc_delta_q == 0
            && u_dc_delta_q == 0
            && u_ac_delta_q == 0
            && v_dc_delta_q == 0
            && v_ac_delta_q == 0;

        // loop_filter_params(): inherit from primary_ref_frame or setup_past_independence() defaults.
        let mut filter_level = [0u8; 2];
        let mut filter_level_u = 0u8;
        let mut filter_level_v = 0u8;
        let mut sharpness_level = 0u8;
        let mut mode_ref_delta_enabled = false;
        let mut mode_ref_delta_update = false;
        let (mut ref_deltas, mut mode_deltas) = if primary_ref_frame == PRIMARY_REF_NONE {
            (
                DEFAULT_LOOP_FILTER_REF_DELTAS,
                DEFAULT_LOOP_FILTER_MODE_DELTAS,
            )
        } else {
            let slot = usize::from(ref_frame_idx[usize::from(primary_ref_frame)]);
            ref_lf_deltas[slot]
        };
        if !coded_lossless && !allow_intrabc {
            filter_level[0] = r.bits(6)? as u8;
            filter_level[1] = r.bits(6)? as u8;
            if filter_level[0] > 0 || filter_level[1] > 0 {
                filter_level_u = r.bits(6)? as u8;
                filter_level_v = r.bits(6)? as u8;
            }
            sharpness_level = r.bits(3)? as u8;
            mode_ref_delta_enabled = r.flag()?;
            if mode_ref_delta_enabled {
                mode_ref_delta_update = r.flag()?;
                if mode_ref_delta_update {
                    for d in &mut ref_deltas {
                        if r.flag()? {
                            *d = r.su(7)? as i8;
                        }
                    }
                    for d in &mut mode_deltas {
                        if r.flag()? {
                            *d = r.su(7)? as i8;
                        }
                    }
                }
            }
        }

        // cdef_params()
        let mut cdef_damping_minus_3 = 0u8;
        let mut cdef_bits = 0u8;
        let mut cdef_y_strengths = [0u8; 8];
        let mut cdef_uv_strengths = [0u8; 8];
        if !coded_lossless && !allow_intrabc && seq.enable_cdef {
            cdef_damping_minus_3 = r.bits(2)? as u8;
            cdef_bits = r.bits(2)? as u8;
            let count = 1usize << cdef_bits;
            for i in 0..count {
                let y_pri = r.bits(4)? as u8;
                let y_sec = r.bits(2)? as u8;
                cdef_y_strengths[i] = (y_pri << 2) | y_sec;
                let uv_pri = r.bits(4)? as u8;
                let uv_sec = r.bits(2)? as u8;
                cdef_uv_strengths[i] = (uv_pri << 2) | uv_sec;
            }
        }

        // lr_params() (AV1 §5.9.20): remap 2-bit wire codes via Remap_Lr_Type.
        let mut loop_restoration_fields = 0u16;
        if !coded_lossless && !allow_intrabc && seq.enable_restoration {
            let mut uses_lr = false;
            let mut uses_chroma_lr = false;
            let mut lr_types = [0u16; 3];
            for (p, dst) in lr_types.iter_mut().enumerate() {
                let lr_type = REMAP_LR_TYPE[r.bits(2)? as usize];
                *dst = lr_type;
                if lr_type != 0 {
                    uses_lr = true;
                    if p > 0 {
                        uses_chroma_lr = true;
                    }
                }
            }
            if uses_lr {
                let mut lr_unit_shift = r.bits(1)? as u16;
                if seq.use_128x128_superblock {
                    lr_unit_shift += 1;
                } else if lr_unit_shift != 0 {
                    lr_unit_shift += r.bits(1)? as u16;
                }
                let lr_uv_shift = if uses_chroma_lr {
                    u16::from(r.flag()?)
                } else {
                    0
                };
                loop_restoration_fields = lr_types[0]
                    | (lr_types[1] << 2)
                    | (lr_types[2] << 4)
                    | (lr_unit_shift << 6)
                    | (lr_uv_shift << 8);
            }
        }

        // tx_mode()
        let tx_mode = if coded_lossless {
            0
        } else if r.flag()? {
            2 // TX_MODE_SELECT
        } else {
            1 // TX_MODE_LARGEST
        };

        let frame_is_intra = matches!(frame_type, KEY_FRAME | INTRA_ONLY_FRAME);
        let reference_select = !frame_is_intra && r.flag()?;
        let mut skip_mode_present = false;
        if !frame_is_intra && !error_resilient_mode && seq.enable_order_hint && reference_select {
            // AV1 §5.9.22: skip_mode_present is only coded when at least one forward ref and one
            // backward ref exist relative to current order_hint.
            let oh_bits = seq.order_hint_bits_minus_1 + 1;
            let mut has_forward = false;
            let mut has_backward = false;
            for &idx in &ref_frame_idx {
                let dist = av1_relative_dist(
                    effective_ref_order_hints[usize::from(idx)],
                    order_hint,
                    oh_bits,
                );
                if dist < 0 {
                    has_forward = true;
                } else if dist > 0 {
                    has_backward = true;
                }
            }
            if has_forward && has_backward {
                skip_mode_present = r.flag()?;
            }
        }
        let allow_warped_motion =
            !frame_is_intra && !error_resilient_mode && seq.enable_warped_motion && r.flag()?;
        let reduced_tx_set = r.flag()?;

        // global_motion_params()
        if !frame_is_intra {
            for _ in 0..7 {
                let is_global = r.flag()?;
                if is_global {
                    return Err(StreamError::Unsupported("AV1 global motion"));
                }
            }
        }

        // film_grain_params() (AV1 §5.9.30)
        if seq.film_grain_params_present && (show_frame || showable_frame) && r.flag()? {
            return Err(StreamError::Unsupported("AV1 film grain synthesis"));
        }

        r.byte_align()?;
        Ok(Self {
            frame_type,
            show_frame,
            showable_frame,
            error_resilient_mode,
            disable_cdf_update,
            allow_screen_content_tools,
            force_integer_mv,
            disable_frame_end_update_cdf,
            width,
            height,
            order_hint,
            primary_ref_frame,
            refresh_frame_flags,
            ref_frame_idx,
            allow_high_precision_mv,
            interp_filter,
            is_motion_mode_switchable,
            use_ref_frame_mvs,
            allow_intrabc,
            uniform_tile_spacing,
            tile_cols,
            tile_rows,
            width_in_sbs_minus_1,
            height_in_sbs_minus_1,
            context_update_tile_id,
            tile_size_bytes_minus_1,
            base_q_idx,
            y_dc_delta_q,
            u_dc_delta_q,
            u_ac_delta_q,
            v_dc_delta_q,
            v_ac_delta_q,
            using_qmatrix,
            qm_y,
            qm_u,
            qm_v,
            delta_q_present,
            delta_q_res,
            delta_lf_present,
            delta_lf_res,
            delta_lf_multi,
            filter_level,
            filter_level_u,
            filter_level_v,
            sharpness_level,
            mode_ref_delta_enabled,
            mode_ref_delta_update,
            ref_deltas,
            mode_deltas,
            cdef_damping_minus_3,
            cdef_bits,
            cdef_y_strengths,
            cdef_uv_strengths,
            loop_restoration_fields,
            tx_mode,
            reference_select,
            skip_mode_present,
            allow_warped_motion,
            reduced_tx_set,
            tile_group_offset: r.byte_pos(),
        })
    }
}

fn tile_log2(blk_size: u32, target: u32) -> u32 {
    let mut k = 0u32;
    while (blk_size << k) < target {
        k += 1;
    }
    k
}

pub(crate) struct Av1TileGroup<'a> {
    pub data: &'a [u8],
    pub tg_start: u16,
    pub tg_end: u16,
    pub tiles: Vec<Av1TileSlice>,
}

/// Parses an AV1 `tile_group_obu` into per-tile byte offsets relative to `tile_group_bytes`.
pub(crate) fn parse_tile_group<'a>(
    fh: &Av1FrameHeader,
    tile_group_bytes: &'a [u8],
) -> Result<Av1TileGroup<'a>, StreamError> {
    let num_tiles = usize::from(fh.tile_cols) * usize::from(fh.tile_rows);
    if num_tiles == 0 || num_tiles > MAX_TILES_PER_FRAME {
        return Err(StreamError::NeedsKeyFrame("AV1 tile count out of range"));
    }
    let mut pos = 0usize;
    let (tg_start, tg_end) = if num_tiles > 1 {
        let mut r = RawBitReader::new(tile_group_bytes);
        let has_start_end = r.flag()?;
        let (start, end) = if has_start_end {
            let bits =
                (tile_log2(1, fh.tile_cols as u32) + tile_log2(1, fh.tile_rows as u32)) as u8;
            let s = r.bits(bits)? as usize;
            let e = r.bits(bits)? as usize;
            (s, e)
        } else {
            (0, num_tiles - 1)
        };
        r.byte_align()?;
        pos = r.byte_pos();
        (start, end)
    } else {
        (0, 0)
    };
    if tg_start > tg_end || tg_end >= num_tiles {
        return Err(StreamError::NeedsKeyFrame("invalid AV1 tile group range"));
    }
    let size_bytes = usize::from(fh.tile_size_bytes_minus_1) + 1;
    let mut tiles = Vec::with_capacity(tg_end - tg_start + 1);
    for tile_num in tg_start..=tg_end {
        let tile_row = (tile_num / usize::from(fh.tile_cols)) as u16;
        let tile_column = (tile_num % usize::from(fh.tile_cols)) as u16;
        let tile_size = if tile_num == tg_end {
            tile_group_bytes
                .len()
                .checked_sub(pos)
                .filter(|&n| n > 0)
                .ok_or(StreamError::NeedsKeyFrame("truncated AV1 last tile"))?
        } else {
            let header_end = pos
                .checked_add(size_bytes)
                .filter(|&end| end <= tile_group_bytes.len())
                .ok_or(StreamError::NeedsKeyFrame("truncated AV1 tile size"))?;
            let mut sz = 0u64;
            for b in 0..size_bytes {
                sz |= u64::from(tile_group_bytes[pos + b]) << (b * 8);
            }
            pos = header_end;
            sz.checked_add(1)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(StreamError::NeedsKeyFrame("AV1 tile size overflow"))?
        };
        let tile_end = pos
            .checked_add(tile_size)
            .filter(|&end| end <= tile_group_bytes.len())
            .ok_or(StreamError::NeedsKeyFrame("truncated AV1 tile data"))?;
        let data_offset = u32::try_from(pos)
            .map_err(|_| StreamError::NeedsKeyFrame("AV1 tile offset exceeds u32"))?;
        let data_size = u32::try_from(tile_size)
            .map_err(|_| StreamError::NeedsKeyFrame("AV1 tile size exceeds u32"))?;
        tiles.push(Av1TileSlice {
            data_offset,
            data_size,
            tile_row,
            tile_column,
        });
        pos = tile_end;
    }
    Ok(Av1TileGroup {
        data: tile_group_bytes,
        tg_start: tg_start as u16,
        tg_end: tg_end as u16,
        tiles,
    })
}

/// One ordered item extracted from an AV1 temporal unit so hidden reference frames and shown
/// frames are parsed, decoded, and committed in bitstream order.
pub(crate) enum Av1TuItem<'a> {
    SequenceHeader(&'a [u8]),
    Frame {
        header_payload: &'a [u8],
        embedded_tile_group: bool,
        tile_groups: Vec<&'a [u8]>,
    },
}

/// Splits an AV1 temporal unit into ordered sequence headers and per-frame OBU bundles.
pub(crate) fn split_temporal_unit(temporal_unit: &[u8]) -> Result<Vec<Av1TuItem<'_>>, StreamError> {
    let obus = split_obus(temporal_unit)?;
    let mut items = Vec::new();
    let mut pending_header: Option<&[u8]> = None;
    let mut pending_tgs: Vec<&[u8]> = Vec::new();
    let mut frame_count = 0usize;

    fn flush_pending<'a>(
        items: &mut Vec<Av1TuItem<'a>>,
        pending_header: &mut Option<&'a [u8]>,
        pending_tgs: &mut Vec<&'a [u8]>,
        frame_count: &mut usize,
    ) -> Result<(), StreamError> {
        if let Some(header_payload) = pending_header.take() {
            *frame_count += 1;
            if *frame_count > MAX_FRAMES_PER_TU {
                return Err(StreamError::NeedsKeyFrame(
                    "AV1 temporal unit has too many frames",
                ));
            }
            items.push(Av1TuItem::Frame {
                header_payload,
                embedded_tile_group: false,
                tile_groups: std::mem::take(pending_tgs),
            });
        }
        Ok(())
    }

    for obu in obus {
        match obu.kind {
            OBU_SEQUENCE_HEADER => {
                flush_pending(
                    &mut items,
                    &mut pending_header,
                    &mut pending_tgs,
                    &mut frame_count,
                )?;
                items.push(Av1TuItem::SequenceHeader(obu.payload));
            }
            OBU_FRAME_HEADER => {
                flush_pending(
                    &mut items,
                    &mut pending_header,
                    &mut pending_tgs,
                    &mut frame_count,
                )?;
                pending_header = Some(obu.payload);
            }
            OBU_TILE_GROUP => {
                if pending_header.is_none() {
                    return Err(StreamError::NeedsKeyFrame(
                        "AV1 tile group without frame header",
                    ));
                }
                if pending_tgs.len() >= MAX_TILE_GROUPS_PER_FRAME {
                    return Err(StreamError::NeedsKeyFrame("too many AV1 tile groups"));
                }
                pending_tgs.push(obu.payload);
            }
            OBU_FRAME => {
                flush_pending(
                    &mut items,
                    &mut pending_header,
                    &mut pending_tgs,
                    &mut frame_count,
                )?;
                frame_count += 1;
                if frame_count > MAX_FRAMES_PER_TU {
                    return Err(StreamError::NeedsKeyFrame(
                        "AV1 temporal unit has too many frames",
                    ));
                }
                items.push(Av1TuItem::Frame {
                    header_payload: obu.payload,
                    embedded_tile_group: true,
                    tile_groups: Vec::new(),
                });
            }
            _ => {}
        }
    }
    flush_pending(
        &mut items,
        &mut pending_header,
        &mut pending_tgs,
        &mut frame_count,
    )?;
    Ok(items)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Av1DecodeSequence {
    pub width: u32,
    pub height: u32,
    pub slots: usize,
}

pub(crate) struct Av1PicturePlan<'a> {
    pub sequence: Av1DecodeSequence,
    pub is_new_sequence: bool,
    pub seq: Av1SequenceHeader,
    pub frame: Av1FrameHeader,
    pub slot: usize,
    pub ref_slots: [Option<usize>; NUM_REF_FRAMES],
    pub tile_groups: Vec<Av1TileGroup<'a>>,
}

/// Decoder state machine for AV1 Main Profile 0 OBU temporal units.
pub(crate) struct Av1StreamState {
    seq: Option<Av1SequenceHeader>,
    open: Option<Av1DecodeSequence>,
    ref_slots: [Option<usize>; NUM_REF_FRAMES],
    ref_order_hints: [u8; NUM_REF_FRAMES],
    ref_dims: [(u32, u32); NUM_REF_FRAMES],
    ref_lf_deltas: [([i8; 8], [i8; 2]); NUM_REF_FRAMES],
    synced: bool,
}

impl Default for Av1StreamState {
    fn default() -> Self {
        Self {
            seq: None,
            open: None,
            ref_slots: [None; NUM_REF_FRAMES],
            ref_order_hints: [0; NUM_REF_FRAMES],
            ref_dims: [(0, 0); NUM_REF_FRAMES],
            ref_lf_deltas: [(
                DEFAULT_LOOP_FILTER_REF_DELTAS,
                DEFAULT_LOOP_FILTER_MODE_DELTAS,
            ); NUM_REF_FRAMES],
            synced: false,
        }
    }
}

impl Av1StreamState {
    pub(crate) fn reset(&mut self) {
        self.ref_slots = [None; NUM_REF_FRAMES];
        self.ref_order_hints = [0; NUM_REF_FRAMES];
        self.ref_dims = [(0, 0); NUM_REF_FRAMES];
        self.ref_lf_deltas = [(
            DEFAULT_LOOP_FILTER_REF_DELTAS,
            DEFAULT_LOOP_FILTER_MODE_DELTAS,
        ); NUM_REF_FRAMES];
        self.synced = false;
    }

    pub(crate) fn apply_sequence_header(&mut self, payload: &[u8]) -> Result<(), StreamError> {
        self.seq = Some(Av1SequenceHeader::parse(payload)?);
        Ok(())
    }

    pub(crate) fn plan_frame_excluding<'a>(
        &mut self,
        header_payload: &'a [u8],
        embedded_tile_group: bool,
        extra_tile_groups: &[&'a [u8]],
        pinned_mask: u64,
        extra_slots: usize,
    ) -> Result<Option<Av1PicturePlan<'a>>, StreamError> {
        let res = self.plan_frame_inner(
            header_payload,
            embedded_tile_group,
            extra_tile_groups,
            pinned_mask,
            extra_slots,
        );
        if res.is_err() && pinned_mask == 0 {
            self.reset();
        }
        res
    }

    fn plan_frame_inner<'a>(
        &mut self,
        header_payload: &'a [u8],
        embedded_tile_group: bool,
        extra_tile_groups: &[&'a [u8]],
        pinned_mask: u64,
        extra_slots: usize,
    ) -> Result<Option<Av1PicturePlan<'a>>, StreamError> {
        let seq = self
            .seq
            .clone()
            .ok_or(StreamError::NeedsKeyFrame("AV1 sequence header missing"))?;
        let frame = Av1FrameHeader::parse(
            &seq,
            header_payload,
            &self.ref_order_hints,
            &self.ref_dims,
            &self.ref_lf_deltas,
        )?;
        let mut raw_tile_groups: Vec<&'a [u8]> =
            Vec::with_capacity(usize::from(embedded_tile_group) + extra_tile_groups.len());
        if embedded_tile_group {
            raw_tile_groups.push(&header_payload[frame.tile_group_offset..]);
        }
        raw_tile_groups.extend_from_slice(extra_tile_groups);
        if raw_tile_groups.is_empty() {
            return Ok(None);
        }
        if raw_tile_groups.len() > MAX_TILE_GROUPS_PER_FRAME {
            return Err(StreamError::NeedsKeyFrame("too many AV1 tile groups"));
        }
        let is_key = frame.frame_type == KEY_FRAME;
        if !self.synced && !is_key {
            return Err(StreamError::NeedsKeyFrame("waiting for an AV1 key frame"));
        }
        let num_tiles = usize::from(frame.tile_cols) * usize::from(frame.tile_rows);
        if num_tiles == 0 || num_tiles > MAX_TILES_PER_FRAME {
            return Err(StreamError::NeedsKeyFrame("AV1 tile count out of range"));
        }
        let mut tile_groups = Vec::with_capacity(raw_tile_groups.len());
        let mut next_tile = 0usize;
        for raw_tg in raw_tile_groups {
            let tg = parse_tile_group(&frame, raw_tg)?;
            if usize::from(tg.tg_start) != next_tile {
                return Err(StreamError::NeedsKeyFrame(
                    "AV1 tile groups are out of order or overlapping",
                ));
            }
            next_tile = usize::from(tg.tg_end) + 1;
            tile_groups.push(tg);
        }
        if next_tile != num_tiles {
            return Err(StreamError::NeedsKeyFrame(
                "AV1 frame is missing tile groups",
            ));
        }
        let sequence = Av1DecodeSequence {
            width: seq.max_frame_width.max(frame.width),
            height: seq.max_frame_height.max(frame.height),
            slots: NUM_REF_FRAMES + 1,
        };
        let is_new_sequence = self.open.as_ref() != Some(&sequence);
        if is_new_sequence && !is_key {
            return Err(StreamError::NeedsKeyFrame(
                "AV1 sequence parameters changed without a key frame",
            ));
        }
        let ref_slots = if is_new_sequence || is_key {
            [None; NUM_REF_FRAMES]
        } else {
            self.ref_slots
        };
        if !matches!(frame.frame_type, KEY_FRAME | INTRA_ONLY_FRAME) {
            for &idx in &frame.ref_frame_idx {
                if ref_slots[usize::from(idx)].is_none() {
                    return Err(StreamError::NeedsKeyFrame(
                        "AV1 inter frame references missing DPB slot",
                    ));
                }
            }
        }
        let total_slots = sequence.slots + if is_new_sequence { 0 } else { extra_slots };
        let pinned = if is_new_sequence { 0 } else { pinned_mask };
        let slot = (0..total_slots)
            .find(|&s| {
                (s >= 64 || (pinned & (1u64 << s)) == 0)
                    && !ref_slots.iter().flatten().any(|&r| r == s)
            })
            .ok_or(StreamError::NeedsKeyFrame(
                "no free AV1 decode surface slot",
            ))?;
        Ok(Some(Av1PicturePlan {
            sequence,
            is_new_sequence,
            seq,
            frame,
            slot,
            ref_slots,
            tile_groups,
        }))
    }

    pub(crate) fn commit(&mut self, plan: Av1PicturePlan<'_>) {
        if plan.is_new_sequence || plan.frame.frame_type == KEY_FRAME {
            self.ref_slots = [None; NUM_REF_FRAMES];
            self.ref_order_hints = [0; NUM_REF_FRAMES];
            self.ref_dims = [(0, 0); NUM_REF_FRAMES];
            self.ref_lf_deltas = [(
                DEFAULT_LOOP_FILTER_REF_DELTAS,
                DEFAULT_LOOP_FILTER_MODE_DELTAS,
            ); NUM_REF_FRAMES];
        }
        self.open = Some(plan.sequence);
        self.synced = true;
        for (bit, slot) in self.ref_slots.iter_mut().enumerate() {
            if plan.frame.refresh_frame_flags & (1u8 << bit) != 0 {
                *slot = Some(plan.slot);
                self.ref_order_hints[bit] = plan.frame.order_hint;
                self.ref_dims[bit] = (plan.frame.width, plan.frame.height);
                self.ref_lf_deltas[bit] = (plan.frame.ref_deltas, plan.frame.mode_deltas);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AV1 Sequence Header OBU written for the encoder round-trips cleanly through our OBU
    /// splitter and SequenceHeader parser with exact dimensions and BT.709 / sRGB colour.
    #[test]
    fn av1_sequence_header_obu_round_trips_through_decoder_parser() {
        let seq = Av1EncoderSequence {
            level_idx: av1_level_idx(1920, 1080, 60, 8_000_000).unwrap(),
            width: 1920,
            height: 1080,
        };
        let mut unit = Vec::new();
        unit.extend_from_slice(&write_temporal_delimiter());
        unit.extend_from_slice(&write_sequence_header_obu(&seq));

        let obus = split_obus(&unit).unwrap();
        assert_eq!(obus.len(), 2);
        assert_eq!(obus[0].kind, OBU_TEMPORAL_DELIMITER);
        assert_eq!(obus[1].kind, OBU_SEQUENCE_HEADER);

        let parsed = Av1SequenceHeader::parse(obus[1].payload).unwrap();
        assert_eq!(parsed.profile, 0);
        assert_eq!(
            (parsed.max_frame_width, parsed.max_frame_height),
            (1920, 1080)
        );
        assert!(parsed.enable_order_hint);
        assert_eq!(parsed.order_hint_bits_minus_1, 7);
        assert_eq!(
            parsed.colour,
            Colour {
                full_range: false,
                matrix: 1,
                primaries: 1,
                transfer: 13,
            }
        );
    }

    /// AV1 encoder planner manages 8-slot reference refresh masks and recovers via RPI without a
    /// keyframe when an acknowledged reference slot survives.
    #[test]
    fn av1_planner_supports_multi_ref_and_rpi_recovery() {
        let settings = EncoderSettings {
            bitrate_bps: 6_000_000,
            fps: 60,
            max_qp: 36,
            intra_period: None,
        };
        let mut planner = Av1Planner::new(&settings, true, 4).unwrap();
        let f0 = planner.plan_tagged(1920, 1080, 100).unwrap();
        assert!(
            f0.is_key
                && f0.recovery
                && f0.refresh_frame_flags == 0xff
                && f0.primary_ref_frame == PRIMARY_REF_NONE
        );
        let f1 = planner.plan_tagged(1920, 1080, 200).unwrap();
        assert!(
            !f1.is_key && !f1.recovery && f1.primary_ref_frame == 0 && f1.ref_frame_idx[0] == 0
        );
        let f2 = planner.plan_tagged(1920, 1080, 300).unwrap();
        // After f1 refreshed DPB slot 1, primary_ref_frame MUST remain 0 (LAST_FRAME index into
        // ref_frame_idx[]), while ref_frame_idx[0] names DPB slot 1.
        assert_eq!(f2.primary_ref_frame, 0);
        assert_eq!(f2.ref_frame_idx[0], 1);

        assert!(planner.invalidate_after(200));
        let rec = planner.plan_tagged(1920, 1080, 400).unwrap();
        assert!(
            !rec.is_key && rec.recovery,
            "surviving acknowledged slot avoids keyframe"
        );
        assert_eq!(rec.primary_ref_frame, 0);
        let rec_dpb_slot = rec.ref_frame_idx[usize::from(rec.primary_ref_frame)];
        assert!(rec.ref_slots[usize::from(rec_dpb_slot)].is_some());

        // Idle refresh reusing capture_us = 400 aliases the earlier frame at 400, so invalidating
        // after 400 drops both aliased slots and falls back to an earlier unaliased reference.
        let idle = planner.plan_tagged(1920, 1080, 400).unwrap();
        assert!(!idle.is_key && !idle.recovery);
        assert!(planner.invalidate_after(400));
        let rec_alias = planner.plan_tagged(1920, 1080, 450).unwrap();
        assert!(!rec_alias.is_key && rec_alias.recovery);
        assert_eq!(rec_alias.primary_ref_frame, 0);
        assert_eq!(rec_alias.ref_frame_idx[0], rec_dpb_slot);

        assert!(!planner.invalidate_after(50));
        let key = planner.plan_tagged(1920, 1080, 500).unwrap();
        assert!(key.is_key && key.recovery);
    }

    /// Invalidating after T1 after encoding T2 must not unwind `max_capture_us` downward to T1:
    /// an idle recovery re-encoding T2 stays aliased so a late feedback for T2 cannot treat the
    /// unreceived recovery frame as acknowledged.
    #[test]
    fn av1_planner_keeps_max_capture_us_monotonic_across_invalidation() {
        let settings = EncoderSettings {
            bitrate_bps: 6_000_000,
            fps: 60,
            max_qp: 36,
            intra_period: None,
        };
        let mut planner = Av1Planner::new(&settings, true, 4).unwrap();
        let f1 = planner.plan_tagged(1920, 1080, 100).unwrap();
        assert!(f1.is_key);
        let _f2 = planner.plan_tagged(1920, 1080, 200).unwrap();

        assert!(planner.invalidate_after(100));
        let rec_idle = planner.plan_tagged(1920, 1080, 200).unwrap();
        assert!(!rec_idle.is_key && rec_idle.recovery);
        assert_eq!(rec_idle.primary_ref_frame, 0);
        assert_eq!(rec_idle.ref_frame_idx[0], 0);

        // Late feedback for frame 2 (T2=200) must evict the aliased idle recovery slot (slot 1)
        // and fall back exclusively to the unaliased keyframe slot (slot 0, T1=100).
        assert!(planner.invalidate_after(200));
        let next = planner.plan_tagged(1920, 1080, 300).unwrap();
        assert!(!next.is_key && next.recovery);
        assert_eq!(next.primary_ref_frame, 0);
        assert_eq!(next.ref_frame_idx[0], 0);
        assert!(next.ref_slots[0].is_some());
        assert!(next.ref_slots[1].is_none());
    }

    fn read_bits_at(data: &[u8], bit_offset: u32, count: u8) -> u32 {
        let mut r = RawBitReader::new(data);
        r.skip(bit_offset as usize).unwrap();
        r.bits(count).unwrap()
    }

    /// Packed Frame Header OBUs emitted for VA-API AV1 encoding round-trip through our own
    /// decoder parser for both keyframes and inter frames, with exact BRC bit offsets.
    #[test]
    fn av1_packed_frame_header_obu_round_trips_and_reports_exact_offsets() {
        let settings = EncoderSettings {
            bitrate_bps: 8_000_000,
            fps: 60,
            max_qp: 36,
            intra_period: None,
        };
        let mut planner = Av1Planner::new(&settings, true, 4).unwrap();
        let key = planner.plan_tagged(1920, 1080, 100).unwrap();
        let inter = planner.plan_tagged(1920, 1080, 200).unwrap();
        let seq_obu = write_sequence_header_obu(&key.sequence);
        let seq = Av1SequenceHeader::parse(split_obus(&seq_obu).unwrap()[0].payload).unwrap();
        let default_lf = [(
            DEFAULT_LOOP_FILTER_REF_DELTAS,
            DEFAULT_LOOP_FILTER_MODE_DELTAS,
        ); NUM_REF_FRAMES];

        for plan in [&key, &inter] {
            let packed = write_frame_header_obu(plan, 128, [1, 1], 2);
            assert_eq!(packed.byte_offset_frame_hdr_obu_size, 1);
            assert_eq!(
                packed.size_in_bits_frame_hdr_obu,
                (packed.obu.len() * 8) as u32
            );
            assert_eq!(packed.size_in_bits_cdef_params, 16);
            assert_eq!(read_bits_at(&packed.obu, packed.bit_offset_qindex, 8), 128);
            assert_eq!(
                read_bits_at(&packed.obu, packed.bit_offset_segmentation, 1),
                0
            );
            assert_eq!(
                read_bits_at(&packed.obu, packed.bit_offset_loopfilter_params, 12),
                (1 << 6) | 1
            );
            assert_eq!(
                read_bits_at(&packed.obu, packed.bit_offset_cdef_params, 4),
                2 << 2
            );

            let obus = split_obus(&packed.obu).unwrap();
            assert_eq!(obus.len(), 1);
            assert_eq!(obus[0].kind, OBU_FRAME_HEADER);
            let parsed = Av1FrameHeader::parse(
                &seq,
                obus[0].payload,
                &[0; NUM_REF_FRAMES],
                &[(1920, 1080); NUM_REF_FRAMES],
                &default_lf,
            )
            .unwrap();
            assert_eq!(
                parsed.frame_type,
                if plan.is_key { KEY_FRAME } else { INTER_FRAME }
            );
            assert!(parsed.show_frame);
            assert_eq!(parsed.order_hint, plan.order_hint);
            assert_eq!(parsed.primary_ref_frame, plan.primary_ref_frame);
            assert_eq!(parsed.refresh_frame_flags, plan.refresh_frame_flags);
            assert_eq!(parsed.base_q_idx, 128);
            assert_eq!(parsed.filter_level, [1, 1]);
            assert_eq!(parsed.cdef_damping_minus_3, 2);
            assert_eq!(parsed.tx_mode, 2);
            assert!(parsed.reduced_tx_set);
            if !plan.is_key {
                assert_eq!(parsed.ref_frame_idx, plan.ref_frame_idx);
            }
        }
    }

    fn wrap_obu(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 4);
        out.push((kind << 3) | 0x02);
        write_leb128(payload.len() as u64, &mut out);
        out.extend_from_slice(payload);
        out
    }

    /// Verifies AV1 §5.9.20 `Remap_Lr_Type`, 128x128 `lr_unit_shift`, §5.9.22 `skip_mode_present`,
    /// §5.9.2 `disable_frame_end_update_cdf` / `ref_order_hint` gating, §7.8 `set_frame_refs`,
    /// §5.9.7 `frame_size_with_refs` RPR dimensions, and §5.9.11 default `ref_deltas`.
    #[test]
    fn av1_frame_header_parses_lr_remap_skip_mode_short_refs_and_rpr() {
        let mut sw = RawBitWriter::default();
        sw.bits(0, 3); // profile 0
        sw.flag(false); // still
        sw.flag(false); // reduced_still
        sw.flag(false); // timing
        sw.flag(false); // initial_display_delay
        sw.bits(0, 5); // op_cnt_minus_1
        sw.bits(0, 12); // op_idc
        sw.bits(8, 5); // level 4.0
        sw.flag(false); // tier
        sw.bits(10, 4); // width_bits = 11
        sw.bits(10, 4); // height_bits = 11
        sw.bits(1919, 11); // max_w = 1920
        sw.bits(1079, 11); // max_h = 1080
        sw.flag(false); // frame_id_numbers
        sw.flag(true); // use_128x128_superblock = true
        sw.flag(false); // filter_intra
        sw.flag(false); // intra_edge
        sw.flag(false); // interintra
        sw.flag(false); // masked
        sw.flag(false); // warped
        sw.flag(false); // dual_filter
        sw.flag(true); // enable_order_hint
        sw.flag(false); // jnt_comp
        sw.flag(false); // ref_frame_mvs
        sw.flag(true); // seq_choose_sct
        sw.flag(true); // seq_choose_int_mv
        sw.bits(7, 3); // order_hint_bits_minus_1 = 7
        sw.flag(false); // superres
        sw.flag(false); // cdef
        sw.flag(true); // enable_restoration = true
        sw.flag(false); // high_bitdepth
        sw.flag(false); // mono
        sw.flag(false); // color_desc
        sw.flag(false); // color_range
        sw.bits(0, 2); // chroma_sample_pos
        sw.flag(false); // separate_uv_delta_q
        sw.flag(false); // film_grain
        sw.trailing_bits();
        let seq = Av1SequenceHeader::parse(&sw.bytes).unwrap();

        // Build an INTER_FRAME using short signaling, RPR from ref 0, LR types [1, 2, 3]
        // (remapped -> [3, 1, 2]), skip_mode_present = true, disable_cdf_update = true.
        let mut fw = RawBitWriter::default();
        fw.flag(false); // show_existing
        fw.bits(u32::from(INTER_FRAME), 2);
        fw.flag(true); // show_frame
        fw.flag(false); // error_resilient_mode
        fw.flag(true); // disable_cdf_update = 1 => disable_frame_end_update_cdf MUST be true
        fw.flag(false); // allow_screen_content_tools
        fw.flag(true); // frame_size_override = 1
        fw.bits(10, 8); // order_hint = 10
        fw.bits(u32::from(PRIMARY_REF_NONE), 3); // primary_ref_frame = NONE
        fw.bits(0x04, 8); // refresh_frame_flags
        fw.flag(true); // frame_refs_short_signaling = 1
        fw.bits(1, 3); // last_frame_idx = slot 1 (oh = 8)
        fw.bits(0, 3); // gold_frame_idx = slot 0 (oh = 4)
                       // frame_size_with_refs: found_ref = 1 on index 0 (LAST_FRAME -> slot 1, dims 960x540)
        fw.flag(true);
        // render_size omitted when found_ref == 1
        fw.flag(false); // allow_high_precision_mv
        fw.flag(false); // is_filter_switchable
        fw.bits(0, 2); // interp_filter
        fw.flag(false); // is_motion_mode_switchable
                        // disable_frame_end_update_cdf omitted when disable_cdf_update == 1
                        // tile_info(): 960x540 -> 8x5 128x128 SBs, uniform=1, log2_c=0, log2_r=0
        fw.flag(true);
        fw.flag(false);
        fw.flag(false);
        // quantization_params()
        fw.bits(64, 8); // base_q_idx
        fw.flag(false);
        fw.flag(false);
        fw.flag(false);
        fw.flag(false); // using_qmatrix
        fw.flag(false); // segmentation_enabled
        fw.flag(false); // delta_q_present
                        // loop_filter_params()
        fw.bits(0, 6);
        fw.bits(0, 6);
        fw.bits(0, 3);
        fw.flag(false);
        // lr_params(): Y=1 (SWITCHABLE=3), U=2 (WIENER=1), V=3 (SGRPROJ=2), lr_unit_shift=0 (+1 for 128sb => 1), uv_shift=1
        fw.bits(1, 2);
        fw.bits(2, 2);
        fw.bits(3, 2);
        fw.bits(0, 1);
        fw.flag(true);
        // tx_mode(), reference_select = 1, skip_mode_present = 1 (oh 10 has past 8 and future 12)
        fw.flag(true);
        fw.flag(true); // reference_select = 1
        fw.flag(true); // skip_mode_present = 1
        fw.flag(false); // reduced_tx_set
        for _ in 0..7 {
            fw.flag(false); // global_motion
        }
        fw.trailing_bits();

        let ref_oh = [4, 8, 6, 12, 16, 2, 14, 1];
        let mut ref_dims = [(1920, 1080); NUM_REF_FRAMES];
        ref_dims[1] = (960, 540);
        let default_lf = [(
            DEFAULT_LOOP_FILTER_REF_DELTAS,
            DEFAULT_LOOP_FILTER_MODE_DELTAS,
        ); NUM_REF_FRAMES];

        let fh = Av1FrameHeader::parse(&seq, &fw.bytes, &ref_oh, &ref_dims, &default_lf).unwrap();
        assert_eq!((fh.width, fh.height), (960, 540));
        assert!(fh.disable_frame_end_update_cdf);
        assert!(fh.skip_mode_present);
        assert_eq!(fh.ref_deltas, DEFAULT_LOOP_FILTER_REF_DELTAS);
        // set_frame_refs: LAST=1(8), GOLD=0(4), ALTREF=4(16), BWDREF=3(12), ALTREF2=6(14), LAST2=2(6), LAST3=5(2).
        assert_eq!(fh.ref_frame_idx, [1, 2, 5, 0, 3, 6, 4]);
        // Remapped LR types: Y=3, U=1, V=2, unit_shift=1 (128x128 sb), uv_shift=1.
        let expected_lr = 3u16 | (1 << 2) | (2 << 4) | (1 << 6) | (1 << 8);
        assert_eq!(fh.loop_restoration_fields, expected_lr);

        // Error-resilient INTRA_ONLY_FRAME with refresh_frame_flags != 0xff MUST consume 8*8 ref_order_hint bits.
        let mut iw = RawBitWriter::default();
        iw.flag(false); // show_existing
        iw.bits(u32::from(INTRA_ONLY_FRAME), 2);
        iw.flag(true); // show_frame
        iw.flag(true); // error_resilient_mode = 1
        iw.flag(false); // disable_cdf_update
        iw.flag(false); // allow_screen_content_tools
        iw.flag(false); // frame_size_override
        iw.bits(20, 8); // order_hint
        iw.bits(0x01, 8); // refresh_frame_flags != 0xff
        for i in 0..8u32 {
            iw.bits(i, 8); // ref_order_hint[0..8]
        }
        iw.flag(false); // render_and_frame_size_different
        iw.flag(false); // disable_frame_end_update_cdf
        iw.flag(true); // uniform_tile_spacing
        iw.flag(false); // cols
        iw.flag(false); // rows
        iw.bits(80, 8); // base_q_idx
        iw.flag(false);
        iw.flag(false);
        iw.flag(false);
        iw.flag(false); // qmatrix
        iw.flag(false); // seg
        iw.flag(false); // delta_q
        iw.bits(0, 6);
        iw.bits(0, 6);
        iw.bits(0, 3);
        iw.flag(false); // lf
        iw.bits(0, 2);
        iw.bits(0, 2);
        iw.bits(0, 2); // lr none
        iw.flag(false); // tx_mode
        iw.flag(true); // reduced_tx_set
        iw.trailing_bits();

        let intra =
            Av1FrameHeader::parse(&seq, &iw.bytes, &ref_oh, &ref_dims, &default_lf).unwrap();
        assert_eq!(intra.frame_type, INTRA_ONLY_FRAME);
        assert_eq!(intra.base_q_idx, 80);
        assert!(intra.reduced_tx_set);
    }

    /// Multi-frame temporal units containing a hidden reference frame followed by a shown inter
    /// frame must split into separate items and commit the hidden frame before planning the shown one.
    #[test]
    fn av1_multi_frame_temporal_unit_splits_hidden_and_shown_frames_and_enforces_caps() {
        let enc_seq = Av1EncoderSequence {
            level_idx: 8,
            width: 320,
            height: 240,
        };
        let seq_obu = write_sequence_header_obu(&enc_seq);

        // Hidden KEY_FRAME (show_frame = 0, showable_frame = 1, refresh_frame_flags = 0xff) as OBU_FRAME.
        let mut hidden_w = RawBitWriter::default();
        hidden_w.flag(false); // show_existing
        hidden_w.bits(u32::from(KEY_FRAME), 2);
        hidden_w.flag(false); // show_frame = 0
        hidden_w.flag(true); // showable_frame = 1
        hidden_w.flag(false); // error_resilient_mode
        hidden_w.flag(false); // disable_cdf_update
        hidden_w.flag(false); // allow_screen_content_tools
        hidden_w.flag(false); // frame_size_override
        hidden_w.bits(1, 8); // order_hint = 1
        hidden_w.bits(0xff, 8); // refresh_frame_flags = 0xff
        hidden_w.flag(false); // render_and_frame_size_different
        hidden_w.flag(false); // disable_frame_end_update_cdf
        hidden_w.flag(true); // uniform_tile_spacing
        hidden_w.flag(false); // cols
        hidden_w.flag(false); // rows
        hidden_w.bits(64, 8); // base_q_idx
        hidden_w.flag(false);
        hidden_w.flag(false);
        hidden_w.flag(false);
        hidden_w.flag(false); // qmatrix
        hidden_w.flag(false); // seg
        hidden_w.flag(false); // delta_q
        hidden_w.bits(0, 6);
        hidden_w.bits(0, 6);
        hidden_w.bits(0, 3);
        hidden_w.flag(false); // lf
        hidden_w.bits(0, 2);
        hidden_w.bits(0, 2);
        hidden_w.bits(0, 4);
        hidden_w.bits(0, 2);
        hidden_w.bits(0, 4);
        hidden_w.bits(0, 2); // cdef
        hidden_w.flag(true); // tx_mode
        hidden_w.flag(true); // reduced_tx_set
                             // OBU_FRAME byte-aligns to tile_group_obu (no trailing_bits before tile data).
        if hidden_w.used != 0 {
            hidden_w.used = 0;
        }
        hidden_w.bytes.push(0xde); // 1-byte dummy tile payload
        let hidden_obu = wrap_obu(OBU_FRAME, &hidden_w.bytes);

        // Shown INTER_FRAME referencing slot 0 as OBU_FRAME_HEADER + OBU_TILE_GROUP.
        let plan_inter = Av1FramePlan {
            sequence: enc_seq,
            is_new_size: false,
            is_key: false,
            recovery: false,
            order_hint: 2,
            recon_slot: 1,
            refresh_frame_flags: 0x02,
            primary_ref_frame: 0,
            ref_slots: [Some(0), None, None, None, None, None, None, None],
            ref_frame_idx: [0; 7],
            sequence_header_obu: None,
            rate: Rate::new(4_000_000, 60, 36).unwrap(),
        };
        let shown_fh = write_frame_header_obu(&plan_inter, 96, [0, 0], 2).obu;
        let shown_tg = wrap_obu(OBU_TILE_GROUP, &[0xad]);

        let mut tu = Vec::new();
        tu.extend_from_slice(&write_temporal_delimiter());
        tu.extend_from_slice(&seq_obu);
        tu.extend_from_slice(&hidden_obu);
        tu.extend_from_slice(&shown_fh);
        tu.extend_from_slice(&shown_tg);

        let items = split_temporal_unit(&tu).unwrap();
        assert_eq!(items.len(), 3);
        let mut state = Av1StreamState::default();
        let mut decoded_show_flags = Vec::new();
        for item in items {
            match item {
                Av1TuItem::SequenceHeader(payload) => state.apply_sequence_header(payload).unwrap(),
                Av1TuItem::Frame {
                    header_payload,
                    embedded_tile_group,
                    tile_groups,
                } => {
                    let plan = state
                        .plan_frame_excluding(
                            header_payload,
                            embedded_tile_group,
                            &tile_groups,
                            0,
                            0,
                        )
                        .unwrap()
                        .unwrap();
                    decoded_show_flags.push((
                        plan.frame.show_frame,
                        plan.frame.order_hint,
                        plan.slot,
                    ));
                    state.commit(plan);
                }
            }
        }
        assert_eq!(decoded_show_flags, vec![(false, 1, 0), (true, 2, 1)]);

        // Oversized sequence header (>8192) must be rejected cleanly before surface allocation.
        let mut huge = RawBitWriter::default();
        huge.bits(0, 3);
        huge.flag(false);
        huge.flag(true); // reduced_still_picture_header
        huge.bits(8, 5); // level
        huge.bits(15, 4); // 16-bit width
        huge.bits(15, 4); // 16-bit height
        huge.bits(65535, 16); // 65536 px > MAX_AV1_DIM
        huge.bits(65535, 16);
        huge.trailing_bits();
        assert!(matches!(
            Av1SequenceHeader::parse(&huge.bytes),
            Err(StreamError::NeedsKeyFrame(_))
        ));
    }

    /// AV1 §5.9.15 permits up to 64 tile columns/rows while `VADecPictureParameterBufferAV1`
    /// stores only the first 63 widths/heights (the 64th is implied). Parsing a 64-column frame
    /// must consume all 64 column entries without desyncing subsequent header syntax.
    #[test]
    fn av1_tile_info_parses_64_tile_columns_without_off_by_one_desync() {
        let enc_seq = Av1EncoderSequence {
            level_idx: 16,
            width: 4096, // 64 superblocks of 64x64 -> 64 non-uniform 1-SB columns
            height: 64,  // 1 superblock row
        };
        let seq_obu = write_sequence_header_obu(&enc_seq);
        let seq = Av1SequenceHeader::parse(split_obus(&seq_obu).unwrap()[0].payload).unwrap();

        let mut fw = RawBitWriter::default();
        fw.flag(false); // show_existing
        fw.bits(u32::from(KEY_FRAME), 2);
        fw.flag(true); // show_frame (implies error_resilient=1, refresh=0xff)
        fw.flag(false); // disable_cdf_update
        fw.flag(false); // allow_screen_content_tools
        fw.flag(false); // frame_size_override
        fw.bits(0, 8); // order_hint
        fw.flag(false); // render_and_frame_size_different
        fw.flag(false); // disable_frame_end_update_cdf
                        // tile_info(): uniform_tile_spacing = 1, 64 SBs wide -> min_log2_cols=0, max_log2_cols=6.
                        // Emit 6 '1' bits to select log2_c = 6 (64 tile columns), 1 SB row (max_log2_rows = 0).
        fw.flag(true); // uniform_tile_spacing = 1
        for _ in 0..6 {
            fw.flag(true); // increment_tile_cols_log2 -> 6 (64 columns)
        }
        // context_update_tile_id (6 bits) + tile_size_bytes_minus_1 (2 bits)
        fw.bits(63, 6);
        fw.bits(1, 2);
        // quantization_params(): base_q_idx = 42
        fw.bits(42, 8);
        fw.flag(false);
        fw.flag(false);
        fw.flag(false);
        fw.flag(false); // using_qmatrix
        fw.flag(false); // segmentation
        fw.flag(false); // delta_q
        fw.bits(0, 6);
        fw.bits(0, 6);
        fw.bits(0, 3);
        fw.flag(false); // loop_filter
        fw.bits(1, 2);
        fw.bits(0, 2);
        fw.bits(0, 4);
        fw.bits(0, 2);
        fw.bits(0, 4);
        fw.bits(0, 2); // cdef
        fw.flag(false); // tx_mode
        fw.flag(true); // reduced_tx_set
        fw.trailing_bits();

        let default_lf = [(
            DEFAULT_LOOP_FILTER_REF_DELTAS,
            DEFAULT_LOOP_FILTER_MODE_DELTAS,
        ); NUM_REF_FRAMES];
        let fh = Av1FrameHeader::parse(
            &seq,
            &fw.bytes,
            &[0; NUM_REF_FRAMES],
            &[(4096, 64); NUM_REF_FRAMES],
            &default_lf,
        )
        .unwrap();
        assert_eq!(fh.tile_cols, 64);
        assert_eq!(fh.tile_rows, 1);
        assert_eq!(fh.context_update_tile_id, 63);
        assert_eq!(fh.base_q_idx, 42);
        assert_eq!(fh.cdef_damping_minus_3, 1);
        assert!(fh.reduced_tx_set);
    }
}
