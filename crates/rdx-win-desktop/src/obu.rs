//! AV1 temporal units from the Media Foundation encoder, as Direct media sends them (docs/direct.md §3.4, §8.6).
//!
//! The wire carries one temporal unit of OBUs in the low-overhead format (AV1 §5.2: every OBU with its size field), its
//! sequence header OBU first on every key frame, because the viewer opens its decoder from that key frame alone. An
//! encoder may write temporal delimiters and padding, leave the size field off its last OBU, or keep the sequence
//! header out of band in its output type's `MF_MT_MPEG_SEQUENCE_HEADER` (raw OBUs, or an `av1C` record whose
//! `configOBUs` hold it); [`to_wire`] turns any of those into the wire's form, and refuses what it cannot.

use std::borrow::Cow;

/// An OBU type (AV1 §6.2.2).
const SEQUENCE_HEADER: u8 = 1;
const TEMPORAL_DELIMITER: u8 = 2;
const FRAME_HEADER: u8 = 3;
const FRAME: u8 = 6;
const PADDING: u8 = 15;

/// A temporal unit that cannot be sent: no OBUs, a malformed one, no frame, or a key frame for which no sequence
/// header is known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MalformedTemporalUnit;

/// One OBU: its type, its header bytes (the header and the extension byte when there is one, without the size field),
/// and its payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Obu<'a> {
    kind: u8,
    header: &'a [u8],
    payload: &'a [u8],
    /// Whether the OBU came with its size field.
    sized: bool,
}

impl Obu<'_> {
    /// The OBU with its size field, as the low-overhead format carries it.
    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.header[0] | 0x02);
        out.extend_from_slice(&self.header[1..]);
        let mut size = self.payload.len();
        loop {
            let byte = (size & 0x7f) as u8;
            size >>= 7;
            if size == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
        out.extend_from_slice(self.payload);
    }
}

/// leb128() (AV1 §4.10.5): at most eight bytes; the value and the bytes it took.
fn leb128(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value: u64 = 0;
    for (index, &byte) in bytes.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((usize::try_from(value).ok()?, index + 1));
        }
    }
    None
}

/// The OBUs of `bytes`. Only the last may lack its size field, and then runs to the end.
fn obus(bytes: &[u8]) -> Option<Vec<Obu<'_>>> {
    let mut found = Vec::new();
    let mut rest = bytes;
    while let Some(&first) = rest.first() {
        if first & 0x80 != 0 {
            return None; // obu_forbidden_bit
        }
        let header_len = if first & 0x04 != 0 { 2 } else { 1 };
        let header = rest.get(..header_len)?;
        let sized = first & 0x02 != 0;
        let (payload, next) = if sized {
            let (size, used) = leb128(&rest[header_len..])?;
            let start = header_len + used;
            let end = start.checked_add(size)?;
            (rest.get(start..end)?, &rest[end..])
        } else {
            (&rest[header_len..], &rest[rest.len()..])
        };
        found.push(Obu {
            kind: (first >> 3) & 0x0f,
            header,
            payload,
            sized,
        });
        rest = next;
    }
    (!found.is_empty()).then_some(found)
}

/// Whether a sequence header's payload sets reduced_still_picture_header (its fifth bit, AV1 §5.5.1), under which
/// every frame is a shown key frame.
fn is_reduced_still_picture(sequence_header: &[u8]) -> bool {
    sequence_header.first().is_some_and(|byte| byte & 0x08 != 0)
}

/// Whether a frame header's payload starts a shown KEY_FRAME (AV1 §5.9.2): show_existing_frame 0, frame_type 0,
/// show_frame 1.
fn is_shown_key_frame(frame_header: &[u8]) -> bool {
    frame_header.first().is_some_and(|byte| byte & 0xf0 == 0x10)
}

/// The sequence header OBU of an output type's `MF_MT_MPEG_SEQUENCE_HEADER`: raw OBUs, or an `av1C` record (marker
/// and version 1 in its first byte, AV1-ISOBMFF §2.3.3) whose `configOBUs` follow its four fixed bytes.
fn header_sequence(blob: &[u8]) -> Option<Obu<'_>> {
    let obus_part = match blob {
        [0x81, _, _, _, rest @ ..] => rest,
        _ => blob,
    };
    obus(obus_part)?
        .into_iter()
        .find(|obu| obu.kind == SEQUENCE_HEADER)
}

/// Whether the temporal unit holds a shown key frame, by its first frame header.
pub fn is_key(bytes: &[u8]) -> bool {
    let Some(found) = obus(bytes) else {
        return false;
    };
    let reduced = found
        .iter()
        .find(|obu| obu.kind == SEQUENCE_HEADER)
        .is_some_and(|obu| is_reduced_still_picture(obu.payload));
    found
        .iter()
        .find(|obu| obu.kind == FRAME || obu.kind == FRAME_HEADER)
        .is_some_and(|obu| reduced || is_shown_key_frame(obu.payload))
}

/// The temporal unit as the wire carries it, and whether it is a key frame: without temporal delimiters and padding,
/// every OBU with its size field, and on a key frame its sequence header first, taken from `sequence_header` (the
/// output type's) when the unit carries none. The unit is borrowed when it is in that form already.
pub fn to_wire<'a>(
    bytes: &'a [u8],
    sequence_header: &[u8],
) -> Result<(Cow<'a, [u8]>, bool), MalformedTemporalUnit> {
    let found = obus(bytes).ok_or(MalformedTemporalUnit)?;
    let in_band = found
        .iter()
        .find(|obu| obu.kind == SEQUENCE_HEADER)
        .copied();
    let frame = found
        .iter()
        .find(|obu| obu.kind == FRAME || obu.kind == FRAME_HEADER)
        .ok_or(MalformedTemporalUnit)?;
    let out_of_band = || header_sequence(sequence_header).ok_or(MalformedTemporalUnit);
    let sequence = match in_band {
        Some(obu) => Some(obu),
        None => header_sequence(sequence_header),
    };
    let reduced = sequence.is_some_and(|obu| is_reduced_still_picture(obu.payload));
    let key = reduced || is_shown_key_frame(frame.payload);
    let kept: Vec<Obu<'_>> = found
        .iter()
        .filter(|obu| !matches!(obu.kind, TEMPORAL_DELIMITER | PADDING))
        .copied()
        .collect();
    let leads = kept.first().map(|obu| obu.kind) == Some(SEQUENCE_HEADER);
    let is_wire_form =
        kept.len() == found.len() && found.iter().all(|obu| obu.sized) && (!key || leads);
    if is_wire_form {
        return Ok((Cow::Borrowed(bytes), key));
    }
    let mut out = Vec::with_capacity(bytes.len() + 64);
    if key {
        in_band.map_or_else(out_of_band, Ok)?.write(&mut out);
    }
    for obu in kept
        .iter()
        .filter(|obu| !key || obu.kind != SEQUENCE_HEADER)
    {
        obu.write(&mut out);
    }
    Ok((Cow::Owned(out), key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obu(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![kind << 3 | 0x02, payload.len() as u8];
        out.extend_from_slice(payload);
        out
    }

    fn unsized_obu(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![kind << 3];
        out.extend_from_slice(payload);
        out
    }

    fn join(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    // libaom's sequence header for 1280x720 realtime 8-bit 4:2:0: payload 11 bytes.
    const SEQUENCE: &[u8] = &[
        0x00, 0x00, 0x00, 0x2d, 0x4c, 0xff, 0xb3, 0xcd, 0xaf, 0x90, 0x04,
    ];
    // Frame headers: show_existing_frame 0, frame_type, show_frame 1, then tile data.
    const KEY: &[u8] = &[0x10, 0xaa, 0xbb];
    const INTER: &[u8] = &[0x30, 0xaa, 0xbb];
    const HIDDEN_KEY: &[u8] = &[0x00, 0xaa, 0xbb];

    #[test]
    fn a_unit_already_in_wire_form_is_sent_as_it_is() {
        let key = join(&[&obu(SEQUENCE_HEADER, SEQUENCE), &obu(FRAME, KEY)]);
        let (unit, is_key) = to_wire(&key, &[]).unwrap();
        assert!(matches!(unit, Cow::Borrowed(_)) && is_key);
        let inter = obu(FRAME, INTER);
        let (unit, is_key) = to_wire(&inter, &[]).unwrap();
        assert!(matches!(unit, Cow::Borrowed(_)) && !is_key);
    }

    #[test]
    fn temporal_delimiters_and_padding_leave_and_a_last_obu_gets_its_size() {
        let delimiter = obu(TEMPORAL_DELIMITER, &[]);
        let bytes = join(&[
            &delimiter,
            &obu(SEQUENCE_HEADER, SEQUENCE),
            &obu(PADDING, &[0, 0]),
            &unsized_obu(FRAME, KEY),
        ]);
        let (unit, is_key) = to_wire(&bytes, &[]).unwrap();
        assert!(is_key);
        assert_eq!(
            unit.as_ref(),
            join(&[&obu(SEQUENCE_HEADER, SEQUENCE), &obu(FRAME, KEY)])
        );
    }

    #[test]
    fn a_key_frame_without_its_sequence_header_takes_the_output_types() {
        let wire = join(&[&obu(SEQUENCE_HEADER, SEQUENCE), &obu(FRAME, KEY)]);
        let bytes = join(&[&obu(TEMPORAL_DELIMITER, &[]), &obu(FRAME, KEY)]);
        // As raw OBUs, and as an av1C record.
        let raw = obu(SEQUENCE_HEADER, SEQUENCE);
        assert_eq!(
            to_wire(&bytes, &raw).unwrap(),
            (Cow::Owned(wire.clone()), true)
        );
        let record = join(&[&[0x81, 0x05, 0x0c, 0x00], &raw]);
        assert_eq!(
            to_wire(&bytes, &record).unwrap(),
            (Cow::Owned(wire.clone()), true)
        );
        // A sequence header after the frame moves in front of it.
        let late = join(&[&obu(FRAME, KEY), &obu(SEQUENCE_HEADER, SEQUENCE)]);
        assert_eq!(to_wire(&late, &[]).unwrap(), (Cow::Owned(wire), true));
    }

    #[test]
    fn an_inter_frame_needs_no_sequence_header_and_a_hidden_key_frame_is_no_key_frame() {
        let inter = join(&[&obu(TEMPORAL_DELIMITER, &[]), &obu(FRAME, INTER)]);
        assert_eq!(
            to_wire(&inter, &[]).unwrap(),
            (Cow::Owned(obu(FRAME, INTER)), false)
        );
        assert!(!is_key(&obu(FRAME, HIDDEN_KEY)));
        assert!(is_key(&join(&[
            &obu(SEQUENCE_HEADER, SEQUENCE),
            &obu(FRAME_HEADER, KEY)
        ])));
    }

    #[test]
    fn refuses_units_it_cannot_make_decodable() {
        // Nothing, a forbidden bit, a size past the end, no frame, and a key frame with no sequence header anywhere.
        assert_eq!(to_wire(&[], &[]), Err(MalformedTemporalUnit));
        assert_eq!(to_wire(&[0x80 | 0x32, 0], &[]), Err(MalformedTemporalUnit));
        assert_eq!(to_wire(&[0x32, 9, 1], &[]), Err(MalformedTemporalUnit));
        assert_eq!(
            to_wire(&obu(SEQUENCE_HEADER, SEQUENCE), &[]),
            Err(MalformedTemporalUnit)
        );
        assert_eq!(to_wire(&obu(FRAME, KEY), &[]), Err(MalformedTemporalUnit));
        assert_eq!(
            to_wire(&obu(FRAME, KEY), &[0x81, 0x05, 0x0c, 0x00]),
            Err(MalformedTemporalUnit)
        );
    }
}
