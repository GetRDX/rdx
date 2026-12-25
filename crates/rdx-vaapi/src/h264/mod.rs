//! The parts of H.264 (ITU-T H.264, 2024) that VA-API leaves to its caller: the encoder's SPS
//! and PPS, and on the decoding side the parameter sets, slice headers and reference picture
//! bookkeeping that fill the picture and slice parameter buffers.
//!
//! Scoped to what RDX hosts send: progressive 4:2:0 8-bit Constrained Baseline, Main and High
//! with I and P slices. Interlaced pictures, B slices, scaling matrices, slice groups and
//! picture order count type 1 are refused as unsupported, never guessed at.

pub(crate) mod decode;
pub(crate) mod level;
#[cfg(all(test, target_os = "linux"))]
mod openh264_qp;
pub(crate) mod pps;
pub(crate) mod slice;
pub(crate) mod sps;

/// The H.264 profiles this crate encodes and decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Profile {
    ConstrainedBaseline,
    Main,
    High,
}

impl Profile {
    /// profile_idc (A.2).
    pub(crate) fn idc(self) -> u8 {
        match self {
            Profile::ConstrainedBaseline => 66,
            Profile::Main => 77,
            Profile::High => 100,
        }
    }

    /// The constraint_set flags byte: Constrained Baseline is profile 66 with
    /// constraint_set0_flag and constraint_set1_flag (A.2.1.1).
    pub(crate) fn constraint_flags(self) -> u8 {
        match self {
            Profile::ConstrainedBaseline => 0xc0,
            Profile::Main | Profile::High => 0,
        }
    }

    /// CABAC where the profile has it.
    pub(crate) fn is_cabac(self) -> bool {
        self != Profile::ConstrainedBaseline
    }

    /// The 8x8 transform, High's main gain over Main.
    pub(crate) fn has_transform_8x8(self) -> bool {
        self == Profile::High
    }

    /// The profile a stream's SPS needs a decoder for; None for one this crate does not take.
    pub(crate) fn of_stream(profile_idc: u8) -> Option<Profile> {
        match profile_idc {
            66 => Some(Profile::ConstrainedBaseline),
            77 => Some(Profile::Main),
            100 => Some(Profile::High),
            _ => None,
        }
    }
}

/// The NAL unit header byte (7.3.1).
pub(crate) fn nal_header(ref_idc: u8, unit_type: u8) -> u8 {
    (ref_idc << 5) | unit_type
}
