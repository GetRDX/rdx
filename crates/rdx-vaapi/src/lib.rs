//! H.264 encode and decode on Linux through VA-API (docs/linux-vaapi.md).
//!
//! libva is never linked: `libva.so.2` and `libva-drm.so.2` are opened at run time, so a program
//! that holds this crate starts on any machine and says why VA-API cannot be used where it
//! cannot ([`Unavailable`]). RDX carries no codec here: the GPU's driver encodes and decodes,
//! and this crate writes and reads only the H.264 headers VA-API leaves to its caller.
//!
//! - [`Encoder`] (Linux): BGRA frames in, Annex-B access units out, with SPS and PPS before
//!   every IDR picture, no B-frames, IDR pictures on request, and bit rate, frame rate and QP
//!   cap changes from the next frame (docs/direct.md §8, §13.3). It is synchronous: one frame
//!   in, its access unit out. Admission, pending frames, refreshes and the frame-rate cap belong
//!   to the host integration that drives it, as on macOS and Windows.
//! - [`Decoder`] (Linux): Annex-B access units in, NV12 pictures out, read back to the CPU.
//!   Also synchronous; a frame sink runs it on a thread of its own.
//! - [`probe`]: what this machine's driver offers, or why there is none.
//!
//! What builds and is tested on every OS: NAL units, SPS, PPS and slice headers, BGRA to NV12,
//! the encoder's frame and rate policy, the decoder's reference bookkeeping and the probe's
//! choice. Only the libva calls are Linux code.

// The Linux encoder and decoder are these modules' callers; elsewhere only their tests are.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod annexb;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod av1;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod bits;
mod error;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod h264;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod hevc;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod nv12;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod plan;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod probe;
#[cfg(target_os = "linux")]
mod va;

pub use error::{Error, StreamError, Unavailable};
pub use h264::Profile;
pub use nv12::{
    bgra_to_i420, bgra_to_i420_into, BgraFrame, Colour, I420Picture, Matrix, Nv12Picture,
};
pub use plan::{EncodedFrame, EncoderSettings};
pub use probe::{
    Av1Capability, Av1DecodeChoice, Av1EncodeChoice, Av1Probe, Av1Profile, Codec, DecodeChoice,
    EncodeChoice, HevcCapability, HevcDecodeChoice, HevcEncodeChoice, HevcProbe, HevcProfile,
    Probe,
};
#[cfg(target_os = "linux")]
pub use va::{
    decoder::{DecodedPicture, Decoder, DmabufLease, DmabufPicture, DmabufPlane},
    encoder::Encoder,
    vpp::DmabufInput,
};

/// The colour description (VUI) of the last SPS in an Annex-B access unit, for a decoder that
/// does not report its stream's: untagged where this crate cannot read that SPS (one of a
/// profile it does not decode, or a damaged one), and None where the unit holds no SPS, as one
/// without parameter sets.
pub fn sps_colour(access_unit: &[u8]) -> Option<Colour> {
    let last = annexb::units(access_unit)
        .into_iter()
        .rfind(|unit| annexb::unit_type(unit) == annexb::NAL_SPS)?;
    Some(h264::sps::Sps::parse(last).map_or(Colour::UNTAGGED, |sps| sps.colour))
}

/// What VA-API offers on this machine: the first render node whose driver encodes H.264, and
/// what it decodes, or why neither is possible. It opens the GPU, so it takes a moment; call it
/// once, not per frame.
pub fn probe() -> Probe {
    #[cfg(target_os = "linux")]
    {
        va::probe()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Probe {
            device: None,
            driver: None,
            encode: Err(Unavailable::NotLinux),
            decode: Err(Unavailable::NotLinux),
        }
    }
}

/// What VA-API offers for HEVC (Main, Main10, Main 4:4:4, SCC Main 4:4:4) on this machine.
pub fn probe_hevc() -> HevcProbe {
    #[cfg(target_os = "linux")]
    {
        va::probe_hevc()
    }
    #[cfg(not(target_os = "linux"))]
    {
        HevcProbe {
            device: None,
            driver: None,
            encode_main: None,
            encode_main10: None,
            encode_444: None,
            decode_main: None,
            decode_main10: None,
            decode_444: None,
        }
    }
}

/// What VA-API offers for AV1 (Main Profile 0) on this machine.
pub fn probe_av1() -> Av1Probe {
    #[cfg(target_os = "linux")]
    {
        va::probe_av1()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Av1Probe::default()
    }
}
