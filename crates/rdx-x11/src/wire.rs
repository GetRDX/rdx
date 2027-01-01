use crate::{BgraFrame, CaptureError, CursorSample, DamageRect, Geometry};
use std::io::{self, Read, Write};

const HEADER_SIZE: usize = 144;
const MAGIC: &[u8; 8] = b"RDXCAP03";
const DAMAGE_FLAG_TRACKED: u8 = 0x01;
const DAMAGE_FLAG_PIXELS: u8 = 0x02;
const DAMAGE_FLAG_RECT: u8 = 0x04;
const DAMAGE_FLAG_PIXELS_OMITTED: u8 = 0x08;

#[derive(Debug)]
pub(crate) enum Packet {
    Ready(u8),
    Frame(BgraFrame),
    Failed(CaptureError),
    Unchanged,
}

fn word(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn integer(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn header(packet: &Packet) -> [u8; HEADER_SIZE] {
    let mut bytes = [0; HEADER_SIZE];
    bytes[..8].copy_from_slice(MAGIC);
    match packet {
        Packet::Ready(refresh_hz) => {
            bytes[8] = 1;
            bytes[9] = *refresh_hz;
        }
        Packet::Unchanged => bytes[8] = 4,
        Packet::Failed(error) => {
            bytes[8] = 3;
            bytes[9] = *error as u8;
        }
        Packet::Frame(frame) => {
            bytes[8] = 2;
            let g = frame.observation.geometry;
            bytes[16..20].copy_from_slice(&g.output.to_le_bytes());
            bytes[20..24].copy_from_slice(&g.crtc.to_le_bytes());
            for (offset, value) in [
                (24, g.x as u16),
                (26, g.y as u16),
                (28, g.width),
                (30, g.height),
                (32, g.rotation),
                (34, g.root_width),
                (36, g.root_height),
            ] {
                bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
            }
            bytes[40..48].copy_from_slice(&frame.timestamp_us.to_le_bytes());
            let pixel_len = if frame.pixels_omitted {
                0_u32
            } else {
                frame.pixels.len() as u32
            };
            bytes[48..52].copy_from_slice(&pixel_len.to_le_bytes());
            let observed = frame.observation;
            for (offset, value) in [
                (64, observed.root),
                (68, observed.screen),
                (72, observed.server.pid),
                (76, observed.server.uid),
                (80, observed.server.gid),
                (92, observed.config_timestamp),
                (96, observed.resources_timestamp),
                (100, observed.output_timestamp),
                (104, observed.crtc_timestamp),
                (108, observed.mode),
            ] {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            bytes[84..92].copy_from_slice(&observed.server.started.to_le_bytes());
            bytes[112] = observed.depth;
            let mut damage_flags = 0_u8;
            if frame.damage_tracked {
                damage_flags |= DAMAGE_FLAG_TRACKED;
            }
            if frame.pixels_damaged {
                damage_flags |= DAMAGE_FLAG_PIXELS;
            }
            if frame.pixels_omitted {
                damage_flags |= DAMAGE_FLAG_PIXELS_OMITTED;
            }
            if let Some(rect) = frame.damage_rect {
                damage_flags |= DAMAGE_FLAG_RECT;
                for (offset, value) in [
                    (132, rect.x),
                    (134, rect.y),
                    (136, rect.width),
                    (138, rect.height),
                ] {
                    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
                }
            }
            bytes[114] = damage_flags;
            // The pointer, whose image follows the frame's pixels.
            if let Some(cursor) = &frame.cursor {
                bytes[113] = 1;
                bytes[116..120].copy_from_slice(&cursor.serial.to_le_bytes());
                for (offset, value) in [
                    (120, cursor.x as u16),
                    (122, cursor.y as u16),
                    (124, cursor.width),
                    (126, cursor.height),
                    (128, cursor.hotspot_x),
                    (130, cursor.hotspot_y),
                ] {
                    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
    bytes
}

fn parse(bytes: &[u8; HEADER_SIZE]) -> Result<Packet, CaptureError> {
    if &bytes[..8] != MAGIC {
        return Err(CaptureError::Protocol);
    }
    let mut packet = match bytes[8] {
        1 => {
            if bytes[9] > crate::MAX_FRAMES_PER_SECOND {
                return Err(CaptureError::Protocol);
            }
            Packet::Ready(bytes[9])
        }
        4 => Packet::Unchanged,
        3 => Packet::Failed(match bytes[9] {
            1 => CaptureError::Environment,
            2 => CaptureError::Unavailable,
            3 => CaptureError::Dimensions,
            4 => CaptureError::Format,
            5 => CaptureError::Allocation,
            6 => CaptureError::Protocol,
            7 => CaptureError::Io,
            8 => CaptureError::Timeout,
            9 => CaptureError::Invalidated,
            10 => CaptureError::ServerOwner,
            _ => return Err(CaptureError::Protocol),
        }),
        2 => {
            let geometry = Geometry {
                output: integer(bytes, 16),
                crtc: integer(bytes, 20),
                x: word(bytes, 24) as i16,
                y: word(bytes, 26) as i16,
                width: word(bytes, 28),
                height: word(bytes, 30),
                rotation: word(bytes, 32),
                root_width: word(bytes, 34),
                root_height: word(bytes, 36),
            };
            let length = geometry.byte_len()?;
            let timestamp_us = u64::from_le_bytes(bytes[40..48].try_into().unwrap());
            let damage_flags = bytes[114];
            if damage_flags
                & !(DAMAGE_FLAG_TRACKED
                    | DAMAGE_FLAG_PIXELS
                    | DAMAGE_FLAG_RECT
                    | DAMAGE_FLAG_PIXELS_OMITTED)
                != 0
            {
                return Err(CaptureError::Protocol);
            }
            let damage_tracked = damage_flags & DAMAGE_FLAG_TRACKED != 0;
            let pixels_damaged = damage_flags & DAMAGE_FLAG_PIXELS != 0;
            let pixels_omitted = damage_flags & DAMAGE_FLAG_PIXELS_OMITTED != 0;
            if pixels_omitted && (!damage_tracked || pixels_damaged) {
                return Err(CaptureError::Protocol);
            }
            let expected_pixel_len = if pixels_omitted { 0 } else { length };
            if integer(bytes, 48) as usize != expected_pixel_len
                || timestamp_us == 0
                || timestamp_us > crate::MAX_TIMESTAMP_US
            {
                return Err(CaptureError::Protocol);
            }
            let observation = crate::server::Observation {
                geometry,
                root: integer(bytes, 64),
                screen: integer(bytes, 68),
                server: crate::server::ServerIdentity {
                    pid: integer(bytes, 72),
                    uid: integer(bytes, 76),
                    gid: integer(bytes, 80),
                    started: u64::from_le_bytes(bytes[84..92].try_into().unwrap()),
                },
                config_timestamp: integer(bytes, 92),
                resources_timestamp: integer(bytes, 96),
                output_timestamp: integer(bytes, 100),
                crtc_timestamp: integer(bytes, 104),
                mode: integer(bytes, 108),
                depth: bytes[112],
            };
            if observation.root == 0
                || observation.server.pid == 0
                || observation.server.started == 0
                || observation.depth == 0
                || observation.depth > 32
                || observation.mode == 0
                || observation.screen > 255
            {
                return Err(CaptureError::Protocol);
            }
            let cursor = match bytes[113] {
                0 => None,
                1 => {
                    let width = word(bytes, 124);
                    let height = word(bytes, 126);
                    let hotspot_x = word(bytes, 128);
                    let hotspot_y = word(bytes, 130);
                    CursorSample::checked_byte_len(width, height, hotspot_x, hotspot_y)
                        .ok_or(CaptureError::Protocol)?;
                    Some(CursorSample {
                        serial: integer(bytes, 116),
                        x: word(bytes, 120) as i16,
                        y: word(bytes, 122) as i16,
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        bgra: Vec::new(),
                    })
                }
                _ => return Err(CaptureError::Protocol),
            };
            let damage_rect = if damage_flags & DAMAGE_FLAG_RECT != 0 {
                if !damage_tracked || !pixels_damaged {
                    return Err(CaptureError::Protocol);
                }
                let rect = DamageRect {
                    x: word(bytes, 132),
                    y: word(bytes, 134),
                    width: word(bytes, 136),
                    height: word(bytes, 138),
                };
                if !rect.is_within(geometry) {
                    return Err(CaptureError::Protocol);
                }
                Some(rect)
            } else {
                None
            };
            let pixels = Vec::new();
            Packet::Frame(BgraFrame {
                observation,
                timestamp_us,
                generation: 0,
                pixels,
                cursor,
                damage_tracked,
                pixels_damaged,
                damage_rect,
                pixels_omitted,
            })
        }
        _ => return Err(CaptureError::Protocol),
    };
    let mut canonical = header(&packet);
    if let Packet::Frame(frame) = &packet {
        let expected_pixel_len = frame_pixel_len(frame)?;
        canonical[48..52].copy_from_slice(&(expected_pixel_len as u32).to_le_bytes());
    }
    if &canonical != bytes {
        return Err(CaptureError::Protocol);
    }
    if let Packet::Frame(frame) = &mut packet {
        let expected_pixel_len = frame_pixel_len(frame)?;
        if expected_pixel_len > 0 {
            frame
                .pixels
                .try_reserve_exact(expected_pixel_len)
                .map_err(|_| CaptureError::Allocation)?;
        }
        if let Some(cursor) = &mut frame.cursor {
            let length = cursor_len(cursor)?;
            cursor
                .bgra
                .try_reserve_exact(length)
                .map_err(|_| CaptureError::Allocation)?;
        }
    }
    Ok(packet)
}

fn frame_pixel_len(frame: &BgraFrame) -> Result<usize, CaptureError> {
    if frame.pixels_omitted {
        Ok(0)
    } else {
        frame.observation.geometry.byte_len()
    }
}

/// The bytes of a pointer image of the sample's size, validated and bounded by `MAX_CURSOR_SIDE`.
fn cursor_len(cursor: &CursorSample) -> Result<usize, CaptureError> {
    CursorSample::checked_byte_len(
        cursor.width,
        cursor.height,
        cursor.hotspot_x,
        cursor.hotspot_y,
    )
    .ok_or(CaptureError::Protocol)
}

pub(crate) fn send(writer: &mut impl Write, packet: &Packet) -> Result<(), CaptureError> {
    writer
        .write_all(&header(packet))
        .map_err(|_| CaptureError::Io)?;
    if let Packet::Frame(frame) = packet {
        if !frame.pixels_omitted {
            writer
                .write_all(&frame.pixels)
                .map_err(|_| CaptureError::Io)?;
        }
        if let Some(cursor) = &frame.cursor {
            writer
                .write_all(&cursor.bgra)
                .map_err(|_| CaptureError::Io)?;
        }
    }
    writer.flush().map_err(|_| CaptureError::Io)
}

pub(crate) struct Receiver {
    header: [u8; HEADER_SIZE],
    received: usize,
    packet: Option<Packet>,
}

impl Receiver {
    pub fn new() -> Self {
        Self {
            header: [0; HEADER_SIZE],
            received: 0,
            packet: None,
        }
    }

    pub fn poll(&mut self, reader: &mut impl Read) -> Result<Option<Packet>, CaptureError> {
        let mut chunk = [0; 64 * 1024];
        loop {
            let destination = if self.received < HEADER_SIZE {
                &mut self.header[self.received..]
            } else if let Some(Packet::Frame(frame)) = self.packet.as_ref() {
                let cursor_remaining = match frame.cursor.as_ref() {
                    Some(cursor) => cursor_len(cursor)?.saturating_sub(cursor.bgra.len()),
                    None => 0,
                };
                let remaining = frame_pixel_len(frame)? - frame.pixels.len() + cursor_remaining;
                let limit = remaining.min(chunk.len());
                &mut chunk[..limit]
            } else {
                self.received = 0;
                return Ok(self.packet.take());
            };
            if destination.is_empty() {
                self.received = 0;
                return Ok(self.packet.take());
            }
            let read = match reader.read(destination) {
                Ok(0) => return Err(CaptureError::Io),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(CaptureError::Io),
            };
            if self.received < HEADER_SIZE {
                self.received += read;
                if self.received == HEADER_SIZE {
                    self.packet = Some(parse(&self.header)?);
                }
            } else if let Some(Packet::Frame(frame)) = self.packet.as_mut() {
                // The frame's pixels first, then the pointer's image.
                let into_pixels = (frame_pixel_len(frame)? - frame.pixels.len()).min(read);
                if into_pixels > 0 {
                    frame.pixels.extend_from_slice(&chunk[..into_pixels]);
                }
                if let Some(cursor) = &mut frame.cursor {
                    cursor.bgra.extend_from_slice(&chunk[into_pixels..read]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame() -> Packet {
        Packet::Frame(BgraFrame {
            observation: crate::server::Observation {
                geometry: Geometry {
                    output: 1,
                    crtc: 2,
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                    rotation: 1,
                    root_width: 2,
                    root_height: 1,
                },
                root: 3,
                screen: 0,
                server: crate::server::ServerIdentity {
                    pid: 4,
                    uid: 5,
                    gid: 6,
                    started: 7,
                },
                config_timestamp: 1,
                resources_timestamp: 1,
                output_timestamp: 1,
                crtc_timestamp: 1,
                mode: 1,
                depth: 24,
            },
            generation: 0,
            timestamp_us: 23,
            pixels: vec![9; 8],
            cursor: None,
            damage_tracked: false,
            pixels_damaged: true,
            damage_rect: None,
            pixels_omitted: false,
        })
    }

    fn with_cursor() -> Packet {
        let Packet::Frame(mut frame) = frame() else {
            unreachable!()
        };
        frame.cursor = Some(CursorSample {
            serial: 77,
            x: -1,
            y: 1,
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            bgra: vec![1, 2, 3, 4, 5, 6, 7, 8],
        });
        Packet::Frame(frame)
    }

    #[test]
    fn strict_header_rejects_reserved_bytes_dimensions_and_length() {
        let valid = header(&frame());
        for (offset, value) in [
            (0, 0),
            (8, 9),
            (9, 1),
            (10, 1),
            (38, 1),
            (52, 1),
            (28, 0),
            (48, 9),
            (40, 0),
            (24, 255),
        ] {
            let mut malformed = valid;
            malformed[offset] = value;
            assert!(parse(&malformed).is_err(), "offset {offset}");
        }
        assert!(parse(&[0; HEADER_SIZE]).is_err());
        let mut oversized_time = valid;
        oversized_time[40..48].copy_from_slice(&(crate::MAX_TIMESTAMP_US + 1).to_le_bytes());
        assert!(parse(&oversized_time).is_err());
    }

    /// The pointer travels with its frame, after the frame's pixels, and comes out as it went
    /// in, across reads of any size; a pointer outside the limits, or a flag other than 0 or
    /// 1, is refused.
    #[test]
    fn a_frames_pointer_arrives_with_it_and_a_bad_one_is_refused() {
        let mut bytes = Vec::new();
        send(&mut bytes, &with_cursor()).unwrap();
        assert_eq!(bytes.len(), HEADER_SIZE + 8 + 8);
        for step in [1, 3, 64 * 1024] {
            struct Steps(Cursor<Vec<u8>>, usize);
            impl Read for Steps {
                fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                    let count = dst.len().min(self.1);
                    self.0.read(&mut dst[..count])
                }
            }
            let mut reader = Steps(Cursor::new(bytes.clone()), step);
            let mut receiver = Receiver::new();
            let received = loop {
                if let Some(packet) = receiver.poll(&mut reader).unwrap() {
                    break packet;
                }
            };
            let (Packet::Frame(received), Packet::Frame(sent)) = (received, with_cursor()) else {
                panic!("not a frame");
            };
            assert_eq!(received.pixels, sent.pixels, "step {step}");
            assert_eq!(received.cursor, sent.cursor, "step {step}");
        }
        let valid = header(&with_cursor());
        let mut refused = Vec::new();
        for (offset, value) in [(113, 2u8), (124, 0), (126, 0), (128, 2), (130, 1)] {
            let mut malformed = valid;
            malformed[offset] = value;
            refused.push((offset, parse(&malformed).is_err()));
        }
        let mut oversized = valid;
        oversized[124..126].copy_from_slice(&(crate::MAX_CURSOR_SIDE + 1).to_le_bytes());
        refused.push((124, parse(&oversized).is_err()));
        // Regression: max u16 x u16 cursor header (would be 17.18 GiB) must be rejected without allocating.
        let mut giant = valid;
        giant[124..126].copy_from_slice(&u16::MAX.to_le_bytes());
        giant[126..128].copy_from_slice(&u16::MAX.to_le_bytes());
        refused.push((126, matches!(parse(&giant), Err(CaptureError::Protocol))));
        let mut stray = header(&frame());
        stray[120] = 1;
        refused.push((120, parse(&stray).is_err()));
        assert!(
            refused.iter().all(|(_, is_refused)| *is_refused),
            "{refused:?}"
        );
    }

    /// XFixes gives premultiplied ARGB; a frame carries straight BGRA, and an image whose
    /// words do not fill its size, or that is larger than the limit, is no pointer.
    #[test]
    fn a_premultiplied_pointer_is_made_straight_and_one_outside_the_limits_is_none() {
        // Opaque red, half-covered white (premultiplied 128), and clear.
        let argb = [0xffff_0000u32, 0x8080_8080, 0x0000_0000];
        let sample = CursorSample::from_argb(5, 10, -3, 3, 1, 2, 0, &argb).unwrap();
        assert_eq!(
            sample.bgra,
            [0, 0, 255, 255, 255, 255, 255, 128, 0, 0, 0, 0]
        );
        assert_eq!(sample.position(), (10, -3));
        assert!(CursorSample::from_argb(5, 0, 0, 2, 2, 0, 0, &argb).is_none());
        assert!(CursorSample::from_argb(5, 0, 0, 3, 1, 3, 0, &argb).is_none());
        let side = crate::MAX_CURSOR_SIDE + 1;
        let large = vec![0u32; usize::from(side)];
        assert!(CursorSample::from_argb(5, 0, 0, side, 1, 0, 0, &large).is_none());
    }

    #[test]
    fn every_capture_error_reaches_the_owner_as_itself() {
        for error in [
            CaptureError::Environment,
            CaptureError::Unavailable,
            CaptureError::Dimensions,
            CaptureError::Format,
            CaptureError::Allocation,
            CaptureError::Protocol,
            CaptureError::Io,
            CaptureError::Timeout,
            CaptureError::Invalidated,
            CaptureError::ServerOwner,
        ] {
            let mut encoded = Vec::new();
            send(&mut encoded, &Packet::Failed(error)).unwrap();
            match Receiver::new().poll(&mut Cursor::new(encoded)) {
                Ok(Some(Packet::Failed(received))) => assert_eq!(received, error),
                other => panic!("{error:?} arrived as {other:?}"),
            }
        }
    }

    #[test]
    fn truncated_body_never_publishes() {
        let mut encoded = Vec::new();
        send(&mut encoded, &frame()).unwrap();
        encoded.pop();
        assert_eq!(
            Receiver::new().poll(&mut Cursor::new(encoded)).unwrap_err(),
            CaptureError::Io
        );
    }

    #[test]
    fn fragmented_header_and_body_preserve_owned_pixels() {
        struct Fragmented {
            bytes: Cursor<Vec<u8>>,
            block: bool,
        }
        impl Read for Fragmented {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                self.block = !self.block;
                if self.block {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let count = dst.len().min(3);
                self.bytes.read(&mut dst[..count])
            }
        }
        let mut bytes = Vec::new();
        send(&mut bytes, &frame()).unwrap();
        let mut reader = Fragmented {
            bytes: Cursor::new(bytes),
            block: false,
        };
        let mut receiver = Receiver::new();
        for _ in 0..100 {
            if let Some(Packet::Frame(frame)) = receiver.poll(&mut reader).unwrap() {
                assert_eq!(frame.pixels, [9; 8]);
                assert_eq!(frame.timestamp_us, 23);
                return;
            }
        }
        panic!("frame not reconstructed");
    }

    #[test]
    fn multi_megabyte_frame_drains_in_one_poll_and_ready_and_unchanged_round_trip() {
        let mut ready_bytes = Vec::new();
        send(&mut ready_bytes, &Packet::Ready(120)).unwrap();
        assert!(matches!(
            Receiver::new().poll(&mut Cursor::new(ready_bytes)),
            Ok(Some(Packet::Ready(120)))
        ));

        let mut unchanged_bytes = Vec::new();
        send(&mut unchanged_bytes, &Packet::Unchanged).unwrap();
        assert!(matches!(
            Receiver::new().poll(&mut Cursor::new(unchanged_bytes)),
            Ok(Some(Packet::Unchanged))
        ));

        let Packet::Frame(mut big) = frame() else {
            unreachable!()
        };
        // 1024 x 512 x 4 = 2 MiB (larger than the old 1 MiB poll cap).
        big.observation.geometry.width = 1024;
        big.observation.geometry.height = 512;
        big.observation.geometry.root_width = 1024;
        big.observation.geometry.root_height = 512;
        big.pixels = vec![0x5a; 1024 * 512 * 4];
        let mut bytes = Vec::new();
        send(&mut bytes, &Packet::Frame(big)).unwrap();
        let mut receiver = Receiver::new();
        let packet = receiver
            .poll(&mut Cursor::new(bytes))
            .unwrap()
            .expect("full 2 MiB frame drains in a single poll");
        let Packet::Frame(received) = packet else {
            panic!("expected frame");
        };
        assert_eq!(received.pixels.len(), 1024 * 512 * 4);
    }

    /// Damage flags and optional bounding rectangle survive the worker wire format, while invalid
    /// flag combinations or out-of-bounds damage rectangles are rejected.
    #[test]
    fn damage_metadata_round_trips_and_rejects_malformed_rects() {
        let Packet::Frame(mut damaged) = frame() else {
            unreachable!()
        };
        damaged.damage_tracked = true;
        damaged.pixels_damaged = true;
        damaged.damage_rect = Some(DamageRect {
            x: 1,
            y: 0,
            width: 1,
            height: 1,
        });
        let mut bytes = Vec::new();
        send(&mut bytes, &Packet::Frame(damaged)).unwrap();
        let Packet::Frame(received) = Receiver::new()
            .poll(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap()
        else {
            panic!("expected frame");
        };
        assert!(received.is_damage_tracked());
        assert!(received.pixels_damaged());
        assert_eq!(
            received.damage_rect(),
            Some(DamageRect {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            })
        );

        let Packet::Frame(mut cursor_only) = frame() else {
            unreachable!()
        };
        cursor_only.damage_tracked = true;
        cursor_only.pixels_damaged = false;
        let mut bytes = Vec::new();
        send(&mut bytes, &Packet::Frame(cursor_only)).unwrap();
        let Packet::Frame(received) = Receiver::new()
            .poll(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap()
        else {
            panic!("expected frame");
        };
        assert!(received.is_damage_tracked());
        assert!(!received.pixels_damaged());
        assert_eq!(received.damage_rect(), None);

        // Unknown flag bit, rect without pixels_damaged, and out-of-bounds rect must all fail.
        let valid = header(&frame());
        let mut bad_flag = valid;
        bad_flag[114] = 0x08;
        assert!(parse(&bad_flag).is_err());

        let mut rect_without_pixels = valid;
        rect_without_pixels[114] = DAMAGE_FLAG_TRACKED | DAMAGE_FLAG_RECT;
        rect_without_pixels[136..138].copy_from_slice(&1u16.to_le_bytes());
        rect_without_pixels[138..140].copy_from_slice(&1u16.to_le_bytes());
        assert!(parse(&rect_without_pixels).is_err());

        let mut oob_rect = valid;
        oob_rect[114] = DAMAGE_FLAG_TRACKED | DAMAGE_FLAG_PIXELS | DAMAGE_FLAG_RECT;
        oob_rect[132..134].copy_from_slice(&2u16.to_le_bytes());
        oob_rect[136..138].copy_from_slice(&1u16.to_le_bytes());
        oob_rect[138..140].copy_from_slice(&1u16.to_le_bytes());
        assert!(parse(&oob_rect).is_err());

        // Root-to-output clipping and union for multi-monitor XDamage events.
        let geo = Geometry {
            output: 1,
            crtc: 2,
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
            rotation: 1,
            root_width: 3840,
            root_height: 1080,
        };
        assert_eq!(DamageRect::from_root_rect(0, 0, 1920, 1080, geo), None);
        let a = DamageRect::from_root_rect(1900, 10, 40, 20, geo).unwrap();
        assert_eq!(
            a,
            DamageRect {
                x: 0,
                y: 10,
                width: 20,
                height: 20,
            }
        );
        let b = DamageRect::from_root_rect(2000, 50, 10, 10, geo).unwrap();
        assert_eq!(
            a.union(b),
            DamageRect {
                x: 0,
                y: 10,
                width: 90,
                height: 50,
            }
        );
    }

    #[test]
    fn cursor_only_pixels_omitted_round_trips_without_frame_bytes_and_rejects_bad_headers() {
        let Packet::Frame(mut omitted) = with_cursor() else {
            unreachable!()
        };
        omitted.pixels.clear();
        omitted.damage_tracked = true;
        omitted.pixels_damaged = false;
        omitted.pixels_omitted = true;
        let expected_cursor = omitted.cursor.clone();
        let mut bytes = Vec::new();
        send(&mut bytes, &Packet::Frame(omitted)).unwrap();
        assert_eq!(bytes.len(), HEADER_SIZE + 8);
        for step in [1, 7, 64 * 1024] {
            struct Steps(Cursor<Vec<u8>>, usize);
            impl Read for Steps {
                fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                    let count = dst.len().min(self.1);
                    self.0.read(&mut dst[..count])
                }
            }
            let mut reader = Steps(Cursor::new(bytes.clone()), step);
            let mut receiver = Receiver::new();
            let packet = loop {
                if let Some(packet) = receiver.poll(&mut reader).unwrap() {
                    break packet;
                }
            };
            let Packet::Frame(received) = packet else {
                panic!("expected frame");
            };
            assert!(received.pixels_omitted());
            assert!(received.is_damage_tracked());
            assert!(!received.pixels_damaged());
            assert!(received.pixels.is_empty());
            assert_eq!(received.pixels.capacity(), 0);
            assert_eq!(received.cursor, expected_cursor);
        }

        let Packet::Frame(mut omitted_no_cursor) = frame() else {
            unreachable!()
        };
        omitted_no_cursor.pixels.clear();
        omitted_no_cursor.damage_tracked = true;
        omitted_no_cursor.pixels_damaged = false;
        omitted_no_cursor.pixels_omitted = true;
        let mut bytes = Vec::new();
        send(&mut bytes, &Packet::Frame(omitted_no_cursor)).unwrap();
        assert_eq!(bytes.len(), HEADER_SIZE);
        let Packet::Frame(received) = Receiver::new()
            .poll(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap()
        else {
            panic!("expected frame");
        };
        assert!(received.pixels_omitted());
        assert!(received.pixels.is_empty());
        assert_eq!(received.cursor, None);

        let valid = header(&frame());
        let mut bad_unknown = valid;
        bad_unknown[114] = 0x10;
        assert!(parse(&bad_unknown).is_err());

        let mut omitted_with_damaged = valid;
        omitted_with_damaged[48..52].copy_from_slice(&0u32.to_le_bytes());
        omitted_with_damaged[114] =
            DAMAGE_FLAG_TRACKED | DAMAGE_FLAG_PIXELS | DAMAGE_FLAG_PIXELS_OMITTED;
        assert!(parse(&omitted_with_damaged).is_err());

        let mut omitted_untracked = valid;
        omitted_untracked[48..52].copy_from_slice(&0u32.to_le_bytes());
        omitted_untracked[114] = DAMAGE_FLAG_PIXELS_OMITTED;
        assert!(parse(&omitted_untracked).is_err());

        let mut omitted_nonzero_len = valid;
        omitted_nonzero_len[114] = DAMAGE_FLAG_TRACKED | DAMAGE_FLAG_PIXELS_OMITTED;
        assert!(parse(&omitted_nonzero_len).is_err());
    }
}
