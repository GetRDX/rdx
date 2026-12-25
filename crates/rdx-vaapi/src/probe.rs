//! What a VA-API driver offers for H.264, and the choice the encoder and decoder make from it.
//! The Linux side reads the driver's profiles, entrypoints and attributes into [`Capability`]
//! values; the choice itself is plain data so it is tested everywhere.

use crate::error::Unavailable;
use crate::h264::Profile;
use std::path::PathBuf;

/// VA_RT_FORMAT_YUV420.
pub(crate) const RT_FORMAT_YUV420: u32 = 0x0000_0001;
/// VA_RT_FORMAT_YUV444.
pub(crate) const RT_FORMAT_YUV444: u32 = 0x0000_0004;
/// VA_RT_FORMAT_YUV420_10.
pub(crate) const RT_FORMAT_YUV420_10: u32 = 0x0000_0100;
/// VA_RT_FORMAT_YUV444_10.
#[allow(dead_code)]
pub(crate) const RT_FORMAT_YUV444_10: u32 = 0x0000_0400;
/// VA_RC_CBR.
pub(crate) const RATE_CONTROL_CBR: u32 = 0x2;
/// VA_ENC_PACKED_HEADER_SEQUENCE and VA_ENC_PACKED_HEADER_PICTURE: the SPS and PPS the encoder
/// writes itself. Slice headers are left to the driver, which knows the QP its rate control
/// chose.
pub(crate) const PACKED_SEQUENCE: u32 = 0x1;
pub(crate) const PACKED_PICTURE: u32 = 0x2;

/// A VA entrypoint for H.264.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entrypoint {
    /// VAEntrypointVLD.
    Decode,
    /// VAEntrypointEncSlice.
    Encode,
    /// VAEntrypointEncSliceLP: the fixed-function, low-power encoder (Intel's VDEnc).
    EncodeLowPower,
}

/// Video codecs supported by the VA-API encoder and decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// Default reference count when a driver does not report `VAConfigAttribEncMaxRefFrames`.
pub(crate) const DEFAULT_MAX_REF_FRAMES: u32 = 2;
/// Maximum reference frames tracked in the low-latency encoder DPB ring.
pub(crate) const MAX_ENC_REF_FRAMES: u32 = 4;

/// Resolves the usable L0 reference frame count from `VAConfigAttribEncMaxRefFrames` (bits 15:0),
/// clamped to `1..=MAX_ENC_REF_FRAMES` (defaulting to `DEFAULT_MAX_REF_FRAMES` when unreported).
pub(crate) fn resolve_max_ref_frames(attrib_value: u32) -> u32 {
    let l0 = attrib_value & 0xffff;
    if l0 == 0 {
        DEFAULT_MAX_REF_FRAMES
    } else {
        l0.clamp(1, MAX_ENC_REF_FRAMES)
    }
}

/// One profile and entrypoint a driver offers, with the attributes the choice reads. An
/// attribute the driver does not report is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capability {
    pub profile: Profile,
    pub entrypoint: Entrypoint,
    pub rt_formats: u32,
    pub rate_controls: u32,
    pub packed_headers: u32,
    pub max_ref_frames: u32,
}

/// The encoder a driver is used with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeChoice {
    pub profile: Profile,
    /// VAEntrypointEncSliceLP rather than VAEntrypointEncSlice.
    pub low_power: bool,
    /// The packed headers the encoder sends: its own SPS and PPS when the driver takes both,
    /// else none, and the driver writes them.
    pub(crate) packed_headers: u32,
    /// Number of L0 reference frames the encoder maintains in its DPB (`1..=4`, `>= 2` enables
    /// multi-reference / Reference Picture Invalidation recovery).
    pub max_ref_frames: u32,
}

impl EncodeChoice {
    /// Whether the stream carries the encoder's own SPS, with its colour description.
    pub fn packs_parameter_sets(&self) -> bool {
        self.packed_headers != 0
    }
}

/// The decoder a driver is used with: the highest profile it decodes, which takes every lower
/// one's streams, and the others it offers, since a stream is decoded with its own profile where
/// the driver has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeChoice {
    pub profile: Profile,
    /// Every profile the driver decodes, a bit each ([`profile_bit`]).
    pub(crate) offered: u8,
}

fn profile_bit(profile: Profile) -> u8 {
    1 << profile as u8
}

impl DecodeChoice {
    /// The VA profile a stream of `stream`'s profile is decoded with: its own where the driver
    /// offers it, as FFmpeg chooses, else the highest the driver offers when that takes the
    /// stream; None when nothing does.
    pub(crate) fn config_profile(&self, stream: Profile) -> Option<Profile> {
        if self.offered & profile_bit(stream) != 0 {
            return Some(stream);
        }
        (self.profile >= stream).then_some(self.profile)
    }
}

/// What [`crate::probe`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The render node the choices were made on.
    pub device: Option<PathBuf>,
    /// The driver's vendor string.
    pub driver: Option<String>,
    pub encode: Result<EncodeChoice, Unavailable>,
    pub decode: Result<DecodeChoice, Unavailable>,
}

/// The encoder to use: a 4:2:0 H.264 encoder with constant bit rate control, the low-power one
/// first (the lower latency, and on recent Intel GPUs the only one), then High before Main
/// before Constrained Baseline.
pub(crate) fn choose_encoder(
    found: &[Capability],
    driver: &str,
) -> Result<EncodeChoice, Unavailable> {
    let mut encoders: Vec<&Capability> = found
        .iter()
        .filter(|c| c.entrypoint != Entrypoint::Decode && c.rt_formats & RT_FORMAT_YUV420 != 0)
        .collect();
    if encoders.is_empty() {
        return Err(Unavailable::NoH264Encode {
            driver: driver.into(),
        });
    }
    encoders.retain(|c| c.rate_controls & RATE_CONTROL_CBR != 0);
    let best = encoders
        .into_iter()
        .max_by_key(|c| (c.entrypoint == Entrypoint::EncodeLowPower, c.profile))
        .ok_or_else(|| Unavailable::NoConstantBitrate {
            driver: driver.into(),
        })?;
    let both = PACKED_SEQUENCE | PACKED_PICTURE;
    Ok(EncodeChoice {
        profile: best.profile,
        low_power: best.entrypoint == Entrypoint::EncodeLowPower,
        packed_headers: if best.packed_headers & both == both {
            both
        } else {
            0
        },
        max_ref_frames: resolve_max_ref_frames(best.max_ref_frames),
    })
}

/// The decoder to use: High before Main before Constrained Baseline.
pub(crate) fn choose_decoder(
    found: &[Capability],
    driver: &str,
) -> Result<DecodeChoice, Unavailable> {
    let decoders = found
        .iter()
        .filter(|c| c.entrypoint == Entrypoint::Decode && c.rt_formats & RT_FORMAT_YUV420 != 0);
    let offered = decoders
        .clone()
        .fold(0, |bits, c| bits | profile_bit(c.profile));
    decoders
        .map(|c| c.profile)
        .max()
        .map(|profile| DecodeChoice { profile, offered })
        .ok_or_else(|| Unavailable::NoH264Decode {
            driver: driver.into(),
        })
}

/// An HEVC (H.265) profile queried from a VA-API driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HevcProfile {
    /// HEVC Main (8-bit 4:2:0, `VAProfileHEVCMain = 17`).
    Main,
    /// HEVC Main 10 (10-bit 4:2:0, `VAProfileHEVCMain10 = 18`).
    Main10,
    /// HEVC Range Extensions Main 4:4:4 (8-bit 4:4:4, `VAProfileHEVCMain444 = 26`).
    Main444,
    /// HEVC Screen Content Coding Main 4:4:4 (8-bit 4:4:4 SCC, `VAProfileHEVCSccMain444 = 31`).
    SccMain444,
}

impl HevcProfile {
    /// Whether this profile carries 4:4:4 chroma.
    pub const fn is_444(self) -> bool {
        matches!(self, Self::Main444 | Self::SccMain444)
    }

    /// The `VA_RT_FORMAT_*` bit required for this profile.
    pub(crate) const fn required_rt_format(self) -> u32 {
        match self {
            Self::Main => RT_FORMAT_YUV420,
            Self::Main10 => RT_FORMAT_YUV420_10,
            Self::Main444 | Self::SccMain444 => RT_FORMAT_YUV444,
        }
    }
}

/// One HEVC profile and entrypoint a driver offers, with the attributes the probe reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HevcCapability {
    pub profile: HevcProfile,
    pub(crate) entrypoint: Entrypoint,
    pub rt_formats: u32,
    pub rate_controls: u32,
    pub packed_headers: u32,
    pub max_ref_frames: u32,
}

/// The HEVC encoder choice selected from a driver's capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HevcEncodeChoice {
    pub profile: HevcProfile,
    /// `VAEntrypointEncSliceLP` (e.g., Intel VDEnc) rather than `VAEntrypointEncSlice`.
    pub low_power: bool,
    /// Packed parameter-set headers accepted (`PACKED_SEQUENCE | PACKED_PICTURE`), else 0.
    pub(crate) packed_headers: u32,
    /// Usable L0 reference frames (`1..=4`).
    pub max_ref_frames: u32,
}

impl HevcEncodeChoice {
    /// Whether the driver accepts packed sequence and picture parameter sets.
    pub fn packs_parameter_sets(&self) -> bool {
        self.packed_headers != 0
    }
}

/// The HEVC decoder choice selected from a driver's capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HevcDecodeChoice {
    pub profile: HevcProfile,
}

/// What HEVC capabilities a VA-API driver offers across 8-bit 4:2:0, 10-bit 4:2:0, and 4:4:4.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HevcProbe {
    /// The render node the choices were made on.
    pub device: Option<PathBuf>,
    /// The driver's vendor string.
    pub driver: Option<String>,
    /// Best 8-bit 4:2:0 HEVC Main CBR encoder (low-power VDEnc preferred).
    pub encode_main: Option<HevcEncodeChoice>,
    /// Best 10-bit 4:2:0 HEVC Main 10 CBR encoder (low-power VDEnc preferred).
    pub encode_main10: Option<HevcEncodeChoice>,
    /// Best 8-bit 4:4:4 HEVC CBR encoder (low-power VDEnc preferred, then `Main444` before `SccMain444`).
    pub encode_444: Option<HevcEncodeChoice>,
    /// 8-bit 4:2:0 HEVC Main decoder.
    pub decode_main: Option<HevcDecodeChoice>,
    /// 10-bit 4:2:0 HEVC Main 10 decoder.
    pub decode_main10: Option<HevcDecodeChoice>,
    /// 8-bit 4:4:4 HEVC decoder (`SccMain444` preferred over `Main444` when both are offered).
    pub decode_444: Option<HevcDecodeChoice>,
}

impl HevcProbe {
    /// Whether the driver offers any usable HEVC encode or decode capability.
    pub fn any_supported(&self) -> bool {
        self.encode_main.is_some()
            || self.encode_main10.is_some()
            || self.encode_444.is_some()
            || self.decode_main.is_some()
            || self.decode_main10.is_some()
            || self.decode_444.is_some()
    }
}

fn choose_hevc_encode_matching(
    found: &[HevcCapability],
    matches_profile: impl Fn(HevcProfile) -> bool,
) -> Option<HevcEncodeChoice> {
    let both = PACKED_SEQUENCE | PACKED_PICTURE;
    found
        .iter()
        .filter(|c| {
            c.entrypoint != Entrypoint::Decode
                && matches_profile(c.profile)
                && c.rt_formats & c.profile.required_rt_format() != 0
                && c.rate_controls & RATE_CONTROL_CBR != 0
        })
        // Prefer low-power VDEnc first, then standard Range Extensions Main 4:4:4 over SCC 4:4:4
        // for broadest cross-platform decoder compatibility.
        .max_by_key(|c| {
            (
                c.entrypoint == Entrypoint::EncodeLowPower,
                c.profile == HevcProfile::Main444,
            )
        })
        .map(|best| HevcEncodeChoice {
            profile: best.profile,
            low_power: best.entrypoint == Entrypoint::EncodeLowPower,
            packed_headers: if best.packed_headers & both == both {
                both
            } else {
                0
            },
            max_ref_frames: resolve_max_ref_frames(best.max_ref_frames),
        })
}

fn choose_hevc_decode_matching(
    found: &[HevcCapability],
    matches_profile: impl Fn(HevcProfile) -> bool,
) -> Option<HevcDecodeChoice> {
    found
        .iter()
        .filter(|c| {
            c.entrypoint == Entrypoint::Decode
                && matches_profile(c.profile)
                && c.rt_formats & c.profile.required_rt_format() != 0
        })
        .map(|c| c.profile)
        .max()
        .map(|profile| HevcDecodeChoice { profile })
}

/// Summarises a driver's HEVC encode and decode capabilities from its queried [`HevcCapability`]
/// list.
pub(crate) fn choose_hevc_probe(
    found: &[HevcCapability],
    device: Option<PathBuf>,
    driver: Option<String>,
) -> HevcProbe {
    HevcProbe {
        device,
        driver,
        encode_main: choose_hevc_encode_matching(found, |p| p == HevcProfile::Main),
        encode_main10: choose_hevc_encode_matching(found, |p| p == HevcProfile::Main10),
        encode_444: choose_hevc_encode_matching(found, HevcProfile::is_444),
        decode_main: choose_hevc_decode_matching(found, |p| p == HevcProfile::Main),
        decode_main10: choose_hevc_decode_matching(found, |p| p == HevcProfile::Main10),
        decode_444: choose_hevc_decode_matching(found, HevcProfile::is_444),
    }
}

/// An AV1 profile queried from a VA-API driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Av1Profile {
    /// AV1 Main Profile 0 (8-bit/10-bit 4:2:0, `VAProfileAV1Profile0 = 32`).
    Profile0,
}

/// One AV1 profile and entrypoint a driver offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1Capability {
    pub profile: Av1Profile,
    pub(crate) entrypoint: Entrypoint,
    pub rt_formats: u32,
    pub rate_controls: u32,
    pub packed_headers: u32,
    pub max_ref_frames: u32,
}

/// The AV1 encoder choice selected from a driver's capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1EncodeChoice {
    pub profile: Av1Profile,
    pub low_power: bool,
    pub(crate) packed_headers: u32,
    pub max_ref_frames: u32,
}

impl Av1EncodeChoice {
    pub fn packs_sequence_header(&self) -> bool {
        self.packed_headers & PACKED_SEQUENCE != 0
    }

    pub fn packs_frame_header(&self) -> bool {
        self.packed_headers & PACKED_PICTURE != 0
    }
}

/// The AV1 decoder choice selected from a driver's capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1DecodeChoice {
    pub profile: Av1Profile,
}

/// What AV1 capabilities a VA-API driver offers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Av1Probe {
    pub device: Option<PathBuf>,
    pub driver: Option<String>,
    pub encode: Option<Av1EncodeChoice>,
    pub decode: Option<Av1DecodeChoice>,
}

impl Av1Probe {
    pub fn any_supported(&self) -> bool {
        self.encode.is_some() || self.decode.is_some()
    }
}

pub(crate) fn choose_av1_probe(
    found: &[Av1Capability],
    device: Option<PathBuf>,
    driver: Option<String>,
) -> Av1Probe {
    let encode = found
        .iter()
        .filter(|c| {
            c.entrypoint != Entrypoint::Decode
                && c.rt_formats & RT_FORMAT_YUV420 != 0
                && c.rate_controls & RATE_CONTROL_CBR != 0
        })
        .max_by_key(|c| c.entrypoint == Entrypoint::EncodeLowPower)
        .map(|best| Av1EncodeChoice {
            profile: best.profile,
            low_power: best.entrypoint == Entrypoint::EncodeLowPower,
            // Preserve both PACKED_SEQUENCE and PACKED_PICTURE when advertised so encode_av1
            // submits packed Sequence Header + Frame Header OBUs on drivers that require them.
            packed_headers: best.packed_headers & (PACKED_SEQUENCE | PACKED_PICTURE),
            max_ref_frames: resolve_max_ref_frames(best.max_ref_frames),
        });
    let decode = found
        .iter()
        .find(|c| c.entrypoint == Entrypoint::Decode && c.rt_formats & RT_FORMAT_YUV420 != 0)
        .map(|c| Av1DecodeChoice { profile: c.profile });
    Av1Probe {
        device,
        driver,
        encode,
        decode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRIVER: &str = "test driver";
    const BOTH_PACKED: u32 = PACKED_SEQUENCE | PACKED_PICTURE | 0x4;

    fn encode(profile: Profile, entrypoint: Entrypoint, rate_controls: u32) -> Capability {
        Capability {
            profile,
            entrypoint,
            rt_formats: RT_FORMAT_YUV420,
            rate_controls,
            packed_headers: BOTH_PACKED,
            max_ref_frames: 4,
        }
    }

    fn decode(profile: Profile) -> Capability {
        Capability {
            profile,
            entrypoint: Entrypoint::Decode,
            rt_formats: RT_FORMAT_YUV420,
            rate_controls: 0,
            packed_headers: 0,
            max_ref_frames: 0,
        }
    }

    /// VA_RC_CQP and VA_RC_VBR, without CBR.
    const NO_CBR: u32 = 0x10 | 0x4;

    #[test]
    fn the_low_power_encoder_is_chosen_when_it_keeps_a_constant_bit_rate() {
        let both = [
            encode(Profile::Main, Entrypoint::Encode, RATE_CONTROL_CBR),
            encode(Profile::High, Entrypoint::Encode, RATE_CONTROL_CBR),
            encode(
                Profile::High,
                Entrypoint::EncodeLowPower,
                RATE_CONTROL_CBR | NO_CBR,
            ),
        ];
        let choice = choose_encoder(&both, DRIVER).unwrap();
        assert_eq!((choice.profile, choice.low_power), (Profile::High, true));
        // Only the SPS and PPS are packed, never slice headers.
        assert_eq!(choice.packed_headers, PACKED_SEQUENCE | PACKED_PICTURE);

        // A low-power encoder without its firmware offers no CBR; the other one is used.
        let without_firmware = [
            encode(Profile::High, Entrypoint::EncodeLowPower, NO_CBR),
            encode(Profile::Main, Entrypoint::Encode, RATE_CONTROL_CBR),
        ];
        let choice = choose_encoder(&without_firmware, DRIVER).unwrap();
        assert_eq!((choice.profile, choice.low_power), (Profile::Main, false));
    }

    #[test]
    fn a_driver_that_takes_only_part_of_the_parameter_sets_packs_none() {
        let mut sequence_only = encode(
            Profile::ConstrainedBaseline,
            Entrypoint::Encode,
            RATE_CONTROL_CBR,
        );
        sequence_only.packed_headers = PACKED_SEQUENCE;
        let choice = choose_encoder(&[sequence_only], DRIVER).unwrap();
        assert_eq!(choice.profile, Profile::ConstrainedBaseline);
        assert!(!choice.packs_parameter_sets());
    }

    #[test]
    fn a_driver_without_a_usable_encoder_says_which_part_is_missing() {
        let decode_only = [decode(Profile::High)];
        assert_eq!(
            choose_encoder(&decode_only, DRIVER),
            Err(Unavailable::NoH264Encode {
                driver: DRIVER.into()
            })
        );
        let cqp_only = [encode(Profile::High, Entrypoint::Encode, NO_CBR)];
        assert_eq!(
            choose_encoder(&cqp_only, DRIVER),
            Err(Unavailable::NoConstantBitrate {
                driver: DRIVER.into()
            })
        );
        let mut no_420 = encode(Profile::High, Entrypoint::Encode, RATE_CONTROL_CBR);
        no_420.rt_formats = 0x4; // VA_RT_FORMAT_YUV444
        assert_eq!(
            choose_encoder(&[no_420], DRIVER),
            Err(Unavailable::NoH264Encode {
                driver: DRIVER.into()
            })
        );
    }

    #[test]
    fn the_decoder_takes_the_highest_profile_and_refuses_a_driver_without_one() {
        let found = [
            decode(Profile::Main),
            decode(Profile::High),
            decode(Profile::ConstrainedBaseline),
        ];
        assert_eq!(
            choose_decoder(&found, DRIVER).unwrap().profile,
            Profile::High
        );
        assert_eq!(
            choose_decoder(&[decode(Profile::Main)], DRIVER)
                .unwrap()
                .profile,
            Profile::Main
        );
        let encode_only = [encode(Profile::High, Entrypoint::Encode, RATE_CONTROL_CBR)];
        assert_eq!(
            choose_decoder(&encode_only, DRIVER),
            Err(Unavailable::NoH264Decode {
                driver: DRIVER.into()
            })
        );
    }

    #[test]
    fn a_stream_is_decoded_with_its_own_profile_where_offered_else_the_highest_that_takes_it() {
        use Profile::{ConstrainedBaseline, High, Main};
        let every = choose_decoder(
            &[decode(ConstrainedBaseline), decode(Main), decode(High)],
            DRIVER,
        )
        .unwrap();
        for stream in [ConstrainedBaseline, Main, High] {
            assert_eq!(every.config_profile(stream), Some(stream));
        }
        let main_only = choose_decoder(&[decode(Main)], DRIVER).unwrap();
        assert_eq!(main_only.config_profile(ConstrainedBaseline), Some(Main));
        assert_eq!(main_only.config_profile(Main), Some(Main));
        assert_eq!(main_only.config_profile(High), None);
        let without_main =
            choose_decoder(&[decode(ConstrainedBaseline), decode(High)], DRIVER).unwrap();
        assert_eq!(without_main.config_profile(Main), Some(High));
    }

    fn hevc_encode(
        profile: HevcProfile,
        entrypoint: Entrypoint,
        rt_formats: u32,
        rate_controls: u32,
    ) -> HevcCapability {
        HevcCapability {
            profile,
            entrypoint,
            rt_formats,
            rate_controls,
            packed_headers: BOTH_PACKED,
            max_ref_frames: 4,
        }
    }

    fn hevc_decode(profile: HevcProfile, rt_formats: u32) -> HevcCapability {
        HevcCapability {
            profile,
            entrypoint: Entrypoint::Decode,
            rt_formats,
            rate_controls: 0,
            packed_headers: 0,
            max_ref_frames: 0,
        }
    }

    #[test]
    fn hevc_probe_selects_main_main10_and_444_with_low_power_preference() {
        let caps = [
            hevc_encode(
                HevcProfile::Main,
                Entrypoint::Encode,
                RT_FORMAT_YUV420,
                RATE_CONTROL_CBR,
            ),
            hevc_encode(
                HevcProfile::Main,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV420,
                RATE_CONTROL_CBR,
            ),
            hevc_encode(
                HevcProfile::Main10,
                Entrypoint::Encode,
                RT_FORMAT_YUV420_10,
                RATE_CONTROL_CBR,
            ),
            hevc_encode(
                HevcProfile::Main444,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV444,
                RATE_CONTROL_CBR,
            ),
            hevc_encode(
                HevcProfile::SccMain444,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV444,
                RATE_CONTROL_CBR,
            ),
            hevc_decode(HevcProfile::Main, RT_FORMAT_YUV420),
            hevc_decode(HevcProfile::Main10, RT_FORMAT_YUV420_10),
            hevc_decode(HevcProfile::Main444, RT_FORMAT_YUV444),
            hevc_decode(HevcProfile::SccMain444, RT_FORMAT_YUV444),
        ];

        let probed = choose_hevc_probe(&caps, None, Some(DRIVER.into()));
        assert!(probed.any_supported());
        assert_eq!(
            probed.encode_main,
            Some(HevcEncodeChoice {
                profile: HevcProfile::Main,
                low_power: true,
                packed_headers: PACKED_SEQUENCE | PACKED_PICTURE,
                max_ref_frames: 4,
            })
        );
        assert!(probed.encode_main.unwrap().packs_parameter_sets());
        assert_eq!(
            probed.encode_main10,
            Some(HevcEncodeChoice {
                profile: HevcProfile::Main10,
                low_power: false,
                packed_headers: PACKED_SEQUENCE | PACKED_PICTURE,
                max_ref_frames: 4,
            })
        );
        // Same entrypoint (low-power): Main444 is preferred over SccMain444 for broadest decoder
        // compatibility across platforms.
        assert_eq!(
            probed.encode_444,
            Some(HevcEncodeChoice {
                profile: HevcProfile::Main444,
                low_power: true,
                packed_headers: PACKED_SEQUENCE | PACKED_PICTURE,
                max_ref_frames: 4,
            })
        );
        assert_eq!(
            probed.decode_main,
            Some(HevcDecodeChoice {
                profile: HevcProfile::Main
            })
        );
        assert_eq!(
            probed.decode_main10,
            Some(HevcDecodeChoice {
                profile: HevcProfile::Main10
            })
        );
        // Decode prefers the superset SccMain444 profile when both 4:4:4 decoders are present.
        assert_eq!(
            probed.decode_444,
            Some(HevcDecodeChoice {
                profile: HevcProfile::SccMain444
            })
        );
    }

    #[test]
    fn hevc_encode_falls_back_when_low_power_lacks_cbr_or_uses_scc_low_power() {
        // Low-power VDEnc without CBR firmware falls back to standard EncSlice with CBR.
        let no_lp_cbr = [
            hevc_encode(
                HevcProfile::Main,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV420,
                NO_CBR,
            ),
            hevc_encode(
                HevcProfile::Main,
                Entrypoint::Encode,
                RT_FORMAT_YUV420,
                RATE_CONTROL_CBR,
            ),
            // Low-power SCC 4:4:4 beats non-LP Main 4:4:4 when both support CBR.
            hevc_encode(
                HevcProfile::Main444,
                Entrypoint::Encode,
                RT_FORMAT_YUV444,
                RATE_CONTROL_CBR,
            ),
            hevc_encode(
                HevcProfile::SccMain444,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV444,
                RATE_CONTROL_CBR,
            ),
        ];
        let probed = choose_hevc_probe(&no_lp_cbr, None, None);
        assert_eq!(
            probed.encode_main.map(|c| (c.profile, c.low_power)),
            Some((HevcProfile::Main, false))
        );
        assert_eq!(
            probed.encode_444.map(|c| (c.profile, c.low_power)),
            Some((HevcProfile::SccMain444, true))
        );
    }

    #[test]
    fn hevc_probe_rejects_mismatched_rt_formats_and_non_cbr_encoders() {
        let invalid = [
            // Main 4:4:4 without VA_RT_FORMAT_YUV444 (only 4:2:0 advertised) must not match 4:4:4.
            hevc_encode(
                HevcProfile::Main444,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV420,
                RATE_CONTROL_CBR,
            ),
            // Main 10 without VA_RT_FORMAT_YUV420_10 must not match Main10.
            hevc_encode(
                HevcProfile::Main10,
                Entrypoint::EncodeLowPower,
                RT_FORMAT_YUV420,
                RATE_CONTROL_CBR,
            ),
            // Main without CBR must not be selected for encode.
            hevc_encode(
                HevcProfile::Main,
                Entrypoint::Encode,
                RT_FORMAT_YUV420,
                NO_CBR,
            ),
            // 4:4:4 decode without YUV444 RT format must be rejected.
            hevc_decode(HevcProfile::Main444, RT_FORMAT_YUV420),
            hevc_decode(HevcProfile::SccMain444, RT_FORMAT_YUV420_10),
        ];
        let probed = choose_hevc_probe(&invalid, None, None);
        assert!(!probed.any_supported());
        assert_eq!(probed.encode_main, None);
        assert_eq!(probed.encode_main10, None);
        assert_eq!(probed.encode_444, None);
        assert_eq!(probed.decode_main, None);
        assert_eq!(probed.decode_main10, None);
        assert_eq!(probed.decode_444, None);
    }

    #[test]
    fn hevc_encode_partial_packed_headers_disables_packing() {
        let mut partial = hevc_encode(
            HevcProfile::Main444,
            Entrypoint::Encode,
            RT_FORMAT_YUV444,
            RATE_CONTROL_CBR,
        );
        partial.packed_headers = PACKED_SEQUENCE;
        let probed = choose_hevc_probe(&[partial], None, None);
        let choice = probed.encode_444.unwrap();
        assert_eq!(choice.profile, HevcProfile::Main444);
        assert!(!choice.packs_parameter_sets());
    }

    #[test]
    fn av1_probe_prefers_low_power_cbr_and_clamps_max_ref_frames() {
        let caps = [
            Av1Capability {
                profile: Av1Profile::Profile0,
                entrypoint: Entrypoint::Encode,
                rt_formats: RT_FORMAT_YUV420,
                rate_controls: RATE_CONTROL_CBR,
                packed_headers: PACKED_SEQUENCE,
                max_ref_frames: 8 | (2 << 16),
            },
            Av1Capability {
                profile: Av1Profile::Profile0,
                entrypoint: Entrypoint::EncodeLowPower,
                rt_formats: RT_FORMAT_YUV420,
                rate_controls: RATE_CONTROL_CBR,
                packed_headers: PACKED_SEQUENCE | PACKED_PICTURE,
                max_ref_frames: 3 | (1 << 16),
            },
            Av1Capability {
                profile: Av1Profile::Profile0,
                entrypoint: Entrypoint::Decode,
                rt_formats: RT_FORMAT_YUV420,
                rate_controls: 0,
                packed_headers: 0,
                max_ref_frames: 0,
            },
        ];
        let probed = choose_av1_probe(&caps, None, Some(DRIVER.into()));
        assert!(probed.any_supported());
        let enc = probed.encode.unwrap();
        assert!(enc.low_power);
        assert!(enc.packs_sequence_header());
        assert!(enc.packs_frame_header());
        assert_eq!(enc.packed_headers, PACKED_SEQUENCE | PACKED_PICTURE);
        assert_eq!(enc.max_ref_frames, 3);
        assert_eq!(
            probed.decode,
            Some(Av1DecodeChoice {
                profile: Av1Profile::Profile0,
            })
        );

        // Unreported max_ref_frames defaults to 2; large L0 values clamp to 4.
        assert_eq!(resolve_max_ref_frames(0), DEFAULT_MAX_REF_FRAMES);
        assert_eq!(resolve_max_ref_frames(16), MAX_ENC_REF_FRAMES);
        assert_eq!(resolve_max_ref_frames(1 | (4 << 16)), 1);
    }
}
