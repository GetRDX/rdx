//! H.264 and HEVC Annex-B access units from the Media Foundation encoder (docs/direct.md §8.6).
//!
//! Direct media requires the parameter sets in front of every key frame, because the viewer
//! decodes each key frame on its own: SPS and PPS before an H.264 IDR, VPS, SPS and PPS before an
//! HEVC IRAP picture. Hardware encoders usually repeat them in band; when one does not, the
//! parameter sets come from the output type's sequence header instead.

use std::borrow::Cow;

/// The codec of an access unit. H.264 and HEVC are Annex-B, and the NAL unit header is what
/// differs: one byte with the type in its low five bits for H.264, two bytes with the type in bits
/// 1-6 of the first for HEVC (H.265 7.3.1.2). AV1 is a temporal unit of OBUs, which `crate::obu`
/// reads. The Annex-B functions here take H.264 and HEVC only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    fn unit_type(self, unit: &[u8]) -> u8 {
        match self {
            Codec::H264 => unit[0] & 0x1f,
            Codec::Hevc => (unit[0] >> 1) & 0x3f,
            // No NAL units: no type is a key slice or a parameter set below.
            Codec::Av1 => u8::MAX,
        }
    }

    /// An H.264 IDR slice (type 5), or an HEVC IRAP picture's slice (types 16-21).
    fn is_key_type(self, kind: u8) -> bool {
        match self {
            Codec::H264 => kind == 5,
            Codec::Hevc => (16..=21).contains(&kind),
            Codec::Av1 => false,
        }
    }

    /// An access unit delimiter (AUD): H.264 type 9 (§7.4.1.2.3), HEVC type 35 (§7.4.2.4.4).
    fn is_aud_type(self, kind: u8) -> bool {
        match self {
            Codec::H264 => kind == 9,
            Codec::Hevc => kind == 35,
            Codec::Av1 => false,
        }
    }

    /// The parameter sets a key frame needs before it, in the order they are sent.
    fn parameter_sets(self) -> &'static [u8] {
        match self {
            Codec::H264 => &[7, 8],
            Codec::Hevc => &[32, 33, 34],
            Codec::Av1 => &[],
        }
    }
}

/// An access unit that cannot be sent: empty, without a start code, or a key frame for which
/// no parameter sets are known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MalformedAccessUnit;

/// The NAL units of an Annex-B byte string, without their start codes.
pub fn units(bytes: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        if bytes[index] == 0 && bytes[index + 1] == 0 && bytes[index + 2] == 1 {
            starts.push(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(position, &start)| {
            let end = starts
                .get(position + 1)
                .map_or(bytes.len(), |&next| next - 3);
            // A four-byte start code leaves one zero byte at the end of the previous unit.
            let mut unit = &bytes[start..end];
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            unit
        })
        .filter(|unit| !unit.is_empty())
        .collect()
}

/// Whether the access unit holds a key frame's slice: an H.264 IDR or an HEVC IRAP picture.
pub fn is_key(codec: Codec, bytes: &[u8]) -> bool {
    units(bytes)
        .iter()
        .any(|unit| codec.is_key_type(codec.unit_type(unit)))
}

fn is_parameter_set(codec: Codec, unit: &[u8]) -> bool {
    codec.parameter_sets().contains(&codec.unit_type(unit))
}

/// Whether every parameter set the codec needs comes before the first key slice.
fn has_parameter_sets_before_key(codec: Codec, units: &[&[u8]]) -> bool {
    let mut seen = Vec::new();
    for unit in units {
        let kind = codec.unit_type(unit);
        if codec.is_key_type(kind) {
            return codec.parameter_sets().iter().all(|set| seen.contains(set));
        }
        seen.push(kind);
    }
    true
}

/// The access unit with its codec's parameter sets in front of its key frame, taken from
/// `sequence_header` (the encoder's Annex-B `MF_MT_MPEG_SEQUENCE_HEADER`) when the unit lacks
/// them in band.
pub fn with_parameter_sets<'a>(
    codec: Codec,
    access_unit: &'a [u8],
    sequence_header: &[u8],
) -> Result<Cow<'a, [u8]>, MalformedAccessUnit> {
    let found = units(access_unit);
    if found.is_empty() {
        return Err(MalformedAccessUnit);
    }
    if has_parameter_sets_before_key(codec, &found) {
        return Ok(Cow::Borrowed(access_unit));
    }
    let header = units(sequence_header);
    let has_all = codec
        .parameter_sets()
        .iter()
        .all(|&kind| header.iter().any(|unit| codec.unit_type(unit) == kind));
    if !has_all {
        return Err(MalformedAccessUnit);
    }
    // Per H.264 §7.4.1.2.3 and HEVC §7.4.2.4.4, any leading AUD NAL unit must stay first in
    // the access unit, with parameter sets inserted immediately after it.
    let leading_auds = found
        .iter()
        .take_while(|unit| codec.is_aud_type(codec.unit_type(unit)))
        .count();
    let mut joined = Vec::with_capacity(sequence_header.len() + access_unit.len() + 16);
    for unit in found[..leading_auds]
        .iter()
        .chain(header.iter().filter(|unit| is_parameter_set(codec, unit)))
        .chain(
            found[leading_auds..]
                .iter()
                .filter(|unit| !is_parameter_set(codec, unit)),
        )
    {
        joined.extend_from_slice(&[0, 0, 0, 1]);
        joined.extend_from_slice(unit);
    }
    Ok(Cow::Owned(joined))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
    const P: &[u8] = &[0x41, 0x9a, 0x00, 0x00, 0x10];
    const AUD: &[u8] = &[0x09, 0x10];

    fn annexb(units: &[&[u8]]) -> Vec<u8> {
        units
            .iter()
            .enumerate()
            .flat_map(|(index, unit)| {
                let start: &[u8] = if index % 2 == 0 {
                    &[0, 0, 0, 1]
                } else {
                    &[0, 0, 1]
                };
                start.iter().chain(unit.iter()).copied()
            })
            .collect()
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let bytes = annexb(&[SPS, PPS, IDR]);
        assert_eq!(units(&bytes), vec![SPS, PPS, IDR]);
        assert!(is_key(Codec::H264, &bytes));
        assert!(!is_key(Codec::H264, &annexb(&[P])));
    }

    #[test]
    fn keeps_zero_bytes_inside_a_unit() {
        let bytes = annexb(&[P, IDR]);
        assert_eq!(units(&bytes), vec![P, IDR]);
    }

    #[test]
    fn in_band_parameter_sets_are_kept_as_they_are() {
        let bytes = annexb(&[AUD, SPS, PPS, IDR]);
        let result = with_parameter_sets(Codec::H264, &bytes, &[]).unwrap();
        assert!(matches!(result, Cow::Borrowed(_)));
        let p_frame = annexb(&[AUD, P]);
        assert!(matches!(
            with_parameter_sets(Codec::H264, &p_frame, &[]).unwrap(),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn missing_parameter_sets_come_from_the_sequence_header() {
        let header = annexb(&[SPS, PPS]);
        let bytes = annexb(&[AUD, IDR]);
        let result = with_parameter_sets(Codec::H264, &bytes, &header).unwrap();
        assert_eq!(units(&result), vec![AUD, SPS, PPS, IDR]);
        assert_eq!(&result[..4], &[0, 0, 0, 1]);
        // Without a leading AUD, parameter sets come first.
        let bare = annexb(&[IDR]);
        let result = with_parameter_sets(Codec::H264, &bare, &header).unwrap();
        assert_eq!(units(&result), vec![SPS, PPS, IDR]);
    }

    #[test]
    fn an_idr_with_only_a_late_sps_gets_the_header_sets_first() {
        let header = annexb(&[SPS, PPS]);
        let bytes = annexb(&[IDR, SPS, PPS]);
        let result = with_parameter_sets(Codec::H264, &bytes, &header).unwrap();
        assert_eq!(units(&result), vec![SPS, PPS, IDR]);
    }

    #[test]
    fn refuses_units_it_cannot_make_decodable() {
        assert_eq!(
            with_parameter_sets(Codec::H264, &[], &[]),
            Err(MalformedAccessUnit)
        );
        assert_eq!(
            with_parameter_sets(Codec::H264, &[1, 2, 3, 4], &[]),
            Err(MalformedAccessUnit)
        );
        let idr = annexb(&[IDR]);
        assert_eq!(
            with_parameter_sets(Codec::H264, &idr, &[]),
            Err(MalformedAccessUnit)
        );
        assert_eq!(
            with_parameter_sets(Codec::H264, &idr, &annexb(&[SPS])),
            Err(MalformedAccessUnit)
        );
    }

    // HEVC NAL units with their two-byte headers (H.265 7.3.1.2: the type in bits 1-6 of the first
    // byte, nuh_temporal_id_plus1 1 in the second).
    const VPS: &[u8] = &[0x40, 0x01, 0x0c, 0x01];
    const HEVC_SPS: &[u8] = &[0x42, 0x01, 0x01, 0x01];
    const HEVC_PPS: &[u8] = &[0x44, 0x01, 0xc1, 0x72];
    const IDR_W_RADL: &[u8] = &[0x26, 0x01, 0xaf, 0x09];
    const CRA: &[u8] = &[0x2a, 0x01, 0xaf, 0x09];
    const TRAIL_R: &[u8] = &[0x02, 0x01, 0xd0, 0x09];
    const HEVC_AUD: &[u8] = &[0x46, 0x01, 0x50];

    #[test]
    fn hevc_key_frames_are_irap_pictures_by_their_own_header() {
        assert!(is_key(
            Codec::Hevc,
            &annexb(&[VPS, HEVC_SPS, HEVC_PPS, IDR_W_RADL])
        ));
        assert!(is_key(Codec::Hevc, &annexb(&[CRA])));
        assert!(!is_key(Codec::Hevc, &annexb(&[HEVC_AUD, TRAIL_R])));
        // Read as H.264, an HEVC IDR's first byte is an SEI (type 6), and an H.264 IDR's is HEVC type 50.
        assert!(!is_key(Codec::H264, &annexb(&[IDR_W_RADL])));
        assert!(!is_key(Codec::Hevc, &annexb(&[IDR])));
    }

    #[test]
    fn an_hevc_key_frame_with_its_sets_in_band_is_kept_as_it_is() {
        let bytes = annexb(&[HEVC_AUD, VPS, HEVC_SPS, HEVC_PPS, IDR_W_RADL]);
        let result = with_parameter_sets(Codec::Hevc, &bytes, &[]).unwrap();
        assert!(matches!(result, Cow::Borrowed(_)));
        let trailing = annexb(&[HEVC_AUD, TRAIL_R]);
        assert!(matches!(
            with_parameter_sets(Codec::Hevc, &trailing, &[]).unwrap(),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn an_hevc_key_frame_without_its_sets_gets_vps_sps_and_pps_from_the_header() {
        let header = annexb(&[VPS, HEVC_SPS, HEVC_PPS]);
        let bytes = annexb(&[HEVC_AUD, IDR_W_RADL]);
        let result = with_parameter_sets(Codec::Hevc, &bytes, &header).unwrap();
        assert_eq!(
            units(&result),
            vec![HEVC_AUD, VPS, HEVC_SPS, HEVC_PPS, IDR_W_RADL]
        );
        // Leading AUD stays first even when incomplete in-band sets are replaced.
        let partial_with_aud = annexb(&[HEVC_AUD, HEVC_SPS, HEVC_PPS, CRA]);
        let result = with_parameter_sets(Codec::Hevc, &partial_with_aud, &header).unwrap();
        assert_eq!(units(&result), vec![HEVC_AUD, VPS, HEVC_SPS, HEVC_PPS, CRA]);
        // An SPS and PPS in band without the VPS are not enough: the header's three replace them.
        let late = annexb(&[HEVC_SPS, HEVC_PPS, CRA]);
        let result = with_parameter_sets(Codec::Hevc, &late, &header).unwrap();
        assert_eq!(units(&result), vec![VPS, HEVC_SPS, HEVC_PPS, CRA]);
    }

    #[test]
    fn an_hevc_key_frame_is_refused_when_the_header_lacks_a_set() {
        let idr = annexb(&[IDR_W_RADL]);
        assert_eq!(
            with_parameter_sets(Codec::Hevc, &idr, &annexb(&[HEVC_SPS, HEVC_PPS])),
            Err(MalformedAccessUnit)
        );
        assert_eq!(
            with_parameter_sets(Codec::Hevc, &idr, &[]),
            Err(MalformedAccessUnit)
        );
    }
}
