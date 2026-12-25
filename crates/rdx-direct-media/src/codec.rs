//! The video codecs of a Direct session (docs/direct.md §3.3, §3.4, §5.10): the viewer offers its presenter
//! codecs with its preference, and the host chooses what it encodes.

/// A codec by its wire id: the offer's codec bits are bit (id − 1), and the answer and every frame prefix carry
/// the id. H.264, HEVC and HEVC Main 4:4:4 travel as Annex-B access units with their parameter sets before every
/// key frame; AV1 as one temporal unit of OBUs in the low-overhead format, its sequence header OBU first on every
/// key frame. Wire id 4 (bit 3) is reserved (retired PyroWave) and rejected as unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
    /// HEVC Range Extensions Main 4:4:4 (wire id 5, bit 4 = `0x0010`).
    Hevc444 = 5,
}

impl VideoCodec {
    pub const ALL: [Self; 4] = [Self::H264, Self::Hevc, Self::Av1, Self::Hevc444];

    /// Best first: the order the host chooses in when the viewer leaves it the choice.
    /// `Hevc444` is intentionally omitted here and selected only via `CodecPreference::Prefer(VideoCodec::Hevc444)`.
    pub const BEST_FIRST: [Self; 3] = [Self::Av1, Self::Hevc, Self::H264];

    /// Best first for lossy / constrained / non-LAN links where Reference Picture Invalidation (RPI)
    /// prevents IDR storms: prefers HEVC before AV1 because hardware AV1 encoders (NVENC) lack RPI.
    pub const BEST_FIRST_RPI: [Self; 3] = [Self::Hevc, Self::Av1, Self::H264];

    /// Whether hardware encoders generally support Reference Picture Invalidation (LTR/RPI) in this codec.
    pub const fn supports_rpi(self) -> bool {
        matches!(self, Self::H264 | Self::Hevc | Self::Hevc444)
    }

    pub const fn id(self) -> u8 {
        self as u8
    }

    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            // 4 is reserved (retired PyroWave) and rejected as unknown.
            5 => Some(Self::Hevc444),
            _ => None,
        }
    }

    /// The word logs, journals and the latency line use.
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
            Self::Hevc444 => "hevc444",
        }
    }

    /// The most a session in this codec gives its encoder, in bits a second: the hardware encoders take 200 Mbps.
    /// A host holds every rate it sets to it.
    pub const fn encoder_max_bps(self) -> u32 {
        crate::consts::BITRATE_CEILING_MAX_ENCODER
    }

    const fn bit(self) -> u16 {
        1 << (self as u16 - 1)
    }
}

/// A set of codecs, as the offer's `codecs` field holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodecSet(u16);

impl CodecSet {
    /// H.264 alone: what every viewer decodes and every host encodes.
    pub const H264_ONLY: Self = Self(VideoCodec::H264.bit());
    const KNOWN: u16 = VideoCodec::H264.bit()
        | VideoCodec::Hevc.bit()
        | VideoCodec::Av1.bit()
        | VideoCodec::Hevc444.bit();

    pub const fn empty() -> Self {
        Self(0)
    }

    pub fn of(codecs: &[VideoCodec]) -> Self {
        codecs
            .iter()
            .fold(Self::empty(), |set, codec| set.with(*codec))
    }

    #[must_use]
    pub const fn with(self, codec: VideoCodec) -> Self {
        Self(self.0 | codec.bit())
    }

    #[must_use]
    pub const fn without(self, codec: VideoCodec) -> Self {
        Self(self.0 & !codec.bit())
    }

    pub const fn contains(self, codec: VideoCodec) -> bool {
        self.0 & codec.bit() != 0
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    /// None when a bit names no codec.
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::KNOWN != 0 {
            None
        } else {
            Some(Self(bits))
        }
    }

    const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// The viewer's codec setting, sent in its offer: Automatic, or one codec it asks the host for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CodecPreference {
    #[default]
    Automatic,
    Prefer(VideoCodec),
}

impl CodecPreference {
    /// The offer's preference byte: 0 for Automatic, else the codec's id.
    pub const fn id(self) -> u8 {
        match self {
            Self::Automatic => 0,
            Self::Prefer(codec) => codec.id(),
        }
    }

    /// None for a byte that names no codec.
    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::Automatic),
            _ => match VideoCodec::from_id(id) {
                Some(codec) => Some(Self::Prefer(codec)),
                None => None,
            },
        }
    }
}

/// The codec a host answers with: one the viewer offered and the host encodes, the preferred one when it is such a
/// codec, else the best of them (AV1, then HEVC, then H.264). A preference that cannot be honoured falls back the
/// same way, and the answer says what was chosen. None when the two sets share no codec.
pub fn choose_codec(
    offered: CodecSet,
    encodable: CodecSet,
    preference: CodecPreference,
) -> Option<VideoCodec> {
    choose_codec_for_link(offered, encodable, preference, false)
}

/// Loss/RPI-aware variant of [`choose_codec`]: when `prefer_rpi` is true (lossy, constrained, or
/// non-LAN links) and no explicit codec is requested (`CodecPreference::Automatic`, or an unencodable
/// preference falls back), prefers HEVC over AV1 so hardware RPI/LTR recovers frame loss without
/// full IDR cascades. An explicit `CodecPreference::Prefer(Av1)` is still honoured when both ends
/// support it.
pub fn choose_codec_for_link(
    offered: CodecSet,
    encodable: CodecSet,
    preference: CodecPreference,
    prefer_rpi: bool,
) -> Option<VideoCodec> {
    let common = offered.intersection(encodable);
    if let CodecPreference::Prefer(codec) = preference {
        if common.contains(codec) {
            return Some(codec);
        }
    }
    let order = if prefer_rpi {
        VideoCodec::BEST_FIRST_RPI
    } else {
        VideoCodec::BEST_FIRST
    };
    order.into_iter().find(|codec| common.contains(*codec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use CodecPreference::{Automatic, Prefer};
    use VideoCodec::{Av1, Hevc, Hevc444, H264};

    /// The choice matrix of the owner's decision (2026-10-19): HEVC by default, AV1 when both ends have it in
    /// hardware, H.264 only as the fallback; a forced codec the host cannot encode falls back to the best it can.
    /// HEVC 4:4:4 is chosen only when explicitly preferred and both ends support it.
    #[test]
    fn the_host_chooses_the_preferred_codec_else_the_best_both_ends_have() {
        let all = CodecSet::of(&[H264, Hevc, Av1]);
        let all_with_444 = CodecSet::of(&[H264, Hevc, Av1, Hevc444]);
        let mac_host = CodecSet::of(&[H264, Hevc]);
        let mac_444_host = CodecSet::of(&[H264, Hevc, Hevc444]);
        let h264_host = CodecSet::H264_ONLY;
        let mac_viewer = CodecSet::of(&[H264, Hevc, Av1]);
        let mac_444_viewer = CodecSet::of(&[H264, Hevc, Hevc444]);
        let no_extensions_viewer = CodecSet::H264_ONLY;
        let no_av1_viewer = CodecSet::of(&[H264, Hevc]);
        let cases = [
            // (viewer decodes, host encodes, preference, chosen)
            (all, all, Automatic, Some(Av1)),
            (all_with_444, all_with_444, Automatic, Some(Av1)),
            (mac_444_viewer, mac_444_host, Automatic, Some(Hevc)),
            (mac_444_viewer, mac_444_host, Prefer(Hevc444), Some(Hevc444)),
            (mac_444_viewer, mac_host, Prefer(Hevc444), Some(Hevc)),
            (mac_444_viewer, h264_host, Prefer(Hevc444), Some(H264)),
            (mac_viewer, mac_host, Automatic, Some(Hevc)),
            (mac_viewer, all, Automatic, Some(Av1)),
            (no_av1_viewer, all, Automatic, Some(Hevc)),
            (no_extensions_viewer, all, Automatic, Some(H264)),
            (mac_viewer, h264_host, Automatic, Some(H264)),
            (mac_viewer, mac_host, Prefer(H264), Some(H264)),
            (mac_viewer, all, Prefer(Hevc), Some(Hevc)),
            (mac_viewer, mac_host, Prefer(Av1), Some(Hevc)),
            (no_extensions_viewer, mac_host, Prefer(Hevc), Some(H264)),
            (no_av1_viewer, all, Prefer(Av1), Some(Hevc)),
            (CodecSet::of(&[Hevc]), h264_host, Automatic, None),
            (CodecSet::empty(), all, Prefer(H264), None),
        ];
        for (offered, encodable, preference, chosen) in cases {
            assert_eq!(
                choose_codec(offered, encodable, preference),
                chosen,
                "{offered:?} {encodable:?} {preference:?}"
            );
        }
    }

    #[test]
    fn ids_and_bits_are_the_wire_numbers() {
        for (codec, id, bits, name) in [
            (H264, 1, 0x0001, "h264"),
            (Hevc, 2, 0x0002, "hevc"),
            (Av1, 3, 0x0004, "av1"),
            (Hevc444, 5, 0x0010, "hevc444"),
        ] {
            assert_eq!(codec.id(), id);
            assert_eq!(codec.name(), name);
            assert_eq!(VideoCodec::from_id(id), Some(codec));
            assert_eq!(CodecSet::of(&[codec]).bits(), bits);
            assert_eq!(CodecPreference::from_id(id), Some(Prefer(codec)));
            assert_eq!(Prefer(codec).id(), id);
        }
        // Wire id 4 (retired PyroWave) stays reserved and rejected as unknown.
        assert_eq!(VideoCodec::from_id(0), None);
        assert_eq!(VideoCodec::from_id(4), None);
        assert_eq!(VideoCodec::from_id(6), None);
        assert_eq!(CodecPreference::from_id(0), Some(Automatic));
        assert_eq!(CodecPreference::from_id(4), None);
        assert_eq!(CodecPreference::from_id(6), None);
        assert_eq!(
            CodecSet::from_bits(0x0007),
            Some(CodecSet::of(&[H264, Hevc, Av1]))
        );
        assert_eq!(
            CodecSet::from_bits(0x0017),
            Some(CodecSet::of(&[H264, Hevc, Av1, Hevc444]))
        );
        assert_eq!(
            CodecSet::from_bits(0x0008),
            None,
            "reserved bit 3 (wire id 4)"
        );
        assert_eq!(CodecSet::from_bits(0x000f), None, "includes reserved bit 3");
        assert_eq!(
            CodecSet::from_bits(0x001f),
            None,
            "includes reserved bit 3 with bit 4"
        );
        assert_eq!(CodecSet::from_bits(0x0020), None, "unknown bit 5");
    }

    #[test]
    fn lossy_link_prefers_hevc_with_rpi_over_av1_unless_av1_is_explicitly_preferred() {
        let all = CodecSet::of(&[H264, Hevc, Av1]);
        let av1_h264 = CodecSet::of(&[H264, Av1]);
        assert_eq!(choose_codec_for_link(all, all, Automatic, false), Some(Av1));
        assert_eq!(choose_codec_for_link(all, all, Automatic, true), Some(Hevc));
        assert_eq!(
            choose_codec_for_link(all, all, Prefer(Av1), true),
            Some(Av1),
            "explicit Av1 preference is still honoured"
        );
        assert_eq!(
            choose_codec_for_link(av1_h264, av1_h264, Automatic, true),
            Some(Av1),
            "falls back to Av1 when HEVC is unavailable"
        );
        assert!(Hevc.supports_rpi());
        assert!(H264.supports_rpi());
        assert!(!Av1.supports_rpi());
    }
}
