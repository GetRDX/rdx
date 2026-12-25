use crate::{CaptureError, MAX_DIMENSION, MAX_PIXELS};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    pub width: u16,
    pub height: u16,
    pub bits_per_pixel: u8,
    pub depth: u8,
    pub scanline_pad: u8,
    pub little_endian: bool,
    pub masks: [u32; 3],
}

impl Layout {
    #[cfg(target_os = "linux")]
    pub fn body_and_wire_size(self) -> Result<(usize, usize), CaptureError> {
        let (_, body, wire_size) = self.validated_sizes()?;
        Ok((body, wire_size))
    }

    #[cfg(target_os = "linux")]
    pub fn wire_size(self) -> Result<usize, CaptureError> {
        let (_, _, wire_size) = self.validated_sizes()?;
        Ok(wire_size)
    }

    fn validated_sizes(self) -> Result<(usize, usize, usize), CaptureError> {
        let width = usize::from(self.width);
        let height = usize::from(self.height);
        let count = width.checked_mul(height).ok_or(CaptureError::Dimensions)?;
        if count == 0
            || count > MAX_PIXELS
            || u32::from(self.width) > MAX_DIMENSION
            || u32::from(self.height) > MAX_DIMENSION
        {
            return Err(CaptureError::Dimensions);
        }
        if self.depth == 0
            || self.depth > self.bits_per_pixel
            || !matches!(self.bits_per_pixel, 16 | 24 | 32)
            || !matches!(self.scanline_pad, 8 | 16 | 32)
        {
            return Err(CaptureError::Format);
        }
        let mut used = 0_u32;
        for mask in self.masks {
            let shifted = mask >> mask.trailing_zeros().min(31);
            if mask == 0
                || mask & used != 0
                || shifted & shifted.wrapping_add(1) != 0
                || (self.bits_per_pixel < 32 && mask >> self.bits_per_pixel != 0)
            {
                return Err(CaptureError::Format);
            }
            used |= mask;
        }
        if used.count_ones() > u32::from(self.depth) {
            return Err(CaptureError::Format);
        }
        let pad = usize::from(self.scanline_pad);
        let stride = width
            .checked_mul(usize::from(self.bits_per_pixel))
            .and_then(|bits| bits.checked_add(pad - 1))
            .map(|bits| bits / pad * (pad / 8))
            .ok_or(CaptureError::Dimensions)?;
        let body = stride.checked_mul(height).ok_or(CaptureError::Dimensions)?;
        let wire_size = body.checked_add(3).ok_or(CaptureError::Dimensions)? / 4 * 4;
        Ok((stride, body, wire_size))
    }

    pub fn convert(self, source: &[u8]) -> Result<Vec<u8>, CaptureError> {
        let (stride, body, wire_size) = self.validated_sizes()?;
        if source.len() != wire_size {
            return Err(CaptureError::Format);
        }
        let width = usize::from(self.width);
        let height = usize::from(self.height);
        let count = width.checked_mul(height).ok_or(CaptureError::Dimensions)?;
        let mut result = Vec::new();
        let bytes = count.checked_mul(4).ok_or(CaptureError::Dimensions)?;
        result
            .try_reserve_exact(bytes)
            .map_err(|_| CaptureError::Allocation)?;
        if self.bits_per_pixel == 32
            && self.little_endian
            && self.masks == [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]
        {
            // Fast path for standard 32-bit little-endian BGRX: force alpha to 0xff per pixel
            // without per-channel shifts or integer divisions.
            for row in source[..body].chunks_exact(stride) {
                for pixel in row[..width * 4].as_chunks::<4>().0 {
                    let word = u32::from_le_bytes(*pixel) | 0xff00_0000;
                    result.extend_from_slice(&word.to_le_bytes());
                }
            }
            return Ok(result);
        }
        self.convert_generic(source, body, stride, &mut result);
        Ok(result)
    }

    fn convert_generic(self, source: &[u8], body: usize, stride: usize, result: &mut Vec<u8>) {
        let width = usize::from(self.width);
        let pixel_bytes = usize::from(self.bits_per_pixel / 8);
        for row in source[..body].chunks_exact(stride) {
            for pixel in row[..width * pixel_bytes].chunks_exact(pixel_bytes) {
                let mut value = 0_u32;
                for (index, byte) in pixel.iter().enumerate() {
                    let shift = if self.little_endian {
                        index
                    } else {
                        pixel_bytes - index - 1
                    };
                    value |= u32::from(*byte) << (shift * 8);
                }
                for mask in [self.masks[2], self.masks[1], self.masks[0]] {
                    let shift = mask.trailing_zeros();
                    let maximum = mask >> shift;
                    let component = (value & mask) >> shift;
                    result.push(
                        ((u64::from(component) * 255 + u64::from(maximum) / 2) / u64::from(maximum))
                            as u8,
                    );
                }
                result.push(255);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(bits: u8, little: bool) -> Layout {
        Layout {
            width: 1,
            height: 1,
            depth: if bits == 16 { 16 } else { 24 },
            bits_per_pixel: bits,
            scanline_pad: 32,
            little_endian: little,
            masks: if bits == 16 {
                [0xf800, 0x07e0, 0x001f]
            } else {
                [0xff0000, 0x00ff00, 0x0000ff]
            },
        }
    }

    #[test]
    fn endian_storage_padding_and_opaque_alpha() {
        for (bits, little, bytes) in [
            (16, true, vec![0, 0xf8, 91, 92]),
            (16, false, vec![0xf8, 0, 91, 92]),
            (24, true, vec![0, 0, 255, 91]),
            (24, false, vec![255, 0, 0, 91]),
            (32, true, vec![0, 0, 255, 0]),
            (32, false, vec![0, 255, 0, 0]),
        ] {
            assert_eq!(
                layout(bits, little).convert(&bytes).unwrap(),
                [0, 0, 255, 255]
            );
        }
    }

    #[test]
    fn masks_round_channels_without_assuming_rgb888() {
        let mut value = layout(16, true);
        value.masks = [0x001f, 0x07e0, 0xf800];
        assert_eq!(
            value.convert(&[0x10, 0x84, 0, 0]).unwrap(),
            [132, 130, 132, 255]
        );
    }

    #[test]
    fn rejects_bad_masks_lengths_formats_and_dimensions() {
        for masks in [
            [0, 0xff00, 0xff],
            [0xff, 0xff, 0xff0000],
            [0x500, 0xf0, 0xf],
            [0x10000, 0xf0, 0xf],
        ] {
            let mut value = layout(16, true);
            value.masks = masks;
            assert!(value.convert(&[0; 4]).is_err());
        }
        assert!(layout(24, true).convert(&[0; 3]).is_err());
        assert!(layout(24, true).convert(&[0; 8]).is_err());
        assert!(layout(8, true).convert(&[0; 4]).is_err());
        let mut value = layout(32, true);
        value.width = 8193;
        assert_eq!(value.convert(&[]).unwrap_err(), CaptureError::Dimensions);
        value.width = 8192;
        value.height = 8192;
        assert_eq!(value.convert(&[]).unwrap_err(), CaptureError::Dimensions);
    }

    #[test]
    fn subword_channels_and_reply_tail_padding_are_independent() {
        let mut value = layout(24, true);
        value.scanline_pad = 8;
        assert_eq!(value.convert(&[3, 2, 1, 99]).unwrap(), [3, 2, 1, 255]);
        let mut value = layout(32, true);
        value.depth = 30;
        value.masks = [0x3ff00000, 0x000ffc00, 0x000003ff];
        assert_eq!(
            value.convert(&0x3ff00000_u32.to_le_bytes()).unwrap(),
            [0, 0, 255, 255]
        );
        value.depth = 24;
        assert_eq!(value.convert(&[0; 4]).unwrap_err(), CaptureError::Format);
    }

    #[test]
    fn bgrx_fast_path_matches_generic_conversion_bit_for_bit() {
        for depth in [24, 32] {
            for scanline_pad in [8, 16, 32] {
                let layout = Layout {
                    width: 17,
                    height: 5,
                    depth,
                    bits_per_pixel: 32,
                    scanline_pad,
                    little_endian: true,
                    masks: [0x00ff_0000, 0x0000_ff00, 0x0000_00ff],
                };
                let (stride, body, wire_size) = layout.validated_sizes().unwrap();
                let source: Vec<u8> = (0..wire_size)
                    .map(|i| ((i * 37 + 13) & 0xff) as u8)
                    .collect();
                let fast = layout.convert(&source).unwrap();
                let mut generic = Vec::with_capacity(fast.len());
                layout.convert_generic(&source, body, stride, &mut generic);
                assert_eq!(fast, generic, "depth={depth} pad={scanline_pad}");
            }
        }
    }
}
