//! The decoder's view of a stream: which parameter sets are active, which decoded pictures are
//! kept for reference, and for each access unit the plan VA-API's picture and slice parameter
//! buffers are filled from (8.2.1 picture order count, 8.2.4 reference picture lists, 8.2.5
//! reference picture marking).
//!
//! A plan names pictures by slot, the index of the VA surface that holds them. The caller
//! submits a plan and calls [`StreamState::commit`] once it decoded; a plan that is not committed
//! changes nothing but the parameter sets it carried. A failure leaves the stream waiting for
//! its next IDR picture.

use super::pps::Pps;
use super::slice::{self, Mmco, Modification, SliceHeader, SliceKind};
use super::sps::Sps;
use super::Profile;
use crate::annexb::{self, NAL_IDR, NAL_PPS, NAL_SLICE, NAL_SPS};
use crate::error::StreamError;
use std::collections::HashMap;

/// What a sequence needs of the VA surfaces: a new one of these after an IDR picture means new
/// surfaces and a new context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sequence {
    pub profile: Profile,
    pub width_mbs: u32,
    pub height_mbs: u32,
    /// Surfaces: every reference frame the SPS allows, and the picture being decoded.
    pub slots: usize,
}

/// A decoded picture as a reference: VA's VAPictureH264.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reference {
    pub slot: usize,
    /// frame_num of a short-term reference, LongTermFrameIdx of a long-term one.
    pub frame_idx: u32,
    pub long_term: bool,
    pub top_poc: i32,
    pub bottom_poc: i32,
}

pub(crate) struct SlicePlan<'a> {
    /// The slice's NAL unit as it travels, header byte first.
    pub unit: &'a [u8],
    pub header: SliceHeader,
    /// RefPicList0 of a P slice, num_ref_idx_l0_active_minus1 + 1 long, every entry a kept
    /// picture: entries past the kept ones repeat the first (`list0`). Empty for an I slice.
    pub list0: Vec<Reference>,
}

pub(crate) struct PicturePlan<'a> {
    pub sequence: Sequence,
    /// The sequence differs from the one before: surfaces and context are made anew.
    pub is_new_sequence: bool,
    pub sps: Sps,
    pub pps: Pps,
    /// The surface the picture decodes into; it holds no reference picture.
    pub slot: usize,
    pub is_reference: bool,
    /// The picture's LongTermFrameIdx when its marking makes it a long-term reference.
    pub long_term: Option<u32>,
    pub frame_num: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    /// Every reference picture kept before this one: VA's ReferenceFrames.
    pub references: Vec<Reference>,
    pub slices: Vec<SlicePlan<'a>>,
    after: Dpb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RefPic {
    slot: usize,
    frame_num: u32,
    long_term: Option<u32>,
    top_poc: i32,
    bottom_poc: i32,
}

/// The reference pictures and the values the next picture's order count and frame number
/// checks start from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Dpb {
    refs: Vec<RefPic>,
    /// MaxLongTermFrameIdx; None is "no long-term frame indices".
    max_long_term_idx: Option<u32>,
    prev_ref_frame_num: u32,
    prev_poc_msb: i64,
    prev_poc_lsb: i64,
    prev_frame_num: u32,
    prev_frame_num_offset: i64,
}

#[derive(Default)]
pub(crate) struct StreamState {
    sps: HashMap<u8, Sps>,
    pps: HashMap<u8, Pps>,
    /// The SPS and sequence of the last committed IDR picture.
    active: Option<(Sps, Sequence)>,
    dpb: Dpb,
    needs_idr: bool,
}

impl StreamState {
    /// The plan for one access unit; None when it holds no slice. Parameter sets it carries are
    /// kept whatever comes of its picture.
    #[cfg(test)]
    pub(crate) fn plan<'a>(
        &mut self,
        access_unit: &'a [u8],
    ) -> Result<Option<PicturePlan<'a>>, StreamError> {
        let planned = self.plan_picture(access_unit, 0, 0);
        if planned.is_err() {
            self.reset();
        }
        planned
    }

    /// Plans one picture while skipping surface slots whose bit is set in `pinned_mask` across
    /// `sequence.slots + extra_slots` surfaces. When `pinned_mask != 0` and planning fails only
    /// because every free slot is pinned, leaves stream state intact so the caller can fall back
    /// to CPU readback without dropping the stream.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn plan_excluding<'a>(
        &mut self,
        access_unit: &'a [u8],
        pinned_mask: u64,
        extra_slots: usize,
    ) -> Result<Option<PicturePlan<'a>>, StreamError> {
        let planned = self.plan_picture(access_unit, pinned_mask, extra_slots);
        if planned.is_err() && pinned_mask == 0 {
            self.reset();
        }
        planned
    }

    /// The plan's picture decoded: its reference marking takes effect.
    pub(crate) fn commit(&mut self, plan: PicturePlan<'_>) {
        self.dpb = plan.after;
        self.active = Some((plan.sps, plan.sequence));
        self.needs_idr = false;
    }

    /// Forgets every reference picture: nothing decodes until the next IDR picture.
    pub(crate) fn reset(&mut self) {
        self.dpb = Dpb::default();
        self.needs_idr = true;
    }

    fn plan_picture<'a>(
        &mut self,
        access_unit: &'a [u8],
        pinned_mask: u64,
        extra_slots: usize,
    ) -> Result<Option<PicturePlan<'a>>, StreamError> {
        let slice_units = self.read_units(access_unit)?;
        let Some(&first) = slice_units.first() else {
            return Ok(None);
        };
        let idr = annexb::unit_type(first) == NAL_IDR;
        if !idr && (self.needs_idr || self.active.is_none()) {
            return Err(StreamError::NeedsKeyFrame(
                "no IDR picture since the stream began or broke",
            ));
        }
        let headers = self.read_headers(&slice_units, idr)?;
        let header = &headers[0].1;
        let pps = self.pps[&header.pps_id].clone();
        let sps = match (idr, &self.active) {
            (false, Some((active, _))) => active.clone(),
            _ => self.sps[&pps.sps_id].clone(),
        };
        check_slice_starts(&headers, sps.width_mbs * sps.height_mbs)?;
        let sequence = sequence_of(&sps)?;
        let is_new_sequence = self
            .active
            .as_ref()
            .is_none_or(|(_, active)| *active != sequence);
        let starting_new_session = idr && is_new_sequence;
        let dpb = if idr {
            Dpb::default()
        } else {
            self.dpb.clone()
        };
        if !idr {
            check_frame_num(&sps, &dpb, header.frame_num)?;
        }
        let is_reference = header.nal_ref_idc != 0;
        let order = picture_order(&sps, &dpb, header, idr, is_reference);
        let effective_pinned = if starting_new_session { 0 } else { pinned_mask };
        let effective_extra = if starting_new_session { 0 } else { extra_slots };
        let total_slots = sequence.slots + effective_extra;
        let slot = (0..total_slots)
            .find(|slot| {
                let is_pinned = *slot < 64 && (effective_pinned & (1u64 << *slot)) != 0;
                !is_pinned && dpb.refs.iter().all(|r| r.slot != *slot)
            })
            .ok_or(StreamError::NeedsKeyFrame(
                "every surface holds a reference",
            ))?;
        let max_frame_num = 1u32 << sps.log2_max_frame_num;
        let mut slices = Vec::with_capacity(headers.len());
        for (unit, header) in headers {
            let list0 = match header.kind {
                SliceKind::P => list0(&dpb, &header, max_frame_num)?,
                SliceKind::I => Vec::new(),
            };
            slices.push(SlicePlan {
                unit,
                header,
                list0,
            });
        }
        let current = RefPic {
            slot,
            frame_num: slices[0].header.frame_num,
            long_term: None,
            top_poc: order.top,
            bottom_poc: order.bottom,
        };
        let mut after = dpb.clone();
        mark(&mut after, &sps, &slices[0].header, current)?;
        let long_term = after
            .refs
            .iter()
            .find(|kept| kept.slot == slot)
            .and_then(|kept| kept.long_term);
        order.carry_into(&mut after, slices[0].header.frame_num, is_reference);
        Ok(Some(PicturePlan {
            references: dpb.refs.iter().map(RefPic::reference).collect(),
            long_term,
            frame_num: current.frame_num,
            top_poc: order.top,
            bottom_poc: order.bottom,
            sequence,
            is_new_sequence: idr && is_new_sequence,
            sps,
            pps,
            slot,
            is_reference,
            slices,
            after,
        }))
    }

    /// Keeps the access unit's parameter sets and returns its slices, redundant ones left out.
    fn read_units<'a>(&mut self, access_unit: &'a [u8]) -> Result<Vec<&'a [u8]>, StreamError> {
        let units = annexb::units(access_unit);
        if units.is_empty() {
            return Err(StreamError::NeedsKeyFrame(
                "an access unit holds no NAL unit",
            ));
        }
        let mut slices = Vec::new();
        for unit in units {
            match annexb::unit_type(unit) {
                NAL_SPS => {
                    let sps = Sps::parse(unit)?;
                    self.sps.insert(sps.id, sps);
                }
                NAL_PPS => {
                    let pps = Pps::parse(unit)?;
                    self.pps.insert(pps.id, pps);
                }
                NAL_SLICE | NAL_IDR => slices.push(unit),
                2..=4 => return Err(StreamError::Unsupported("data partitioning")),
                20 | 21 => return Err(StreamError::Unsupported("scalable or multiview slices")),
                _ => {}
            }
        }
        Ok(slices)
    }

    /// The headers of one picture's slices, each with its unit; redundant slices are left out.
    fn read_headers<'a>(
        &self,
        units: &[&'a [u8]],
        idr: bool,
    ) -> Result<Vec<(&'a [u8], SliceHeader)>, StreamError> {
        let mut headers: Vec<(&'a [u8], SliceHeader)> = Vec::with_capacity(units.len());
        for &unit in units {
            if (annexb::unit_type(unit) == NAL_IDR) != idr {
                return Err(StreamError::NeedsKeyFrame(
                    "an access unit mixes IDR and other slices",
                ));
            }
            let header = slice::parse(unit, |pps_id| {
                let pps = self.pps.get(&pps_id)?;
                let sps = match (idr, &self.active) {
                    (false, Some((active, _))) => (active.id == pps.sps_id).then_some(active)?,
                    _ => self.sps.get(&pps.sps_id)?,
                };
                Some((pps, sps))
            })?;
            if header.redundant_pic_cnt > 0 {
                continue;
            }
            if let Some((_, first)) = headers.first() {
                if header.first_mb == 0 {
                    return Err(StreamError::Unsupported(
                        "more than one picture in an access unit",
                    ));
                }
                let same_picture = header.frame_num == first.frame_num
                    && header.pps_id == first.pps_id
                    && header.nal_ref_idc.min(1) == first.nal_ref_idc.min(1)
                    && header.poc_lsb == first.poc_lsb
                    && header.idr_pic_id == first.idr_pic_id
                    && header.mmco == first.mmco;
                if !same_picture {
                    return Err(StreamError::NeedsKeyFrame(
                        "an access unit's slices disagree",
                    ));
                }
            } else if header.first_mb != 0 {
                return Err(StreamError::NeedsKeyFrame(
                    "an access unit misses its first slice",
                ));
            }
            headers.push((unit, header));
        }
        if headers.is_empty() {
            return Err(StreamError::NeedsKeyFrame(
                "an access unit holds only redundant slices",
            ));
        }
        Ok(headers)
    }
}

/// Each slice of a picture starts inside it and after the slice before: Constrained Baseline,
/// Main and High allow no other order (arbitrary slice order is Baseline's alone, A.2.1), so
/// anything else is a damaged access unit. Slices starting at 0 again are refused before this,
/// as a second picture.
fn check_slice_starts(
    headers: &[(&[u8], SliceHeader)],
    picture_mbs: u32,
) -> Result<(), StreamError> {
    let mut previous: Option<u32> = None;
    for (_, header) in headers {
        if header.first_mb >= picture_mbs {
            return Err(StreamError::NeedsKeyFrame(
                "a slice starts past the end of its picture",
            ));
        }
        if previous.is_some_and(|start| header.first_mb <= start) {
            return Err(StreamError::NeedsKeyFrame(
                "a picture's slices are out of order",
            ));
        }
        previous = Some(header.first_mb);
    }
    Ok(())
}

fn sequence_of(sps: &Sps) -> Result<Sequence, StreamError> {
    let profile = Profile::of_stream(sps.profile_idc).ok_or(StreamError::Unsupported(
        "an H.264 profile other than Constrained Baseline, Main or High",
    ))?;
    Ok(Sequence {
        profile,
        width_mbs: sps.width_mbs,
        height_mbs: sps.height_mbs,
        slots: usize::from(sps.max_num_ref_frames.max(1)) + 1,
    })
}

/// frame_num follows the previous reference picture's or repeats it (7.4.3); anything else
/// means a reference picture was lost.
fn check_frame_num(sps: &Sps, dpb: &Dpb, frame_num: u32) -> Result<(), StreamError> {
    let max_frame_num = 1u32 << sps.log2_max_frame_num;
    let following = (dpb.prev_ref_frame_num + 1) % max_frame_num;
    if frame_num == dpb.prev_ref_frame_num || frame_num == following {
        return Ok(());
    }
    if sps.gaps_allowed {
        return Err(StreamError::Unsupported("gaps in frame_num"));
    }
    Err(StreamError::NeedsKeyFrame("a reference picture is missing"))
}

/// A picture's order count, and what the next picture's starts from (8.2.1).
struct PictureOrder {
    top: i32,
    bottom: i32,
    /// Type 0: PicOrderCntMsb and pic_order_cnt_lsb, carried by reference pictures.
    msb: i64,
    lsb: i64,
    /// Type 2: FrameNumOffset, carried by every picture.
    frame_num_offset: i64,
}

impl PictureOrder {
    fn carry_into(&self, dpb: &mut Dpb, frame_num: u32, is_reference: bool) {
        if is_reference {
            dpb.prev_poc_msb = self.msb;
            dpb.prev_poc_lsb = self.lsb;
        }
        dpb.prev_frame_num = frame_num;
        dpb.prev_frame_num_offset = self.frame_num_offset;
    }
}

/// The counts are given to VA-API in 32 bits, as `as` casts of the i64 the spec arithmetic runs
/// in. Left as it is, knowingly: a stream that never sends an IDR picture wraps them after 2^31,
/// over 200 days at 60 fps for one counting two a frame, and the jump is then as harmless as
/// the encoder's (`plan::POC_MODULUS`): only B slices, which are refused, read the counts.
fn picture_order(
    sps: &Sps,
    dpb: &Dpb,
    header: &SliceHeader,
    idr: bool,
    is_reference: bool,
) -> PictureOrder {
    if sps.poc_type == 0 {
        let max_lsb = 1i64 << sps.log2_max_poc_lsb;
        let lsb = i64::from(header.poc_lsb);
        let (prev_msb, prev_lsb) = if idr {
            (0, 0)
        } else {
            (dpb.prev_poc_msb, dpb.prev_poc_lsb)
        };
        let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
            prev_msb + max_lsb
        } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
            prev_msb - max_lsb
        } else {
            prev_msb
        };
        let top = msb + lsb;
        return PictureOrder {
            top: top as i32,
            bottom: (top + i64::from(header.delta_poc_bottom)) as i32,
            msb,
            lsb,
            frame_num_offset: 0,
        };
    }
    let max_frame_num = 1i64 << sps.log2_max_frame_num;
    let frame_num = i64::from(header.frame_num);
    let frame_num_offset = if idr {
        0
    } else if i64::from(dpb.prev_frame_num) > frame_num {
        dpb.prev_frame_num_offset + max_frame_num
    } else {
        dpb.prev_frame_num_offset
    };
    let count = match (idr, is_reference) {
        (true, _) => 0,
        (false, true) => 2 * (frame_num_offset + frame_num),
        (false, false) => 2 * (frame_num_offset + frame_num) - 1,
    };
    PictureOrder {
        top: count as i32,
        bottom: count as i32,
        msb: 0,
        lsb: 0,
        frame_num_offset,
    }
}

impl RefPic {
    fn reference(&self) -> Reference {
        Reference {
            slot: self.slot,
            frame_idx: self.long_term.unwrap_or(self.frame_num),
            long_term: self.long_term.is_some(),
            top_poc: self.top_poc,
            bottom_poc: self.bottom_poc,
        }
    }

    /// PicNum of a short-term frame (8.2.4.1): frame_num, less MaxFrameNum for one decoded
    /// before frame_num wrapped.
    fn pic_num(&self, current_frame_num: u32, max_frame_num: u32) -> i64 {
        if self.frame_num > current_frame_num {
            i64::from(self.frame_num) - i64::from(max_frame_num)
        } else {
            i64::from(self.frame_num)
        }
    }
}

const MISSING: StreamError =
    StreamError::NeedsKeyFrame("a reference names a picture that is not kept");

/// RefPicList0 of a P slice: short-term frames by descending PicNum, then long-term frames by
/// ascending LongTermPicNum (8.2.4.2.1), then the slice's modifications (8.2.4.3). A list with
/// more active entries than kept pictures is conformant as long as the slice data uses none of
/// the empty ones, and encoders write such lists after an IDR picture; as FFmpeg does, each empty
/// entry names the list's first picture, so VA-API is never given an invalid surface. Only a
/// list with no picture at all is refused.
fn list0(
    dpb: &Dpb,
    header: &SliceHeader,
    max_frame_num: u32,
) -> Result<Vec<Reference>, StreamError> {
    let current = header.frame_num;
    let active = usize::from(header.num_ref_idx_l0_active_minus1) + 1;
    let mut short: Vec<usize> = (0..dpb.refs.len())
        .filter(|&i| dpb.refs[i].long_term.is_none())
        .collect();
    short.sort_by_key(|&i| std::cmp::Reverse(dpb.refs[i].pic_num(current, max_frame_num)));
    let mut long: Vec<usize> = (0..dpb.refs.len())
        .filter(|&i| dpb.refs[i].long_term.is_some())
        .collect();
    long.sort_by_key(|&i| dpb.refs[i].long_term);
    // One entry more than the list holds while it is modified (8.2.4.3).
    let mut list: Vec<Option<usize>> = short.into_iter().chain(long).map(Some).collect();
    list.resize(active + 1, None);
    let max_pic_num = i64::from(max_frame_num);
    let mut predicted = i64::from(current);
    for (ref_idx, modification) in header.modifications.iter().enumerate() {
        let target = match *modification {
            Modification::Subtract(minus1) | Modification::Add(minus1) => {
                let difference = i64::from(minus1) + 1;
                let mut no_wrap = if matches!(modification, Modification::Subtract(_)) {
                    predicted - difference
                } else {
                    predicted + difference
                };
                no_wrap = no_wrap.rem_euclid(max_pic_num);
                predicted = no_wrap;
                let pic_num = if no_wrap > i64::from(current) {
                    no_wrap - max_pic_num
                } else {
                    no_wrap
                };
                (0..dpb.refs.len()).find(|&i| {
                    dpb.refs[i].long_term.is_none()
                        && dpb.refs[i].pic_num(current, max_frame_num) == pic_num
                })
            }
            Modification::LongTerm(number) => {
                (0..dpb.refs.len()).find(|&i| dpb.refs[i].long_term == Some(number))
            }
        }
        .ok_or(MISSING)?;
        list[ref_idx..].rotate_right(1);
        list[ref_idx] = Some(target);
        let mut kept = ref_idx + 1;
        for index in ref_idx + 1..=active {
            if list[index] != Some(target) {
                list[kept] = list[index];
                kept += 1;
            }
        }
    }
    list.truncate(active);
    // The modifications fill entries from the first on, so an empty first entry means an empty
    // list.
    let first = list
        .first()
        .copied()
        .flatten()
        .ok_or(StreamError::NeedsKeyFrame(
            "a P slice has no reference picture to predict from",
        ))?;
    Ok(list
        .into_iter()
        .map(|entry| dpb.refs[entry.unwrap_or(first)].reference())
        .collect())
}

/// Reference picture marking after the current picture decoded (8.2.5).
fn mark(
    dpb: &mut Dpb,
    sps: &Sps,
    header: &SliceHeader,
    current: RefPic,
) -> Result<(), StreamError> {
    if header.nal_ref_idc == 0 {
        return Ok(());
    }
    let max_refs = usize::from(sps.max_num_ref_frames.max(1));
    let max_frame_num = 1u32 << sps.log2_max_frame_num;
    let mut current = current;
    if header.idr {
        dpb.refs.clear();
        if header.long_term_reference {
            current.long_term = Some(0);
            dpb.max_long_term_idx = Some(0);
        } else {
            dpb.max_long_term_idx = None;
        }
    } else if let Some(operations) = &header.mmco {
        for operation in operations {
            apply(dpb, operation, &mut current, max_frame_num)?;
        }
    } else if dpb.refs.len() >= max_refs {
        let oldest = (0..dpb.refs.len())
            .filter(|&i| dpb.refs[i].long_term.is_none())
            .min_by_key(|&i| dpb.refs[i].pic_num(current.frame_num, max_frame_num))
            .ok_or(StreamError::NeedsKeyFrame(
                "every reference is long-term and none is freed",
            ))?;
        dpb.refs.remove(oldest);
    }
    dpb.refs.push(current);
    if dpb.refs.len() > max_refs {
        return Err(StreamError::NeedsKeyFrame(
            "more reference pictures than the SPS allows",
        ));
    }
    dpb.prev_ref_frame_num = current.frame_num;
    Ok(())
}

/// One memory management control operation (8.2.5.4).
fn apply(
    dpb: &mut Dpb,
    operation: &Mmco,
    current: &mut RefPic,
    max_frame_num: u32,
) -> Result<(), StreamError> {
    let short_at = |dpb: &Dpb, difference_minus1: u32| -> Result<usize, StreamError> {
        let pic_num = i64::from(current.frame_num) - (i64::from(difference_minus1) + 1);
        (0..dpb.refs.len())
            .find(|&i| {
                dpb.refs[i].long_term.is_none()
                    && dpb.refs[i].pic_num(current.frame_num, max_frame_num) == pic_num
            })
            .ok_or(MISSING)
    };
    let check_index = |dpb: &Dpb, index: u32| -> Result<(), StreamError> {
        match dpb.max_long_term_idx {
            Some(max) if index <= max => Ok(()),
            _ => Err(StreamError::NeedsKeyFrame(
                "a long-term index is above the maximum",
            )),
        }
    };
    match *operation {
        Mmco::ForgetShort { difference_minus1 } => {
            let at = short_at(dpb, difference_minus1)?;
            dpb.refs.remove(at);
        }
        Mmco::ForgetLong { long_term_pic_num } => {
            let at = (0..dpb.refs.len())
                .find(|&i| dpb.refs[i].long_term == Some(long_term_pic_num))
                .ok_or(MISSING)?;
            dpb.refs.remove(at);
        }
        Mmco::ShortToLong {
            difference_minus1,
            long_term_frame_idx,
        } => {
            check_index(dpb, long_term_frame_idx)?;
            let _ = short_at(dpb, difference_minus1)?;
            dpb.refs
                .retain(|r| r.long_term != Some(long_term_frame_idx));
            let at = short_at(dpb, difference_minus1)?;
            dpb.refs[at].long_term = Some(long_term_frame_idx);
        }
        Mmco::MaxLongTerm { plus1 } => {
            let max = plus1.checked_sub(1);
            dpb.max_long_term_idx = max;
            dpb.refs.retain(|r| match (r.long_term, max) {
                (Some(index), Some(max)) => index <= max,
                (Some(_), None) => false,
                (None, _) => true,
            });
        }
        Mmco::ForgetAll => {
            return Err(StreamError::Unsupported("memory management operation 5"));
        }
        Mmco::CurrentToLong {
            long_term_frame_idx,
        } => {
            check_index(dpb, long_term_frame_idx)?;
            dpb.refs
                .retain(|r| r.long_term != Some(long_term_frame_idx));
            current.long_term = Some(long_term_frame_idx);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::{escape, BitWriter};

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    fn access_unit(units: &[&str]) -> Vec<u8> {
        units
            .iter()
            .flat_map(|unit| [0, 0, 0, 1].into_iter().chain(hex(unit)))
            .collect()
    }

    /// A macOS host's stream: ffmpeg's h264_videotoolbox, High, CAVLC, no B-frames, 64x48.
    /// Slices are cut after their headers; the plan reads no further.
    const VIDEOTOOLBOX: [&[&str]; 6] = [
        &[
            "2764000bac56830de0418650",
            "28ce3cb0",
            "25b8201f7e45ec45e28000811f8a0002",
        ],
        &["21e1043fe343dddde1bb08043aadc4f6"],
        &["21e20817f8d0f7777a0269ef9005e52c"],
        &["21e30c1ff8200f901fbf402a758d957a"],
        &["21e41009f2edf8dfc50201fa01771a0b"],
        &["21e5141f939c7afa1f11fe5f6e2fe557"],
    ];
    /// x264, High, CABAC, three reference frames, picture order count type 2, 64x48.
    const X264_REFS3: [&[&str]; 8] = [
        &[
            "6764000aacb208f60220000003002000000781e244c9",
            "68eb83cb22c0",
            "6588841dffbc199e9d9fbbffc3ab2635",
        ],
        &["419a391dff0f25e0cab6f82663e0"],
        &["419a54477f1a8414753f216097cbf6ea"],
        &["419a6210ff150463a61707cf17ca0ca6"],
        &["419a8212ff2744094a7182c3a1f97ef1"],
        &["419aa212ff2768ff6b926cfe9bf52a61"],
        &["419ac216ff2d1222ffe482cadd405300"],
        &["419ae21aff2b61"],
    ];
    /// x264 Main with B-frames and weighted prediction: I, P, B (reference), B.
    const X264_B_FRAMES: [&[&str]; 4] = [
        &[
            "674d400aeca23d8088000003000800000301e078912cb0",
            "68ebe3cb20",
            "6588840025ff0cbc96b52a17ff0c6af9",
        ],
        &["419a236c435f9bef8e6ba24a1e13d487"],
        &["419e417885bf7cc781"],
        &["019e626a435f8580"],
    ];

    /// What a test reads of a plan: per slice, the data offset and RefPicList0 as
    /// (frame_idx, long_term, slot) of each entry.
    struct Seen {
        slot: usize,
        frame_num: u32,
        long_term: Option<u32>,
        top_poc: i32,
        references: Vec<(u32, bool, usize)>,
        offsets: Vec<u32>,
        list0: Vec<Vec<(u32, bool, usize)>>,
    }

    fn entry(reference: &Reference) -> (u32, bool, usize) {
        (reference.frame_idx, reference.long_term, reference.slot)
    }

    fn feed(state: &mut StreamState, unit: &[u8]) -> Result<Option<Seen>, StreamError> {
        let Some(plan) = state.plan(unit)? else {
            return Ok(None);
        };
        let seen = Seen {
            slot: plan.slot,
            frame_num: plan.frame_num,
            long_term: plan.long_term,
            top_poc: plan.top_poc,
            references: plan.references.iter().map(entry).collect(),
            offsets: plan
                .slices
                .iter()
                .map(|slice| slice.header.data_bit_offset)
                .collect(),
            list0: plan
                .slices
                .iter()
                .map(|slice| slice.list0.iter().map(entry).collect())
                .collect(),
        };
        assert!(
            plan.references.iter().all(|r| r.slot != plan.slot),
            "a picture decodes into a surface that holds a reference"
        );
        state.commit(plan);
        Ok(Some(seen))
    }

    fn feed_all(state: &mut StreamState, stream: &[&[&str]]) -> Vec<Seen> {
        stream
            .iter()
            .map(|units| feed(state, &access_unit(units)).unwrap().unwrap())
            .collect()
    }

    #[test]
    fn a_videotoolbox_stream_decodes_each_picture_against_the_one_before() {
        let mut state = StreamState::default();
        let unit = access_unit(VIDEOTOOLBOX[0]);
        let first = state.plan(&unit).unwrap().unwrap();
        assert!(first.is_new_sequence && first.references.is_empty());
        assert_eq!(
            first.sequence,
            Sequence {
                profile: Profile::High,
                width_mbs: 12,
                height_mbs: 6,
                slots: 2,
            }
        );
        assert_eq!(first.sps.display_size(), (64, 48));
        let mut state = StreamState::default();
        let seen = feed_all(&mut state, &VIDEOTOOLBOX);
        // slice_data_bit_offset: the bit after slice_beta_offset_div2 in ffmpeg's trace.
        let offsets: Vec<u32> = seen.iter().map(|s| s.offsets[0]).collect();
        assert_eq!(offsets, [31, 31, 33, 33, 35, 33]);
        assert!(seen[0].list0[0].is_empty() && seen[0].references.is_empty());
        for (index, picture) in seen.iter().enumerate().skip(1) {
            let previous = &seen[index - 1];
            assert_eq!(picture.frame_num, index as u32);
            // pic_order_cnt_lsb counts by one in this stream.
            assert_eq!(picture.top_poc, index as i32);
            let expected = (previous.frame_num, false, previous.slot);
            assert_eq!(picture.references, [expected]);
            assert_eq!(picture.list0, [vec![expected]]);
        }
    }

    #[test]
    fn three_reference_frames_slide_and_list_newest_first() {
        let mut state = StreamState::default();
        let seen = feed_all(&mut state, &X264_REFS3);
        let offsets: Vec<u32> = seen.iter().map(|s| s.offsets[0]).collect();
        assert_eq!(offsets, [34, 34, 36, 35, 35, 35, 35, 35]);
        let frames = |list: &Vec<(u32, bool, usize)>| -> Vec<u32> {
            list.iter().map(|entry| entry.0).collect()
        };
        // num_ref_idx_active_override: one, then two; then the PPS's default of three.
        assert_eq!(frames(&seen[1].list0[0]), [0]);
        assert_eq!(frames(&seen[2].list0[0]), [1, 0]);
        assert_eq!(frames(&seen[3].list0[0]), [2, 1, 0]);
        // Frame 0 slid out when frame 3 was marked.
        assert_eq!(frames(&seen[4].list0[0]), [3, 2, 1]);
        assert_eq!(frames(&seen[7].list0[0]), [6, 5, 4]);
        // Picture order count type 2: twice frame_num for reference pictures.
        assert_eq!(seen[5].top_poc, 10);
        assert!(seen.iter().all(|picture| picture.slot < 4));
    }

    #[test]
    fn a_stream_waits_for_an_idr_picture_after_a_missing_reference() {
        let mut state = StreamState::default();
        let p = access_unit(X264_REFS3[1]);
        assert!(matches!(
            feed(&mut state, &p),
            Err(StreamError::NeedsKeyFrame(_))
        ));

        feed_all(&mut state, &X264_REFS3[..2]);
        // Frame 2 lost: frame 3 cannot be decoded, nor anything after it.
        let after_gap = access_unit(X264_REFS3[3]);
        assert!(matches!(
            feed(&mut state, &after_gap),
            Err(StreamError::NeedsKeyFrame(_))
        ));
        let next = access_unit(X264_REFS3[4]);
        assert!(matches!(
            feed(&mut state, &next),
            Err(StreamError::NeedsKeyFrame(_))
        ));

        // The next IDR picture starts the stream again.
        let seen = feed_all(&mut state, &X264_REFS3[..3]);
        assert_eq!(seen[2].frame_num, 2);
    }

    #[test]
    fn an_access_unit_of_parameter_sets_alone_plans_nothing_and_keeps_them() {
        let mut state = StreamState::default();
        let parameters = access_unit(&X264_REFS3[0][..2]);
        assert!(feed(&mut state, &parameters).unwrap().is_none());
        let idr = access_unit(&X264_REFS3[0][2..]);
        assert_eq!(feed(&mut state, &idr).unwrap().unwrap().frame_num, 0);
    }

    #[test]
    fn weighted_p_slices_are_read_and_b_slices_and_interlaced_streams_refused() {
        let mut state = StreamState::default();
        let seen = feed_all(&mut state, &X264_B_FRAMES[..2]);
        // The P slice's pred_weight_table is read past: its data starts at bit 46.
        assert_eq!(seen[1].offsets, [46]);
        let b = access_unit(X264_B_FRAMES[2]);
        assert!(matches!(
            feed(&mut state, &b),
            Err(StreamError::Unsupported(_))
        ));

        let interlaced = access_unit(&[
            "67640015acd9444d8088000003000800000301e0f8a14cb0",
            "68fba3cb22c0",
            "6588820b029fbd9e80a4b1fff0a32626",
        ]);
        assert!(matches!(
            StreamState::default().plan(&interlaced),
            Err(StreamError::Unsupported(_))
        ));
    }

    fn p_slice(frame_num: u32, modifications: &[Modification], mmco: Option<&[Mmco]>) -> Vec<u8> {
        p_slice_at(0, frame_num, 0, 3, modifications, mmco)
    }

    /// A P slice of the x264 stream above (picture order count type 2, four bits of frame_num,
    /// CABAC, deblocking controls present), starting at macroblock `first_mb`, with the QP delta,
    /// number of active references, list modifications and marking operations given.
    fn p_slice_at(
        first_mb: u32,
        frame_num: u32,
        qp_delta: i32,
        active: u32,
        modifications: &[Modification],
        mmco: Option<&[Mmco]>,
    ) -> Vec<u8> {
        let mut bits = BitWriter::new();
        bits.bits(0x41, 8);
        bits.ue(first_mb);
        bits.ue(5); // slice_type P
        bits.ue(0); // pic_parameter_set_id
        bits.bits(frame_num, 4);
        bits.flag(true); // num_ref_idx_active_override_flag
        bits.ue(active - 1);
        bits.flag(!modifications.is_empty());
        for modification in modifications {
            match *modification {
                Modification::Subtract(value) => {
                    bits.ue(0);
                    bits.ue(value);
                }
                Modification::Add(value) => {
                    bits.ue(1);
                    bits.ue(value);
                }
                Modification::LongTerm(value) => {
                    bits.ue(2);
                    bits.ue(value);
                }
            }
        }
        if !modifications.is_empty() {
            bits.ue(3);
        }
        bits.flag(mmco.is_some());
        for operation in mmco.unwrap_or_default() {
            match *operation {
                Mmco::ForgetShort { difference_minus1 } => {
                    bits.ue(1);
                    bits.ue(difference_minus1);
                }
                Mmco::ForgetLong { long_term_pic_num } => {
                    bits.ue(2);
                    bits.ue(long_term_pic_num);
                }
                Mmco::ShortToLong {
                    difference_minus1,
                    long_term_frame_idx,
                } => {
                    bits.ue(3);
                    bits.ue(difference_minus1);
                    bits.ue(long_term_frame_idx);
                }
                Mmco::MaxLongTerm { plus1 } => {
                    bits.ue(4);
                    bits.ue(plus1);
                }
                Mmco::ForgetAll => bits.ue(5),
                Mmco::CurrentToLong {
                    long_term_frame_idx,
                } => {
                    bits.ue(6);
                    bits.ue(long_term_frame_idx);
                }
            }
        }
        if mmco.is_some() {
            bits.ue(0);
        }
        bits.ue(0); // cabac_init_idc
        bits.se(qp_delta);
        bits.ue(1); // disable_deblocking_filter_idc
        bits.bits(0xff, 8); // slice data
        let mut unit = vec![0, 0, 0, 1];
        unit.extend(escape(&bits.into_bytes()));
        unit
    }

    #[test]
    fn list_modifications_and_long_term_marking_order_the_references() {
        let mut state = StreamState::default();
        feed_all(&mut state, &X264_REFS3[..3]);
        // Frame 3 puts frame 1 first (3 - (1 + 1)), forgets frame 0 (3 - (2 + 1)) and becomes
        // long-term index 0.
        let frame3 = p_slice(
            3,
            &[Modification::Subtract(1)],
            Some(&[
                Mmco::MaxLongTerm { plus1: 1 },
                Mmco::ForgetShort {
                    difference_minus1: 2,
                },
                Mmco::CurrentToLong {
                    long_term_frame_idx: 0,
                },
            ]),
        );
        let seen = feed(&mut state, &frame3).unwrap().unwrap();
        assert_eq!(
            seen.long_term,
            Some(0),
            "the picture marks itself long-term"
        );
        let order = |list: &[(u32, bool, usize)]| -> Vec<(u32, bool)> {
            list.iter().map(|entry| (entry.0, entry.1)).collect()
        };
        assert_eq!(order(&seen.list0[0]), [(1, false), (2, false), (0, false)]);

        // Short-term references newest first, then long-term ones by index.
        let seen = feed(&mut state, &p_slice(4, &[], None)).unwrap().unwrap();
        assert_eq!(seen.long_term, None);
        assert_eq!(order(&seen.list0[0]), [(2, false), (1, false), (0, true)]);
        // The sliding window removed frame 1, the oldest short-term picture, and never the
        // long-term one.
        let seen = feed(&mut state, &p_slice(5, &[Modification::LongTerm(0)], None))
            .unwrap()
            .unwrap();
        assert_eq!(order(&seen.list0[0]), [(0, true), (4, false), (2, false)]);
    }

    #[test]
    fn a_marking_that_forgets_everything_or_a_list_naming_a_missing_picture_is_refused() {
        let mut state = StreamState::default();
        feed_all(&mut state, &X264_REFS3[..3]);
        let forget_all = p_slice(3, &[], Some(&[Mmco::ForgetAll]));
        assert!(matches!(
            feed(&mut state, &forget_all),
            Err(StreamError::Unsupported(_))
        ));

        let mut state = StreamState::default();
        feed_all(&mut state, &X264_REFS3[..3]);
        // 3 - (5 + 1) wraps to frame 13, which was never decoded.
        let missing = p_slice(3, &[Modification::Subtract(5)], None);
        assert!(matches!(
            feed(&mut state, &missing),
            Err(StreamError::NeedsKeyFrame(_))
        ));
    }

    /// A stream that has decoded frames 0 to 2 of `X264_REFS3`, three references kept.
    fn three_references_kept() -> StreamState {
        let mut state = StreamState::default();
        feed_all(&mut state, &X264_REFS3[..3]);
        state
    }

    #[test]
    fn slices_out_of_order_or_past_the_picture_are_refused() {
        let slices = |starts: &[u32]| -> Vec<u8> {
            starts
                .iter()
                .flat_map(|&first_mb| p_slice_at(first_mb, 3, 0, 3, &[], None))
                .collect()
        };
        let seen = feed(&mut three_references_kept(), &slices(&[0, 6]))
            .unwrap()
            .unwrap();
        assert_eq!(seen.offsets.len(), 2);
        // 64x48 is 12 macroblocks: a slice may start at 11 at most, each after the one before.
        for starts in [&[0, 12][..], &[0, 70_000], &[0, 6, 6], &[0, 8, 4]] {
            assert!(
                matches!(
                    feed(&mut three_references_kept(), &slices(starts)),
                    Err(StreamError::NeedsKeyFrame(_))
                ),
                "{starts:?}"
            );
        }
    }

    #[test]
    fn a_slice_qp_delta_past_any_qp_is_refused_without_overflowing() {
        // The x264 PPS starts slices at QP 23: deltas -23 to 28 reach QP 0 to 51.
        for qp_delta in [i32::MAX, -i32::MAX, 29, -24] {
            let slice = p_slice_at(0, 3, qp_delta, 3, &[], None);
            assert!(
                matches!(
                    feed(&mut three_references_kept(), &slice),
                    Err(StreamError::NeedsKeyFrame(_))
                ),
                "{qp_delta}"
            );
        }
    }

    #[test]
    fn a_non_reference_idr_slice_is_refused() {
        // An IDR slice of the x264 stream, written as a broken encoder would write one that is
        // no reference: nal_ref_idc 0 and so no dec_ref_pic_marking() (7.4.1 forbids it).
        let idr_slice = |nal_ref_idc: u32| -> Vec<u8> {
            let mut bits = BitWriter::new();
            bits.bits(nal_ref_idc << 5 | 5, 8);
            bits.ue(0); // first_mb_in_slice
            bits.ue(7); // slice_type I
            bits.ue(0); // pic_parameter_set_id
            bits.bits(0, 4); // frame_num
            bits.ue(0); // idr_pic_id
            if nal_ref_idc != 0 {
                bits.flag(false); // no_output_of_prior_pics_flag
                bits.flag(false); // long_term_reference_flag
            }
            bits.se(0); // slice_qp_delta
            bits.ue(1); // disable_deblocking_filter_idc
            bits.bits(0xff, 8); // slice data
            let mut unit = access_unit(&X264_REFS3[0][..2]);
            unit.extend([0, 0, 0, 1]);
            unit.extend(escape(&bits.into_bytes()));
            unit
        };
        assert!(feed(&mut StreamState::default(), &idr_slice(3)).is_ok());
        assert!(matches!(
            feed(&mut StreamState::default(), &idr_slice(0)),
            Err(StreamError::NeedsKeyFrame(_))
        ));
    }

    #[test]
    fn active_references_past_those_kept_name_the_first_and_none_kept_is_refused() {
        // Two active after the IDR picture, which alone is kept: as FFmpeg does, the empty
        // second entry names the list's first picture rather than none.
        let mut state = StreamState::default();
        let idr = feed_all(&mut state, &X264_REFS3[..1]).remove(0);
        let seen = feed(&mut state, &p_slice_at(0, 1, 0, 2, &[], None))
            .unwrap()
            .unwrap();
        let first = (0, false, idr.slot);
        assert_eq!(seen.list0, [vec![first, first]]);

        // No picture kept at all: nothing to name. A stream cannot reach this today (every
        // picture marked keeps itself), so the kept pictures are taken away by hand.
        let mut state = StreamState::default();
        feed_all(&mut state, &X264_REFS3[..1]);
        state.dpb.refs.clear();
        assert!(matches!(
            feed(&mut state, &p_slice_at(0, 1, 0, 2, &[], None)),
            Err(StreamError::NeedsKeyFrame(_))
        ));
    }

    #[test]
    fn mmco_short_to_long_evicts_prior_ltr_even_when_frame_num_wraps() {
        // X264_REFS3 has log2_max_frame_num = 4 (MaxFrameNum = 16) and max_num_ref_frames = 3.
        let mut state = StreamState::default();
        let idr = feed_all(&mut state, &X264_REFS3[..1]).remove(0);
        // Frame 1: set max_long_term_idx = 0 and promote IDR (frame_num = 0) to LTR 0.
        let f1 = p_slice(
            1,
            &[],
            Some(&[
                Mmco::MaxLongTerm { plus1: 1 },
                Mmco::ShortToLong {
                    difference_minus1: 0,
                    long_term_frame_idx: 0,
                },
            ]),
        );
        let seen1 = feed(&mut state, &f1).unwrap().unwrap();
        assert!(seen1.references.contains(&(0, false, idr.slot)));
        // Advance frame_num through 2..=15 and wrap back to 0 (frame 16, short-term frame_num 0).
        for n in 2u32..=16 {
            let f = p_slice(n % 16, &[], None);
            feed(&mut state, &f).unwrap().unwrap();
        }
        // Frame 17 (frame_num = 1): promote wrapped short-term frame_num 0 into LTR 0.
        // The old LTR 0 (which also had frame_num 0) must be evicted rather than duplicated.
        let promote_wrapped = p_slice(
            1,
            &[],
            Some(&[Mmco::ShortToLong {
                difference_minus1: 0,
                long_term_frame_idx: 0,
            }]),
        );
        let plan = state.plan(&promote_wrapped).unwrap().unwrap();
        let ltr0_count = plan
            .after
            .refs
            .iter()
            .filter(|r| r.long_term == Some(0))
            .count();
        assert_eq!(ltr0_count, 1);
        assert_ne!(
            plan.after
                .refs
                .iter()
                .find(|r| r.long_term == Some(0))
                .unwrap()
                .slot,
            idr.slot
        );
        state.commit(plan);
    }

    /// Every access unit of every fixture, cut short at each byte and with each bit flipped in
    /// turn, after the intact units before it and followed by the one after: each is planned or
    /// refused, never panics, and a plan never decodes into a surface holding a reference.
    #[test]
    fn damaged_access_units_are_planned_or_refused_and_never_panic() {
        const INTERLACED: &[&str] = &[
            "67640015acd9444d8088000003000800000301e0f8a14cb0",
            "68fba3cb22c0",
            "6588820b029fbd9e80a4b1fff0a32626",
        ];
        let streams: [&[&[&str]]; 4] = [&VIDEOTOOLBOX, &X264_REFS3, &X264_B_FRAMES, &[INTERLACED]];
        let try_feed = |state: &mut StreamState, unit: &[u8]| {
            if let Ok(Some(plan)) = state.plan(unit) {
                assert!(plan.references.iter().all(|r| r.slot != plan.slot));
                assert!(plan.references.len() < plan.sequence.slots);
                state.commit(plan);
            }
        };
        for stream in streams {
            let units: Vec<Vec<u8>> = stream.iter().map(|units| access_unit(units)).collect();
            for (index, intact) in units.iter().enumerate() {
                let cut = (0..intact.len()).map(|length| intact[..length].to_vec());
                let flipped = (0..intact.len() * 8).map(|bit| {
                    let mut damaged = intact.clone();
                    damaged[bit / 8] ^= 0x80 >> (bit % 8);
                    damaged
                });
                for damaged in cut.chain(flipped) {
                    let mut state = StreamState::default();
                    for before in &units[..index] {
                        try_feed(&mut state, before);
                    }
                    try_feed(&mut state, &damaged);
                    if let Some(after) = units.get(index + 1) {
                        try_feed(&mut state, after);
                    }
                }
            }
        }
    }
}
