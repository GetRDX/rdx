//! The encoder's frame and rate policy (docs/direct.md §8, §13.3): which frame is an IDR
//! picture, what it references, the numbers its headers carry, and when a new SPS must go out.
//!
//! IDR pictures come first, on request, on a new size, when a new rate needs a higher level, and
//! every `intra_period` frames when one is set (Direct media sets none). Every other frame is a P
//! frame referencing the one before; there are no B-frames. The bit rate, frame rate and QP cap
//! apply from the next frame without a key frame.

use crate::error::Error;
use crate::h264::level::level_idc;
use crate::h264::sps::{self, EncoderSequence, ENCODER_LOG2_MAX_FRAME_NUM};
use crate::h264::{pps, Profile};
use std::num::NonZeroU32;

pub(crate) const MIN_BITRATE_BPS: u32 = 100_000;
pub(crate) const MAX_BITRATE_BPS: u32 = 200_000_000;
pub(crate) const MAX_FPS: u32 = 240;
pub(crate) const MAX_QP: u8 = 51;
/// The picture order count advances by two a frame, as for a progressive stream of frames
/// (8.2.1); its bits beyond the slice header's lsb are kept modulo this, a multiple of every
/// MaxPicOrderCntLsb, so a long session never overflows the driver's 32-bit field.
///
/// Left as it is, knowingly: after 2^23 frames without an IDR picture (38.8 hours at 60 fps) the
/// count the driver is given drops back to 0 in the middle of a run of P frames. The slice
/// header's lsb wraps there as it always does, so the stream stays valid; only the absolute
/// counts in the picture and reference parameters jump, which no driver behaviour this crate
/// relies on reads for a P frame of one reference.
const POC_MODULUS: u32 = 1 << 24;

/// How an encoder starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderSettings {
    /// 100 000 ..= 200 000 000.
    pub bitrate_bps: u32,
    /// 1 ..= 240: the frame rate rate control plans for.
    pub fps: u32,
    /// The highest QP a frame may be coded with, 0 for no cap, else 1 ..= 51. Drivers that
    /// do not read VA-API's max_qp ignore it.
    pub max_qp: u8,
    /// An IDR picture every this many frames; None for key frames only at the start, on a new
    /// size and on request, as Direct media wants.
    pub intra_period: Option<NonZeroU32>,
}

/// One Annex-B access unit: SPS and PPS before every IDR picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub key: bool,
    /// True when this access unit is a key frame or an IDR-free RPI recovery P-frame.
    pub recovery: bool,
    /// The coded picture's size: the source's, rounded down to even.
    pub width: u32,
    pub height: u32,
}

/// The rate control a frame is encoded under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rate {
    pub bitrate_bps: u32,
    pub fps: u32,
    pub max_qp: u8,
}

impl Rate {
    pub(crate) fn new(bitrate_bps: u32, fps: u32, max_qp: u8) -> Result<Rate, Error> {
        if !(MIN_BITRATE_BPS..=MAX_BITRATE_BPS).contains(&bitrate_bps) {
            return Err(Error::Invalid(
                "the bit rate is outside 100 kbit/s to 200 Mbit/s",
            ));
        }
        if !(1..=MAX_FPS).contains(&fps) {
            return Err(Error::Invalid("the frame rate is outside 1 to 240"));
        }
        if max_qp > MAX_QP {
            return Err(Error::Invalid("the QP cap is above 51"));
        }
        Ok(Rate {
            bitrate_bps,
            fps,
            max_qp,
        })
    }
}

/// The reconstructed picture a P frame predicts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedReference {
    pub slot: usize,
    pub frame_num: u32,
    pub poc: u32,
    pub capture_us: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FramePlan {
    pub sequence: EncoderSequence,
    /// The coded size differs from the frame before's: new surfaces and a new context.
    pub is_new_size: bool,
    pub idr: bool,
    /// frame_num, already modulo MaxFrameNum.
    pub frame_num: u32,
    pub poc: u32,
    pub idr_pic_id: u16,
    /// The reconstructed surface this frame is coded into: in `0..=max_ref_frames`, never any
    /// active reference's slot.
    pub recon_slot: usize,
    /// Active DPB references, newest first (`references[0]` is primary L0 reference). Empty for IDR.
    pub references: Vec<PlannedReference>,
    /// The SPS and PPS NAL units to pack before an IDR picture, unescaped; None for other frames
    /// and for a driver that writes its own.
    pub parameter_sets: Option<(Vec<u8>, Vec<u8>)>,
    pub rate: Rate,
}

pub(crate) struct Planner {
    profile: Profile,
    packs_parameter_sets: bool,
    max_ref_frames: usize,
    intra_period: Option<NonZeroU32>,
    rate: Rate,
    sequence: Option<EncoderSequence>,
    key_requested: bool,
    /// Frames coded since the last IDR picture, that one included.
    since_idr: u32,
    idr_count: u32,
    /// Sliding-window DPB of active short-term references, oldest first, newest last.
    dpb: Vec<PlannedReference>,
}

impl Planner {
    pub(crate) fn new(
        settings: &EncoderSettings,
        profile: Profile,
        packs_parameter_sets: bool,
        max_ref_frames: u32,
    ) -> Result<Planner, Error> {
        let max_ref_frames = (max_ref_frames as usize).clamp(1, 4);
        Ok(Planner {
            profile,
            packs_parameter_sets,
            max_ref_frames,
            intra_period: settings.intra_period,
            rate: Rate::new(settings.bitrate_bps, settings.fps, settings.max_qp)?,
            sequence: None,
            key_requested: false,
            since_idr: 0,
            idr_count: 0,
            dpb: Vec::with_capacity(max_ref_frames),
        })
    }

    pub(crate) fn recon_surface_count(&self) -> usize {
        self.max_ref_frames + 1
    }

    /// Invalidates all DPB reference pictures captured after `acked_capture_us`.
    /// H.264 VA-API writes `gaps_in_frame_num_value_allowed_flag = false` and does not emit MMCO
    /// reference-list remapping, so dropping unacknowledged short-term references would produce
    /// illegal `frame_num` gaps; force a clean IDR instead (HEVC and AV1 perform IDR-free RPI).
    pub(crate) fn invalidate_after(&mut self, _acked_capture_us: i64) -> bool {
        self.dpb.clear();
        self.key_requested = true;
        false
    }

    /// The plan for the next frame, of a source `width` x `height`.
    #[cfg(test)]
    pub(crate) fn plan(&mut self, width: u32, height: u32) -> Result<FramePlan, Error> {
        self.plan_tagged(width, height, 0)
    }

    /// The plan for the next frame tagged with `capture_us` for RPI reference tracking.
    pub(crate) fn plan_tagged(
        &mut self,
        width: u32,
        height: u32,
        capture_us: i64,
    ) -> Result<FramePlan, Error> {
        let (width, height) = (width & !1, height & !1);
        if width == 0 || height == 0 {
            return Err(Error::Invalid(
                "a frame must be at least 2 pixels wide and high",
            ));
        }
        let needed_level = self
            .level_for(width, height, self.rate)
            .ok_or(Error::Invalid(
                "a frame of this size at this frame rate is beyond H.264 level 6.2",
            ))?;
        let is_new_size = self
            .sequence
            .is_none_or(|open| (open.width, open.height) != (width, height));
        let sequence = match self.sequence {
            Some(open) if !is_new_size => EncoderSequence {
                level_idc: open.level_idc.max(needed_level),
                ..open
            },
            _ => EncoderSequence {
                profile: self.profile,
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
            self.idr_count = self.idr_count.wrapping_add(1);
            self.key_requested = false;
            self.dpb.clear();
        }
        let frame_num = self.since_idr % (1 << ENCODER_LOG2_MAX_FRAME_NUM);
        let poc = (2 * self.since_idr) % POC_MODULUS;
        let references: Vec<PlannedReference> = if idr {
            Vec::new()
        } else {
            self.dpb.iter().rev().copied().collect()
        };
        let recon_slot = (0..self.recon_surface_count())
            .find(|slot| !self.dpb.iter().any(|r| r.slot == *slot))
            .unwrap_or(0);
        let parameter_sets = (idr && self.packs_parameter_sets)
            .then(|| (sps::write(&sequence), pps::write(self.profile)));
        self.sequence = Some(sequence);
        self.since_idr = self.since_idr.wrapping_add(1);
        if self.dpb.len() >= self.max_ref_frames {
            self.dpb.remove(0);
        }
        self.dpb.push(PlannedReference {
            slot: recon_slot,
            frame_num,
            poc,
            capture_us,
        });
        Ok(FramePlan {
            sequence,
            is_new_size,
            idr,
            frame_num,
            poc,
            idr_pic_id: (self.idr_count % (1 << 16)) as u16,
            recon_slot,
            references,
            parameter_sets,
            rate: self.rate,
        })
    }

    pub(crate) fn request_key_frame(&mut self) {
        self.key_requested = true;
    }

    /// Applies from the next frame. A rate the stream's level cannot carry makes that frame an
    /// IDR picture with a new SPS. A rate out of range, or one no level carries at the open
    /// size, is refused and changes nothing.
    pub(crate) fn set_rate(&mut self, bitrate_bps: u32, fps: u32, max_qp: u8) -> Result<(), Error> {
        let rate = Rate::new(bitrate_bps, fps, max_qp)?;
        if let Some(open) = self.sequence {
            self.level_for(open.width, open.height, rate)
                .ok_or(Error::Invalid(
                    "this frame rate at the current size is beyond H.264 level 6.2",
                ))?;
        }
        self.rate = rate;
        Ok(())
    }

    /// After a failed encode: the next frame opens a new session and is an IDR picture.
    pub(crate) fn restart(&mut self) {
        self.sequence = None;
        self.dpb.clear();
    }

    fn level_for(&self, width: u32, height: u32, rate: Rate) -> Option<u8> {
        level_idc(
            width.div_ceil(16),
            height.div_ceil(16),
            rate.fps,
            rate.bitrate_bps,
            self.profile,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::escape;
    use crate::h264::sps::Sps;

    fn settings(intra_period: Option<u32>) -> EncoderSettings {
        EncoderSettings {
            bitrate_bps: 5_000_000,
            fps: 30,
            max_qp: 36,
            intra_period: intra_period.and_then(NonZeroU32::new),
        }
    }

    fn planner(intra_period: Option<u32>) -> Planner {
        Planner::new(&settings(intra_period), Profile::High, true, 4).unwrap()
    }

    fn sps_of(plan: &FramePlan) -> Sps {
        let (sps, _) = plan
            .parameter_sets
            .as_ref()
            .expect("an IDR picture carries an SPS");
        Sps::parse(&escape(sps)).unwrap()
    }

    #[test]
    fn the_first_frame_is_an_idr_picture_and_each_p_frame_references_the_one_before() {
        let mut planner = planner(None);
        let first = planner.plan(1920, 1080).unwrap();
        assert!(first.idr && first.is_new_size && first.references.is_empty());
        assert_eq!((first.frame_num, first.poc), (0, 0));
        assert_eq!(sps_of(&first).display_size(), (1920, 1080));
        assert_eq!(sps_of(&first).max_num_ref_frames, 4);
        assert!(first
            .parameter_sets
            .as_ref()
            .is_some_and(|(_, pps)| !pps.is_empty()));

        let mut previous = first;
        for index in 1..300u32 {
            let plan = planner.plan(1920, 1080).unwrap();
            assert!(!plan.idr && !plan.is_new_size && plan.parameter_sets.is_none());
            assert_eq!(
                plan.frame_num,
                index % 256,
                "frame_num wraps at MaxFrameNum"
            );
            assert_eq!(plan.poc, 2 * index);
            assert_eq!(
                plan.references.first().copied(),
                Some(PlannedReference {
                    slot: previous.recon_slot,
                    frame_num: previous.frame_num,
                    poc: previous.poc,
                    capture_us: 0,
                })
            );
            assert!(
                !plan.references.iter().any(|r| r.slot == plan.recon_slot),
                "recon slot must never collide with an active reference"
            );
            assert_eq!(plan.references.len(), (index as usize).min(4));
            previous = plan;
        }
    }

    #[test]
    fn a_requested_key_frame_is_an_idr_picture_with_another_idr_pic_id() {
        let mut planner = planner(None);
        let first = planner.plan(640, 480).unwrap();
        planner.plan(640, 480).unwrap();
        planner.request_key_frame();
        let key = planner.plan(640, 480).unwrap();
        assert!(key.idr && !key.is_new_size && key.references.is_empty());
        assert!(key.parameter_sets.is_some());
        assert_eq!((key.frame_num, key.poc), (0, 0));
        assert_ne!(key.idr_pic_id, first.idr_pic_id);
        assert!(
            !planner.plan(640, 480).unwrap().idr,
            "one request, one key frame"
        );
    }

    #[test]
    fn an_intra_period_makes_every_nth_frame_an_idr_picture() {
        let mut planner = planner(Some(3));
        let idr: Vec<bool> = (0..7)
            .map(|_| planner.plan(640, 480).unwrap().idr)
            .collect();
        assert_eq!(idr, [true, false, false, true, false, false, true]);
    }

    #[test]
    fn a_new_coded_size_is_a_new_sequence_and_odd_sizes_round_down() {
        let mut planner = planner(None);
        planner.plan(1920, 1080).unwrap();
        let smaller = planner.plan(1280, 720).unwrap();
        assert!(smaller.idr && smaller.is_new_size);
        assert_eq!(sps_of(&smaller).display_size(), (1280, 720));
        // 1281x721 codes as 1280x720, the size already open.
        let odd = planner.plan(1281, 721).unwrap();
        assert!(!odd.idr && !odd.is_new_size);
        assert_eq!((odd.sequence.width, odd.sequence.height), (1280, 720));
    }

    #[test]
    fn a_new_rate_applies_at_once_and_needs_a_key_frame_only_past_the_level() {
        let mut planner = planner(None);
        let first = planner.plan(1920, 1080).unwrap();
        assert_eq!(first.sequence.level_idc, 40);

        planner.set_rate(4_000_000, 30, 30).unwrap();
        let slower = planner.plan(1920, 1080).unwrap();
        assert!(!slower.idr);
        assert_eq!(
            slower.rate,
            Rate {
                bitrate_bps: 4_000_000,
                fps: 30,
                max_qp: 30
            }
        );

        // 1080p at 60 is past level 4's macroblock rate.
        planner.set_rate(4_000_000, 60, 30).unwrap();
        let faster = planner.plan(1920, 1080).unwrap();
        assert!(faster.idr && !faster.is_new_size);
        assert_eq!(sps_of(&faster).level_idc, 42);

        // Back to 30: the level is not lowered, so no key frame.
        planner.set_rate(4_000_000, 30, 30).unwrap();
        let back = planner.plan(1920, 1080).unwrap();
        assert!(!back.idr);
        assert_eq!(back.sequence.level_idc, 42);
    }

    #[test]
    fn rates_and_sizes_out_of_range_are_refused_and_change_nothing() {
        let mut planner = planner(None);
        planner.plan(640, 480).unwrap();
        for (bitrate, fps, max_qp) in [
            (MIN_BITRATE_BPS - 1, 30, 0),
            (MAX_BITRATE_BPS + 1, 30, 0),
            (5_000_000, 0, 0),
            (5_000_000, MAX_FPS + 1, 0),
            (5_000_000, 30, MAX_QP + 1),
        ] {
            assert!(matches!(
                planner.set_rate(bitrate, fps, max_qp),
                Err(Error::Invalid(_))
            ));
        }
        let unchanged = planner.plan(640, 480).unwrap();
        assert_eq!(unchanged.rate, Rate::new(5_000_000, 30, 36).unwrap());
        assert!(!unchanged.idr);

        assert!(matches!(planner.plan(1, 480), Err(Error::Invalid(_))));
        // 139 264 macroblocks is the most any level allows.
        assert!(matches!(
            planner.plan(8192, 4352 + 16),
            Err(Error::Invalid(_))
        ));
        assert!(
            !planner.plan(640, 480).unwrap().idr,
            "a refused size leaves the stream as it was"
        );

        let bad = EncoderSettings {
            fps: 0,
            ..settings(None)
        };
        assert!(Planner::new(&bad, Profile::High, true, 4).is_err());
    }

    #[test]
    fn after_a_failure_the_next_frame_opens_a_new_session_with_an_idr_picture() {
        let mut planner = planner(None);
        planner.plan(640, 480).unwrap();
        planner.plan(640, 480).unwrap();
        planner.restart();
        let next = planner.plan(640, 480).unwrap();
        assert!(next.idr && next.is_new_size && next.references.is_empty());
    }

    #[test]
    fn a_driver_that_writes_its_own_parameter_sets_is_given_none() {
        let mut planner = Planner::new(&settings(None), Profile::Main, false, 2).unwrap();
        let first = planner.plan(640, 480).unwrap();
        assert!(first.idr && first.parameter_sets.is_none());
    }

    #[test]
    fn rpi_invalidation_forces_clean_idr_without_frame_num_gaps() {
        let mut planner = planner(None);
        let f0 = planner.plan_tagged(1280, 720, 1_000).unwrap();
        let f1 = planner.plan_tagged(1280, 720, 2_000).unwrap();
        let _f2 = planner.plan_tagged(1280, 720, 3_000).unwrap();
        assert!(f0.idr && !f1.idr);

        // H.264 VA-API forces IDR on invalidation so `frame_num` never jumps while
        // `gaps_in_frame_num_value_allowed_flag == 0`.
        assert!(!planner.invalidate_after(2_000));
        let recovered = planner.plan_tagged(1280, 720, 5_000).unwrap();
        assert!(recovered.idr && recovered.frame_num == 0 && recovered.references.is_empty());
    }

    #[test]
    fn a_size_or_rate_beyond_level_six_two_is_refused_and_changes_nothing() {
        let mut planner = planner(None);
        // 1056 macroblocks wide is past every level's side limit, though only 1056 in all.
        assert!(matches!(
            planner.plan(1056 * 16, 16),
            Err(Error::Invalid(_))
        ));
        assert!(planner.plan(1055 * 16, 16).unwrap().idr);

        // 8K at 30 is level 6; at 240 it is past level 6.2's macroblock rate.
        let first = planner.plan(7680, 4320).unwrap();
        assert_eq!(first.sequence.level_idc, 60);
        assert!(matches!(
            planner.set_rate(5_000_000, 240, 36),
            Err(Error::Invalid(_))
        ));
        let next = planner.plan(7680, 4320).unwrap();
        assert!(!next.idr);
        assert_eq!(next.rate, Rate::new(5_000_000, 30, 36).unwrap());

        // A rate fine for a small picture refuses a frame too large for it.
        let mut fast = Planner::new(
            &EncoderSettings {
                fps: 240,
                ..settings(None)
            },
            Profile::High,
            true,
            4,
        )
        .unwrap();
        fast.plan(1920, 1080).unwrap();
        assert!(matches!(fast.plan(7680, 4320), Err(Error::Invalid(_))));
        assert!(!fast.plan(1920, 1080).unwrap().idr);
    }
}
