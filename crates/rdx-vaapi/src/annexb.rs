//! Annex-B access units: NAL units behind start codes (ITU-T H.264 Annex B).
//!
//! Direct media needs SPS and PPS in front of every IDR picture, because a viewer decodes each
//! key frame on its own (docs/direct.md §8.1, §8.6). The encoder packs its own parameter sets
//! where the driver takes them; [`ParameterSets`] keeps that true whatever the driver did.

/// NAL unit types this crate reads (Table 7-1).
pub(crate) const NAL_SLICE: u8 = 1;
pub(crate) const NAL_IDR: u8 = 5;
pub(crate) const NAL_SPS: u8 = 7;
pub(crate) const NAL_PPS: u8 = 8;
pub(crate) const NAL_AUD: u8 = 9;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// The NAL units of an Annex-B byte string, without their start codes, still escaped.
pub(crate) fn units(bytes: &[u8]) -> Vec<&[u8]> {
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
            // A four-byte start code, or trailing zero bytes, leave zeros after a unit.
            let mut unit = &bytes[start..end];
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            unit
        })
        .filter(|unit| !unit.is_empty())
        .collect()
}

/// nal_unit_type of a unit that starts with its header byte.
pub(crate) fn unit_type(unit: &[u8]) -> u8 {
    unit.first().map_or(0, |header| header & 0x1f)
}

/// An access unit that cannot be sent: it holds no NAL unit, or an IDR picture for which no
/// SPS or PPS is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MalformedAccessUnit;

/// The newest SPS and PPS an encoder put out, so that an IDR picture without them can carry
/// them still.
#[derive(Default)]
pub(crate) struct ParameterSets {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParameterSets {
    /// `access_unit` with SPS and PPS before its IDR slice when it has one: the unit's own when
    /// it carries them (they are kept for later), else the newest seen. Other access units are
    /// returned as they are.
    pub(crate) fn complete(
        &mut self,
        access_unit: Vec<u8>,
    ) -> Result<Vec<u8>, MalformedAccessUnit> {
        let units = units(&access_unit);
        if units.is_empty() {
            return Err(MalformedAccessUnit);
        }
        let (mut has_sps, mut has_pps, mut has_idr) = (false, false, false);
        for unit in &units {
            match unit_type(unit) {
                NAL_SPS => {
                    has_sps = true;
                    self.sps = Some(unit.to_vec());
                }
                NAL_PPS => {
                    has_pps = true;
                    self.pps = Some(unit.to_vec());
                }
                NAL_IDR => has_idr = true,
                _ => {}
            }
        }
        if !has_idr || (has_sps && has_pps) {
            return Ok(access_unit);
        }
        let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
            return Err(MalformedAccessUnit);
        };
        let mut completed = Vec::with_capacity(access_unit.len() + sps.len() + pps.len() + 8);
        let mut parameters_added = false;
        for unit in units {
            if !parameters_added && unit_type(unit) != NAL_AUD {
                for set in [sps, pps] {
                    completed.extend_from_slice(&START_CODE);
                    completed.extend_from_slice(set);
                }
                parameters_added = true;
            }
            let kind = unit_type(unit);
            if kind == NAL_SPS || kind == NAL_PPS {
                continue;
            }
            completed.extend_from_slice(&START_CODE);
            completed.extend_from_slice(unit);
        }
        Ok(completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0xb0];
    const IDR: &[u8] = &[0x65, 0x88, 0x84];
    const P: &[u8] = &[0x41, 0x9a, 0x02];
    const AUD: &[u8] = &[0x09, 0xf0];

    fn annex_b(units: &[&[u8]]) -> Vec<u8> {
        units
            .iter()
            .flat_map(|unit| START_CODE.iter().chain(unit.iter()))
            .copied()
            .collect()
    }

    #[test]
    fn units_split_on_three_and_four_byte_start_codes() {
        let mut bytes = vec![0, 0, 1];
        bytes.extend_from_slice(SPS);
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(PPS);
        // Trailing zero bytes belong to no unit (B.2).
        bytes.extend_from_slice(&[0, 0, 1]);
        bytes.extend_from_slice(IDR);
        bytes.extend_from_slice(&[0, 0]);
        assert_eq!(units(&bytes), [SPS, PPS, IDR]);
        assert_eq!(unit_type(IDR), NAL_IDR);
        assert!(units(&[0, 0, 1]).is_empty());
    }

    #[test]
    fn an_idr_without_parameter_sets_gets_the_newest_ones() {
        let mut sets = ParameterSets::default();
        let first = annex_b(&[SPS, PPS, IDR]);
        assert_eq!(sets.complete(first.clone()), Ok(first));

        let p = annex_b(&[P]);
        assert_eq!(sets.complete(p.clone()), Ok(p), "a P frame is left alone");

        assert_eq!(
            sets.complete(annex_b(&[IDR])),
            Ok(annex_b(&[SPS, PPS, IDR]))
        );
        // After an access unit delimiter, which must stay first (7.4.1.2.3).
        assert_eq!(
            sets.complete(annex_b(&[AUD, IDR])),
            Ok(annex_b(&[AUD, SPS, PPS, IDR]))
        );
    }

    #[test]
    fn parameter_sets_a_driver_changes_replace_the_kept_ones() {
        let mut sets = ParameterSets::default();
        let newer_sps: &[u8] = &[0x67, 0x64, 0x00, 0x28];
        sets.complete(annex_b(&[SPS, PPS, IDR])).unwrap();
        sets.complete(annex_b(&[newer_sps, PPS, IDR])).unwrap();
        assert_eq!(
            sets.complete(annex_b(&[IDR])),
            Ok(annex_b(&[newer_sps, PPS, IDR]))
        );
    }

    #[test]
    fn an_idr_with_no_known_parameter_sets_or_an_empty_unit_is_malformed() {
        let mut sets = ParameterSets::default();
        assert_eq!(sets.complete(annex_b(&[IDR])), Err(MalformedAccessUnit));
        assert_eq!(
            sets.complete(annex_b(&[SPS, IDR])),
            Err(MalformedAccessUnit)
        );
        assert_eq!(sets.complete(Vec::new()), Err(MalformedAccessUnit));
    }
}
