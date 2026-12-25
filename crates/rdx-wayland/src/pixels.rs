//! A screencopy buffer to packed BGRA rows.

use crate::WaylandError;

/// The `wl_shm` formats a compositor copies the screen in that this host converts: 32-bit
/// pixels, little-endian words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShmFormat {
    /// Bytes B, G, R, A or X in memory: already BGRA.
    Xrgb8888,
    /// Bytes R, G, B, A or X in memory.
    Xbgr8888,
}

impl ShmFormat {
    /// The format of `wl_shm`'s code, None for one this host does not convert.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            // ARGB8888 and XRGB8888 (wl_shm's own two codes).
            0 | 1 => Some(Self::Xrgb8888),
            // ABGR8888 and XBGR8888, as DRM fourcc codes.
            0x3432_4241 | 0x3432_4258 => Some(Self::Xbgr8888),
            _ => None,
        }
    }

    /// Preference among offered formats: the one copied as it is first.
    pub fn rank(self) -> u8 {
        match self {
            Self::Xrgb8888 => 0,
            Self::Xbgr8888 => 1,
        }
    }
}

/// `data`, `height` rows of `stride` bytes, as packed opaque BGRA of `width` x `height`,
/// turned the right way up when the compositor says it is upside down.
pub fn to_bgra(
    format: ShmFormat,
    data: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    y_invert: bool,
) -> Result<Vec<u8>, WaylandError> {
    let row = width as usize * 4;
    if width == 0
        || height == 0
        || (stride as usize) < row
        || data.len() < stride as usize * (height as usize - 1) + row
    {
        return Err(WaylandError::Format);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(row * height as usize)
        .map_err(|_| WaylandError::Allocation)?;
    match format {
        ShmFormat::Xrgb8888 => {
            // Fast path: bytes are already B, G, R, X/A in little-endian memory; force alpha = 0xff
            // in 32-bit chunks without per-pixel format branching.
            for line in 0..height as usize {
                let source = if y_invert {
                    height as usize - 1 - line
                } else {
                    line
                };
                let pixels = &data[source * stride as usize..][..row];
                for pixel in pixels.as_chunks::<4>().0 {
                    let word = u32::from_le_bytes(*pixel) | 0xff00_0000;
                    out.extend_from_slice(&word.to_le_bytes());
                }
            }
        }
        ShmFormat::Xbgr8888 => {
            for line in 0..height as usize {
                let source = if y_invert {
                    height as usize - 1 - line
                } else {
                    line
                };
                let pixels = &data[source * stride as usize..][..row];
                for pixel in pixels.as_chunks::<4>().0 {
                    out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each format's bytes come out as opaque BGRA, rows padded to a stride lose the padding,
    /// an upside-down copy is turned over, and a buffer shorter than its size is refused.
    #[test]
    fn a_copy_becomes_packed_opaque_bgra_the_right_way_up() {
        // Two rows of one pixel each, stride 8 (4 bytes of padding).
        let data = [1, 2, 3, 0, 9, 9, 9, 9, 4, 5, 6, 0];
        assert_eq!(
            to_bgra(ShmFormat::Xrgb8888, &data, 1, 2, 8, false).unwrap(),
            [1, 2, 3, 255, 4, 5, 6, 255]
        );
        assert_eq!(
            to_bgra(ShmFormat::Xbgr8888, &data, 1, 2, 8, false).unwrap(),
            [3, 2, 1, 255, 6, 5, 4, 255]
        );
        assert_eq!(
            to_bgra(ShmFormat::Xrgb8888, &data, 1, 2, 8, true).unwrap(),
            [4, 5, 6, 255, 1, 2, 3, 255]
        );
        assert!(to_bgra(ShmFormat::Xrgb8888, &data[..11], 1, 2, 8, false).is_err());
        assert!(to_bgra(ShmFormat::Xrgb8888, &data, 3, 1, 8, false).is_err());
        assert_eq!(ShmFormat::from_code(1), Some(ShmFormat::Xrgb8888));
        assert_eq!(ShmFormat::from_code(0x3432_4258), Some(ShmFormat::Xbgr8888));
        assert_eq!(ShmFormat::from_code(0x3631_5258), None);
    }

    #[test]
    fn xrgb8888_fast_path_matches_reference_row_conversion_bit_for_bit() {
        let width = 19u32;
        let height = 5u32;
        let stride = width * 4 + 12;
        let data: Vec<u8> = (0..(stride * height) as usize)
            .map(|i| ((i * 53 + 7) & 0xff) as u8)
            .collect();
        for y_invert in [false, true] {
            let fast =
                to_bgra(ShmFormat::Xrgb8888, &data, width, height, stride, y_invert).unwrap();
            let mut reference = Vec::with_capacity((width * height * 4) as usize);
            for line in 0..height as usize {
                let source = if y_invert {
                    height as usize - 1 - line
                } else {
                    line
                };
                let row = &data[source * stride as usize..][..width as usize * 4];
                for px in row.as_chunks::<4>().0 {
                    reference.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            assert_eq!(fast, reference, "y_invert={y_invert}");
        }
    }
}
