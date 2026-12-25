//! Portable Long-Term Reference (LTR) tracking for OpenH264 loss recovery.
//!
//! Inspects OpenH264's emitted H.264 Annex-B SPS/PPS/slice headers so `LtrHistory` records ONLY
//! actual LTR-marked frames (`long_term_reference_flag = 1` on IDR, or MMCO 3 / MMCO 6 on
//! non-IDR reference frames), maintains the exact live LTR slot table across MMCO evictions,
//! tracks idle-refresh timestamp aliasing, and verifies that a requested LTR recovery frame
//! actually modified its reference list to predict from the acknowledged LTR picture.

use crate::abi::{recovery_type, LtrMarkingFeedback, LtrRecoverRequest};
use std::collections::VecDeque;

const MAX_SHORT_TERM_TRACKED: usize = 16;
/// Fallback `MaxFrameNum` when no SPS has been parsed yet (`uiLog2MaxFrameNum = 12`).
const DEFAULT_MAX_FRAME_NUM: i32 = 1 << 12;
/// H.264 `idr_pic_id` wraps modulo 65536 (16-bit).
const IDR_PIC_ID_MASK: u32 = 0xffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LtrSlot {
    ltr_idx: u32,
    timestamp_ms: i64,
    idr_pic_id: u32,
    frame_num: i32,
    aliased: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShortTermRecord {
    frame_num: i32,
    timestamp_ms: i64,
    aliased: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpsInfo {
    separate_colour_plane_flag: bool,
    log2_max_frame_num_minus4: u32,
    pic_order_cnt_type: u32,
    log2_max_pic_order_cnt_lsb_minus4: u32,
    delta_pic_order_always_zero_flag: bool,
    frame_mbs_only_flag: bool,
}

impl SpsInfo {
    fn max_frame_num(self) -> i32 {
        1i32 << (self.log2_max_frame_num_minus4 + 4)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PpsInfo {
    bottom_field_pic_order_in_frame_present_flag: bool,
    num_ref_idx_l0_default_active_minus1: u32,
    weighted_pred_flag: bool,
    weighted_bipred_idc: u32,
    redundant_pic_cnt_present_flag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefModOp {
    ShortTerm,
    LongTerm(u32),
}

#[derive(Default, Debug)]
struct ParsedSlice {
    is_idr: bool,
    slice_type: u32,
    frame_num: u32,
    idr_pic_id: Option<u32>,
    num_ref_idx_l0_active: u32,
    l0_mods: Vec<RefModOp>,
    marked_ltr_idx: Option<u32>,
    evicted_ltr: Vec<u32>,
    converted_ltr: Vec<(u32, u32)>,
    max_ltr_plus1: Option<u32>,
    cleared_all: bool,
}

impl ParsedSlice {
    fn is_intra(&self) -> bool {
        self.slice_type == 2 || self.slice_type == 4
    }

    /// True when this inter slice's active L0 reference list is explicitly reordered to predict
    /// exclusively from the acknowledged long-term picture `target_ltr_idx`.
    fn only_references_ltr(&self, target_ltr_idx: u32) -> bool {
        if self.is_intra() || self.slice_type == 1 || self.num_ref_idx_l0_active == 0 {
            return false;
        }
        let active = self.num_ref_idx_l0_active as usize;
        self.l0_mods.len() >= active
            && self.l0_mods[..active]
                .iter()
                .all(|op| *op == RefModOp::LongTerm(target_ltr_idx))
    }
}

/// Tracks OpenH264's actual Long-Term Reference (LTR) slots in the active IDR epoch so transport
/// ack timestamps translate into valid `SLTRRecoverRequest` / `SLTRMarkingFeedback` frame numbers
/// without ever naming non-LTR or unacknowledged frames.
#[derive(Default, Debug)]
pub struct LtrHistory {
    has_idr: bool,
    idr_pic_id: u32,
    next_frame_num: i32,
    last_frame_num: i32,
    max_timestamp_ms: Option<i64>,
    pending_recovery_ltr_idx: Option<u32>,
    sps: Option<SpsInfo>,
    pps: Option<PpsInfo>,
    ltr_slots: Vec<LtrSlot>,
    short_term: VecDeque<ShortTermRecord>,
}

impl LtrHistory {
    /// Records one encoded Annex-B access unit produced by OpenH264, updating the active LTR slot
    /// table from the bitstream's actual `dec_ref_pic_marking` syntax.
    ///
    /// Returns `true` when this frame is a genuine recovery picture: either an IDR (`is_key`) or
    /// a non-IDR frame whose inter slices actually modified L0 to reference `requested_ltr_idx`.
    pub fn record_encoded(
        &mut self,
        timestamp_ms: i64,
        is_key: bool,
        annexb: &[u8],
        requested_ltr_idx: Option<u32>,
    ) -> bool {
        let slices = self.inspect_access_unit(annexb);
        let first_slice = slices.as_deref().and_then(|s| s.first());
        let effective_key = is_key || first_slice.is_some_and(|s| s.is_idr) || !self.has_idr;
        let max_frame_num = self
            .sps
            .map(SpsInfo::max_frame_num)
            .unwrap_or(DEFAULT_MAX_FRAME_NUM);

        if effective_key {
            self.idr_pic_id = first_slice
                .and_then(|s| s.idr_pic_id)
                .map(|id| id & IDR_PIC_ID_MASK)
                .unwrap_or_else(|| {
                    if self.has_idr {
                        self.idr_pic_id.wrapping_add(1) & IDR_PIC_ID_MASK
                    } else {
                        0
                    }
                });
            self.has_idr = true;
            self.ltr_slots.clear();
            self.short_term.clear();
            self.max_timestamp_ms = Some(timestamp_ms);
            let frame_num = first_slice.map(|s| s.frame_num as i32).unwrap_or(0);
            self.last_frame_num = frame_num;
            self.next_frame_num = (frame_num + 1) % max_frame_num;
            if let Some(ltr_idx) = first_slice.and_then(|s| s.marked_ltr_idx) {
                self.upsert_ltr(LtrSlot {
                    ltr_idx,
                    timestamp_ms,
                    idr_pic_id: self.idr_pic_id,
                    frame_num,
                    aliased: false,
                });
            } else {
                self.short_term.push_back(ShortTermRecord {
                    frame_num,
                    timestamp_ms,
                    aliased: false,
                });
            }
            return is_key || first_slice.is_some_and(|s| s.is_idr);
        }

        // Detect idle-refresh / same-millisecond timestamp aliasing across EVERY encoded frame in
        // the epoch so a lost refresh sharing `timestamp_ms = T` with an earlier acked LTR is
        // never treated as acknowledged.
        let (track_ms, aliased) = match self.max_timestamp_ms {
            Some(max_ms) if timestamp_ms <= max_ms => {
                for slot in &mut self.ltr_slots {
                    if slot.timestamp_ms >= timestamp_ms {
                        slot.aliased = true;
                    }
                }
                for st in &mut self.short_term {
                    if st.timestamp_ms >= timestamp_ms {
                        st.aliased = true;
                    }
                }
                (max_ms, true)
            }
            _ => {
                self.max_timestamp_ms = Some(timestamp_ms);
                (timestamp_ms, false)
            }
        };

        let frame_num = first_slice
            .map(|s| s.frame_num as i32)
            .unwrap_or(self.next_frame_num);
        self.last_frame_num = frame_num;
        self.next_frame_num = (frame_num + 1) % max_frame_num;

        let accepted_ltr_recovery = requested_ltr_idx.is_some_and(|target| {
            slices.as_ref().is_some_and(|slices| {
                !slices.is_empty()
                    && slices
                        .iter()
                        .all(|slice| slice.is_intra() || slice.only_references_ltr(target))
            })
        });

        let mut marked_current_as_ltr = false;
        if let Some(slice) = first_slice {
            if slice.cleared_all {
                self.ltr_slots.clear();
                self.short_term.clear();
            }
            for &evicted in &slice.evicted_ltr {
                self.ltr_slots.retain(|slot| slot.ltr_idx != evicted);
            }
            if let Some(max_plus1) = slice.max_ltr_plus1 {
                self.ltr_slots.retain(|slot| slot.ltr_idx < max_plus1);
            }
            for &(diff_minus1, lt_idx) in &slice.converted_ltr {
                let target_fn = (frame_num - (diff_minus1 as i32 + 1)).rem_euclid(max_frame_num);
                if let Some(st) = self
                    .short_term
                    .iter()
                    .rev()
                    .find(|r| r.frame_num == target_fn)
                    .copied()
                {
                    self.upsert_ltr(LtrSlot {
                        ltr_idx: lt_idx,
                        timestamp_ms: st.timestamp_ms,
                        idr_pic_id: self.idr_pic_id,
                        frame_num: st.frame_num,
                        aliased: st.aliased,
                    });
                } else {
                    self.ltr_slots.retain(|slot| slot.ltr_idx != lt_idx);
                }
            }
            if let Some(lt_idx) = slice.marked_ltr_idx {
                self.upsert_ltr(LtrSlot {
                    ltr_idx: lt_idx,
                    timestamp_ms: track_ms,
                    idr_pic_id: self.idr_pic_id,
                    frame_num,
                    aliased,
                });
                marked_current_as_ltr = true;
            }
        }

        if !marked_current_as_ltr {
            if self.short_term.len() >= MAX_SHORT_TERM_TRACKED {
                self.short_term.pop_front();
            }
            self.short_term.push_back(ShortTermRecord {
                frame_num,
                timestamp_ms: track_ms,
                aliased,
            });
        }

        accepted_ltr_recovery
    }

    /// Marks that an LTR recovery P-frame referencing `ltr_idx` has been requested for the next
    /// encoded picture.
    pub fn mark_recovery_pending(&mut self, ltr_idx: u32) {
        self.pending_recovery_ltr_idx = Some(ltr_idx);
    }

    /// Consumes and returns the pending LTR recovery target slot (if any). Must be called before
    /// any fallible encode step so a failed encode never leaks stale recovery state into a later
    /// frame.
    pub fn take_recovery(&mut self) -> Option<u32> {
        self.pending_recovery_ltr_idx.take()
    }

    /// Invalidates any LTR slots after (or aliased at) `last_correct_timestamp_ms` and builds an
    /// `SLTRRecoverRequest` referencing the newest surviving acknowledged LTR frame in the current
    /// IDR epoch, along with its `long_term_frame_idx`. Returns `None` if no acknowledged LTR
    /// survives (caller falls back to IDR).
    pub fn prepare_recovery_request(
        &mut self,
        last_correct_timestamp_ms: i64,
    ) -> Option<(LtrRecoverRequest, u32)> {
        self.ltr_slots
            .retain(|slot| !is_unacked(slot, last_correct_timestamp_ms));
        let slot = self.newest_acked_slot(last_correct_timestamp_ms)?;
        Some((
            LtrRecoverRequest {
                feedback_type: recovery_type::LTR_RECOVERY_REQUEST,
                idr_pic_id: slot.idr_pic_id,
                last_correct_frame_num: slot.frame_num,
                current_frame_num: self.last_frame_num,
                layer_id: 0,
            },
            slot.ltr_idx,
        ))
    }

    /// Builds an `SLTRMarkingFeedback` for the newest actual LTR-marked frame acknowledged at or
    /// before `timestamp_ms`, or `None` if no unaliased LTR frame qualifies.
    pub fn marking_feedback(
        &self,
        timestamp_ms: i64,
        succeeded: bool,
    ) -> Option<LtrMarkingFeedback> {
        let slot = self.newest_acked_slot(timestamp_ms)?;
        Some(LtrMarkingFeedback {
            feedback_type: if succeeded {
                recovery_type::LTR_MARKING_SUCCESS
            } else {
                recovery_type::LTR_MARKING_FAILED
            },
            idr_pic_id: slot.idr_pic_id,
            ltr_frame_num: slot.frame_num,
            layer_id: 0,
        })
    }

    fn upsert_ltr(&mut self, next: LtrSlot) {
        self.ltr_slots.retain(|slot| slot.ltr_idx != next.ltr_idx);
        self.ltr_slots.push(next);
    }

    fn newest_acked_slot(&self, acked_ms: i64) -> Option<LtrSlot> {
        self.ltr_slots
            .iter()
            .copied()
            .filter(|slot| !is_unacked(slot, acked_ms))
            .max_by_key(|slot| slot.timestamp_ms)
    }

    fn inspect_access_unit(&mut self, annexb: &[u8]) -> Option<Vec<ParsedSlice>> {
        let mut slices = Vec::new();
        let mut parse_failed = false;
        for nal in annexb_nals(annexb) {
            let Some(&header) = nal.first() else {
                continue;
            };
            let nal_ref_idc = (header >> 5) & 0x3;
            let nal_type = header & 0x1f;
            let payload = &nal[1..];
            match nal_type {
                7 => {
                    if let Some(sps) = parse_sps(payload) {
                        self.sps = Some(sps);
                    }
                }
                8 => {
                    if let Some(pps) = parse_pps(payload) {
                        self.pps = Some(pps);
                    }
                }
                1 | 5 => {
                    if let (Some(sps), Some(pps)) = (self.sps, self.pps) {
                        if let Some(slice) =
                            parse_slice_header(payload, nal_ref_idc, nal_type, sps, pps)
                        {
                            slices.push(slice);
                        } else {
                            parse_failed = true;
                        }
                    } else {
                        parse_failed = true;
                    }
                }
                2..=4 => {
                    parse_failed = true;
                }
                _ => {}
            }
        }
        (!parse_failed).then_some(slices)
    }
}

fn is_unacked(slot: &LtrSlot, acked_ms: i64) -> bool {
    slot.timestamp_ms > acked_ms || (slot.timestamp_ms == acked_ms && slot.aliased)
}

struct RbspReader<'a> {
    data: &'a [u8],
    byte_idx: usize,
    zeros: u8,
    curr: u8,
    bits_left: u8,
}

impl<'a> RbspReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_idx: 0,
            zeros: 0,
            curr: 0,
            bits_left: 0,
        }
    }

    fn next_byte(&mut self) -> Option<u8> {
        while self.byte_idx < self.data.len() {
            let b = self.data[self.byte_idx];
            self.byte_idx += 1;
            if self.zeros >= 2 && b == 0x03 {
                self.zeros = 0;
                continue;
            }
            self.zeros = if b == 0 {
                self.zeros.saturating_add(1)
            } else {
                0
            };
            return Some(b);
        }
        None
    }

    fn read_bit(&mut self) -> Option<bool> {
        if self.bits_left == 0 {
            self.curr = self.next_byte()?;
            self.bits_left = 8;
        }
        self.bits_left -= 1;
        Some(((self.curr >> self.bits_left) & 1) != 0)
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut lz = 0u32;
        while !self.read_bit()? {
            lz += 1;
            if lz > 30 {
                return None;
            }
        }
        if lz == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(lz)?;
        ((1u32 << lz) - 1).checked_add(suffix)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        if code & 1 == 1 {
            Some(code.div_ceil(2) as i32)
        } else {
            Some(-((code / 2) as i32))
        }
    }
}

fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (idx, &(_, nal_start)) in starts.iter().enumerate() {
        let nal_end = starts.get(idx + 1).map_or(data.len(), |&(sc, _)| sc);
        if nal_start < nal_end {
            nals.push(&data[nal_start..nal_end]);
        }
    }
    nals
}

fn skip_scaling_list(r: &mut RbspReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.se()?;
            next_scale = (last_scale + delta).rem_euclid(256);
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

fn parse_sps(payload: &[u8]) -> Option<SpsInfo> {
    let mut r = RbspReader::new(payload);
    let profile_idc = r.read_bits(8)?;
    let _constraints_and_level = r.read_bits(16)?;
    let _sps_id = r.ue()?;
    let mut separate_colour_plane_flag = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = r.read_bit()?;
        }
        let _bit_depth_luma = r.ue()?;
        let _bit_depth_chroma = r.ue()?;
        let _qpprime = r.read_bit()?;
        if r.read_bit()? {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bit()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let log2_max_frame_num_minus4 = r.ue()?;
    if log2_max_frame_num_minus4 > 12 {
        return None;
    }
    let pic_order_cnt_type = r.ue()?;
    let mut log2_max_pic_order_cnt_lsb_minus4 = 0;
    let mut delta_pic_order_always_zero_flag = false;
    match pic_order_cnt_type {
        0 => {
            log2_max_pic_order_cnt_lsb_minus4 = r.ue()?;
            if log2_max_pic_order_cnt_lsb_minus4 > 12 {
                return None;
            }
        }
        1 => {
            delta_pic_order_always_zero_flag = r.read_bit()?;
            let _offset_non_ref = r.se()?;
            let _offset_top_to_bottom = r.se()?;
            let n = r.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                let _ = r.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    let _max_num_ref_frames = r.ue()?;
    let _gaps = r.read_bit()?;
    let _pic_width_mbs = r.ue()?;
    let _pic_height_map = r.ue()?;
    let frame_mbs_only_flag = r.read_bit()?;
    Some(SpsInfo {
        separate_colour_plane_flag,
        log2_max_frame_num_minus4,
        pic_order_cnt_type,
        log2_max_pic_order_cnt_lsb_minus4,
        delta_pic_order_always_zero_flag,
        frame_mbs_only_flag,
    })
}

fn parse_pps(payload: &[u8]) -> Option<PpsInfo> {
    let mut r = RbspReader::new(payload);
    let _pps_id = r.ue()?;
    let _sps_id = r.ue()?;
    let _entropy_coding_mode_flag = r.read_bit()?;
    let bottom_field_pic_order_in_frame_present_flag = r.read_bit()?;
    let num_slice_groups_minus1 = r.ue()?;
    if num_slice_groups_minus1 != 0 {
        return None;
    }
    let num_ref_idx_l0_default_active_minus1 = r.ue()?;
    let _num_ref_idx_l1_default_active_minus1 = r.ue()?;
    let weighted_pred_flag = r.read_bit()?;
    let weighted_bipred_idc = r.read_bits(2)?;
    let _pic_init_qp = r.se()?;
    let _pic_init_qs = r.se()?;
    let _chroma_qp = r.se()?;
    let _deblocking = r.read_bit()?;
    let _constrained_intra = r.read_bit()?;
    let redundant_pic_cnt_present_flag = r.read_bit()?;
    Some(PpsInfo {
        bottom_field_pic_order_in_frame_present_flag,
        num_ref_idx_l0_default_active_minus1,
        weighted_pred_flag,
        weighted_bipred_idc,
        redundant_pic_cnt_present_flag,
    })
}

fn parse_slice_header(
    payload: &[u8],
    nal_ref_idc: u8,
    nal_type: u8,
    sps: SpsInfo,
    pps: PpsInfo,
) -> Option<ParsedSlice> {
    // Only the leading slice header bytes are needed; avoid walking a full video slice.
    let mut r = RbspReader::new(&payload[..payload.len().min(256)]);
    let _first_mb_in_slice = r.ue()?;
    let slice_type = r.ue()? % 5;
    let _pps_id = r.ue()?;
    if sps.separate_colour_plane_flag {
        let _colour_plane_id = r.read_bits(2)?;
    }
    let frame_num = r.read_bits(sps.log2_max_frame_num_minus4 + 4)?;
    let mut field_pic_flag = false;
    if !sps.frame_mbs_only_flag {
        field_pic_flag = r.read_bit()?;
        if field_pic_flag {
            let _bottom_field_flag = r.read_bit()?;
        }
    }
    let is_idr = nal_type == 5;
    let idr_pic_id = if is_idr { Some(r.ue()?) } else { None };
    match sps.pic_order_cnt_type {
        0 => {
            let _poc_lsb = r.read_bits(sps.log2_max_pic_order_cnt_lsb_minus4 + 4)?;
            if pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag {
                let _delta_poc_bottom = r.se()?;
            }
        }
        1 if !sps.delta_pic_order_always_zero_flag => {
            let _delta0 = r.se()?;
            if pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag {
                let _delta1 = r.se()?;
            }
        }
        _ => {}
    }
    if pps.redundant_pic_cnt_present_flag {
        let _redundant_pic_cnt = r.ue()?;
    }
    if slice_type == 1 {
        let _direct_spatial = r.read_bit()?;
    }
    let mut num_ref_idx_l0_active = pps.num_ref_idx_l0_default_active_minus1.checked_add(1)?;
    if matches!(slice_type, 0 | 1 | 3) && r.read_bit()? {
        num_ref_idx_l0_active = r.ue()?.checked_add(1)?;
        if slice_type == 1 {
            let _l1 = r.ue()?;
        }
    }
    let mut l0_mods = Vec::new();
    if slice_type != 2 && slice_type != 4 {
        if r.read_bit()? {
            loop {
                match r.ue()? {
                    0 | 1 => {
                        let _diff = r.ue()?;
                        l0_mods.push(RefModOp::ShortTerm);
                    }
                    2 => {
                        let lt_pic_num = r.ue()?;
                        l0_mods.push(RefModOp::LongTerm(lt_pic_num));
                    }
                    3 => break,
                    _ => return None,
                }
                if l0_mods.len() > 32 {
                    return None;
                }
            }
        }
        if slice_type == 1 && r.read_bit()? {
            let mut l1_count = 0usize;
            loop {
                match r.ue()? {
                    0..=2 => {
                        let _ = r.ue()?;
                    }
                    3 => break,
                    _ => return None,
                }
                l1_count += 1;
                if l1_count > 32 {
                    return None;
                }
            }
        }
    }

    let mut slice = ParsedSlice {
        is_idr,
        slice_type,
        frame_num,
        idr_pic_id,
        num_ref_idx_l0_active,
        l0_mods,
        marked_ltr_idx: None,
        evicted_ltr: Vec::new(),
        converted_ltr: Vec::new(),
        max_ltr_plus1: None,
        cleared_all: false,
    };

    let has_pred_weight = (pps.weighted_pred_flag && matches!(slice_type, 0 | 3))
        || (pps.weighted_bipred_idc == 1 && slice_type == 1);
    if nal_ref_idc == 0 || has_pred_weight {
        return Some(slice);
    }

    if is_idr {
        let _no_output_of_prior_pics = r.read_bit()?;
        if r.read_bit()? {
            slice.marked_ltr_idx = Some(0);
        }
    } else if r.read_bit()? {
        let mut mmco_count = 0usize;
        loop {
            match r.ue()? {
                0 => break,
                1 => {
                    let _diff = r.ue()?;
                }
                2 => {
                    slice.evicted_ltr.push(r.ue()?);
                }
                3 => {
                    let diff = r.ue()?;
                    let lt_idx = r.ue()?;
                    slice.converted_ltr.push((diff, lt_idx));
                }
                4 => {
                    slice.max_ltr_plus1 = Some(r.ue()?);
                }
                5 => {
                    slice.cleared_all = true;
                }
                6 => {
                    slice.marked_ltr_idx = Some(r.ue()?);
                }
                _ => return None,
            }
            mmco_count += 1;
            if mmco_count > 32 {
                return None;
            }
        }
    }

    Some(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        curr: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                curr: 0,
                used: 0,
            }
        }

        fn bit(&mut self, value: bool) {
            self.curr = (self.curr << 1) | u8::from(value);
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.curr);
                self.curr = 0;
                self.used = 0;
            }
        }

        fn bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.bit(((value >> shift) & 1) != 0);
            }
        }

        fn ue(&mut self, value: u32) {
            let code = value + 1;
            let bits = 32 - code.leading_zeros();
            for _ in 0..(bits - 1) {
                self.bit(false);
            }
            self.bits(code, bits);
        }

        fn se(&mut self, value: i32) {
            let code = if value <= 0 {
                (-2 * value) as u32
            } else {
                (2 * value - 1) as u32
            };
            self.ue(code);
        }

        fn finish(mut self) -> Vec<u8> {
            self.bit(true); // rbsp_stop_one_bit
            if self.used > 0 {
                self.bytes.push(self.curr << (8 - self.used));
            }
            self.bytes
        }
    }

    fn nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1, header];
        let mut zeros = 0u8;
        for &b in rbsp {
            if zeros >= 2 && b <= 0x03 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
        }
        out
    }

    fn sps_pps() -> Vec<u8> {
        let mut sps = BitWriter::new();
        sps.bits(66, 8); // Baseline
        sps.bits(0, 16); // constraints + level
        sps.ue(0); // sps_id
        sps.ue(8); // log2_max_frame_num_minus4 => 12 bits (MaxFrameNum = 4096)
        sps.ue(2); // pic_order_cnt_type = 2
        sps.ue(3); // max_num_ref_frames = 3
        sps.bit(false); // gaps_in_frame_num_value_allowed_flag
        sps.ue(19); // width_mbs - 1
        sps.ue(14); // height_map_units - 1
        sps.bit(true); // frame_mbs_only_flag

        let mut pps = BitWriter::new();
        pps.ue(0); // pps_id
        pps.ue(0); // sps_id
        pps.bit(false); // entropy_coding_mode_flag
        pps.bit(false); // bottom_field_pic_order_in_frame_present_flag
        pps.ue(0); // num_slice_groups_minus1
        pps.ue(0); // num_ref_idx_l0_default_active_minus1 (1 ref)
        pps.ue(0); // num_ref_idx_l1_default_active_minus1
        pps.bit(false); // weighted_pred_flag
        pps.bits(0, 2); // weighted_bipred_idc
        pps.se(0); // pic_init_qp_minus26
        pps.se(0); // pic_init_qs_minus26
        pps.se(0); // chroma_qp_index_offset
        pps.bit(true); // deblocking_filter_control_present_flag
        pps.bit(false); // constrained_intra_pred_flag
        pps.bit(false); // redundant_pic_cnt_present_flag

        let mut out = nal(0x67, &sps.finish());
        out.extend_from_slice(&nal(0x68, &pps.finish()));
        out
    }

    fn idr_au(idr_pic_id: u32, mark_ltr: bool) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(0); // first_mb_in_slice
        w.ue(7); // slice_type = I (7 % 5 == 2)
        w.ue(0); // pps_id
        w.bits(0, 12); // frame_num = 0
        w.ue(idr_pic_id);
        w.bit(false); // no_output_of_prior_pics_flag
        w.bit(mark_ltr); // long_term_reference_flag
        let mut out = sps_pps();
        out.extend_from_slice(&nal(0x65, &w.finish()));
        out
    }

    fn p_au(frame_num: u32, ref_ltr: Option<u32>, mark_ltr: Option<u32>) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(0); // first_mb_in_slice
        w.ue(0); // slice_type = P
        w.ue(0); // pps_id
        w.bits(frame_num, 12);
        w.bit(false); // num_ref_idx_active_override_flag
        if let Some(lt_idx) = ref_ltr {
            w.bit(true); // ref_pic_list_modification_flag_l0
            w.ue(2); // long_term_pic_num
            w.ue(lt_idx);
            w.ue(3); // end
        } else {
            w.bit(false);
        }
        if let Some(lt_idx) = mark_ltr {
            w.bit(true); // adaptive_ref_pic_marking_mode_flag
            w.ue(6); // mark current picture as long-term
            w.ue(lt_idx);
            w.ue(0); // end MMCO
        } else {
            w.bit(false);
        }
        nal(0x41, &w.finish())
    }

    /// Only frames actually marked as LTR in H.264 `dec_ref_pic_marking` are selectable for
    /// recovery/feedback; non-LTR short-term frames are never submitted as LTR frame numbers,
    /// recovery is accepted only when the emitted slice actually references the requested LTR, and
    /// idle refreshes sharing a timestamp alias that timestamp cleanly.
    #[test]
    fn ltr_history_tracks_only_marked_ltrs_verifies_recovery_and_handles_aliasing() {
        let mut history = LtrHistory::default();
        assert_eq!(history.prepare_recovery_request(100), None);

        // IDR at t=100 marked as LTR 0.
        assert!(history.record_encoded(100, true, &idr_au(0, true), None));
        // Non-LTR P-frames 1 and 2 must NOT become LTR candidates.
        assert!(!history.record_encoded(116, false, &p_au(1, None, None), None));
        assert!(!history.record_encoded(133, false, &p_au(2, None, None), None));

        // Acking t=120 must still select LTR 0 (frame_num = 0), never non-LTR frame_num = 1.
        let fb = history.marking_feedback(120, true).unwrap();
        assert_eq!(fb.feedback_type, recovery_type::LTR_MARKING_SUCCESS);
        assert_eq!(fb.idr_pic_id, 0);
        assert_eq!(fb.ltr_frame_num, 0);

        let (req, target_idx) = history.prepare_recovery_request(120).unwrap();
        assert_eq!(req.feedback_type, recovery_type::LTR_RECOVERY_REQUEST);
        assert_eq!(req.idr_pic_id, 0);
        assert_eq!(req.last_correct_frame_num, 0);
        assert_eq!(req.current_frame_num, 2);
        assert_eq!(target_idx, 0);

        // If OpenH264 ignores LTR recovery and emits a plain short-term P-frame, recovery = false.
        history.mark_recovery_pending(target_idx);
        let pending = history.take_recovery();
        assert_eq!(pending, Some(0));
        assert!(!history.record_encoded(150, false, &p_au(3, None, None), pending));

        // When OpenH264 actually references LTR 0 (and marks frame 4 as LTR 1), recovery = true.
        history.mark_recovery_pending(0);
        let pending = history.take_recovery();
        assert!(history.record_encoded(166, false, &p_au(4, Some(0), Some(1)), pending));
        assert_eq!(
            history.marking_feedback(166, true).unwrap().ltr_frame_num,
            4
        );

        // Idle refresh reusing t=166 aliases frame 4 (LTR 1), so invalidating after 166 drops
        // aliased LTR 1 and falls back to earlier unaliased LTR 0 (frame_num = 0).
        assert!(!history.record_encoded(166, false, &p_au(5, None, None), None));
        let (req_alias, alias_idx) = history.prepare_recovery_request(166).unwrap();
        assert_eq!(req_alias.last_correct_frame_num, 0);
        assert_eq!(alias_idx, 0);

        // New IDR without long_term_reference_flag clears prior epoch and leaves no LTR slot.
        assert!(history.record_encoded(300, true, &idr_au(1, false), None));
        assert_eq!(history.prepare_recovery_request(300), None);
    }

    #[test]
    fn pending_recovery_is_consumed_once_and_idr_epoch_wraps_within_h264_bounds() {
        let mut history = LtrHistory::default();
        assert!(history.record_encoded(0, true, &idr_au(IDR_PIC_ID_MASK, true), None));
        assert!(history.record_encoded(100, true, &idr_au(0, true), None));
        let (req, _) = history.prepare_recovery_request(100).unwrap();
        assert_eq!(req.idr_pic_id, 0);
        assert_eq!(req.last_correct_frame_num, 0);

        assert_eq!(history.take_recovery(), None);
        history.mark_recovery_pending(1);
        assert_eq!(history.take_recovery(), Some(1));
        assert_eq!(history.take_recovery(), None);
    }

    fn p_au_mmco3(frame_num: u32, diff_minus1: u32, lt_idx: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(0); // first_mb_in_slice
        w.ue(0); // slice_type = P
        w.ue(0); // pps_id
        w.bits(frame_num, 12);
        w.bit(false); // num_ref_idx_active_override_flag
        w.bit(false); // ref_pic_list_modification_flag_l0
        w.bit(true); // adaptive_ref_pic_marking_mode_flag
        w.ue(3); // MMCO 3: assign long_term_frame_idx to short-term reference
        w.ue(diff_minus1);
        w.ue(lt_idx);
        w.ue(0); // end MMCO
        nal(0x41, &w.finish())
    }

    /// `prepare_recovery_request(T1)` after encoding `T2` must keep `max_timestamp_ms` monotonic
    /// at `T2` so an idle recovery frame re-encoding `T2` stays aliased and is rejected if late
    /// feedback for `T2` arrives.
    #[test]
    fn prepare_recovery_keeps_max_timestamp_monotonic_across_invalidation() {
        let mut history = LtrHistory::default();
        assert!(history.record_encoded(100, true, &idr_au(0, true), None));
        assert!(!history.record_encoded(200, false, &p_au(1, None, Some(1)), None));

        // Early feedback at T1=100 drops LTR 1 (T2=200) and requests recovery from LTR 0 (T1=100).
        let (req, target_idx) = history.prepare_recovery_request(100).unwrap();
        assert_eq!(req.last_correct_frame_num, 0);
        assert_eq!(target_idx, 0);

        // Idle recovery re-encodes T2=200 as LTR 1 (frame_num = 2); because max_timestamp_ms stayed
        // at 200, frame 2 must be recorded as aliased.
        assert!(history.record_encoded(200, false, &p_au(2, Some(0), Some(1)), Some(target_idx)));

        // Late feedback for frame 1 (T2=200) must NOT treat unreceived frame 2 as acknowledged:
        // both marking_feedback and prepare_recovery_request must fall back to LTR 0 (frame_num 0).
        assert_eq!(
            history.marking_feedback(200, true).unwrap().ltr_frame_num,
            0
        );
        let (req2, target_idx2) = history.prepare_recovery_request(200).unwrap();
        assert_eq!(req2.last_correct_frame_num, 0);
        assert_eq!(target_idx2, 0);
    }

    /// Non-LTR IDRs (`long_term_reference_flag == 0`) enter `short_term` so a later MMCO 3
    /// conversion of `frame_num = 0` promotes the IDR into `ltr_slots`, and any unparseable VCL
    /// slice in a multi-slice access unit fails closed (`recovery = false`).
    #[test]
    fn non_ltr_idr_survives_mmco3_conversion_and_unparseable_vcl_slice_fails_closed() {
        let mut history = LtrHistory::default();
        // Non-LTR IDR at frame_num = 0, t = 100.
        assert!(history.record_encoded(100, true, &idr_au(0, false), None));
        assert_eq!(history.prepare_recovery_request(100), None);

        // Frame 1 converts short-term frame_num = 0 (diff_minus1 = 0) into LTR slot 0 via MMCO 3.
        assert!(!history.record_encoded(116, false, &p_au_mmco3(1, 0, 0), None));
        let (req, target_idx) = history.prepare_recovery_request(100).unwrap();
        assert_eq!(req.last_correct_frame_num, 0);
        assert_eq!(req.idr_pic_id, 0);
        assert_eq!(target_idx, 0);

        // Multi-slice AU: slice 1 validly references LTR 0, but slice 2 is a truncated/unparseable
        // VCL NAL (nal_type = 1, empty payload). Must fail closed (return false), never true.
        let mut mixed_au = p_au(2, Some(0), None);
        mixed_au.extend_from_slice(&[0, 0, 0, 1, 0x41]);
        assert!(!history.record_encoded(133, false, &mixed_au, Some(0)));
    }
}
