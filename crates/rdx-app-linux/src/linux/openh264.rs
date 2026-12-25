//! H.264 in software through the system's openh264, opened at run time by `rdx-openh264`, which
//! takes only a release whose layout it checked and refuses a stand-in without the codec.
//!
//! openh264 hands each picture on at once (`DecodeFrameNoDelay`) as I420, whose planes it
//! reports with their strides; `rdx-openh264` checks them against the picture's size before a
//! byte is read, and they are copied here into the presenter's tight NV12. openh264 says nothing
//! of the stream's colour, so it is read from the last SPS of each access unit that holds one
//! (`rdx_vaapi::sps_colour`): a stream whose SPS names none, or that RDX cannot read, is drawn as
//! an untagged one is.

use std::sync::Arc;

use rdx_openh264::Decoder;

use crate::colour::Colour;
use crate::decode::{
    interleave_into, nv12_byte_len, DecodeError, Nv12Pool, Picture, Plane, VideoDecoder,
};

/// `matrix_coefficients` 2: unspecified, as a stream with no colour description.
const UNTAGGED: Colour = Colour {
    matrix: crate::colour::Matrix::Bt601,
    is_full_range: false,
};

/// openh264's decoder, one per session window.
pub struct OpenH264Decoder {
    decoder: Decoder,
    /// The colour the newest SPS of the stream describes.
    colour: Colour,
    /// Shared pool of NV12 scratch buffers reused across frames.
    pool: Arc<Nv12Pool>,
}

impl OpenH264Decoder {
    /// Opens the system's openh264. Err says why it could not, for the log.
    pub fn open() -> Result<OpenH264Decoder, String> {
        let decoder = Decoder::open()?;
        Ok(OpenH264Decoder {
            decoder,
            colour: UNTAGGED,
            pool: Arc::new(Nv12Pool::default()),
        })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture>, DecodeError> {
        if let Some(colour) = rdx_vaapi::sps_colour(access_unit) {
            self.colour = Colour::from_stream(colour.matrix, colour.full_range);
        }
        let picture = match self.decoder.decode(access_unit) {
            Ok(Some(picture)) => picture,
            Ok(None) => return Ok(None),
            Err(rdx_openh264::DecodeError::NeedsKeyFrame) => {
                return Err(DecodeError::NeedsKeyFrame)
            }
            Err(rdx_openh264::DecodeError::Failed) => return Err(DecodeError::Failed),
        };
        let needed = nv12_byte_len(picture.width, picture.height);
        let mut planes = self.pool.take(needed);
        if !interleave_into(
            plane(picture.y),
            plane(picture.cb),
            plane(picture.cr),
            picture.width,
            picture.height,
            &mut planes,
        ) {
            self.pool.recycle(planes);
            return Err(DecodeError::Failed);
        }
        Ok(Some(Picture::cpu_pooled(
            picture.width,
            picture.height,
            planes,
            self.colour,
            Arc::clone(&self.pool),
        )))
    }

    fn reset(&mut self) {
        self.colour = UNTAGGED;
        if let Err(reason) = self.decoder.reset() {
            // It decodes nothing until the window ends; each frame fails and says so.
            super::log_error(&format!("openh264 could not start again: {reason}"));
        }
    }
}

fn plane(plane: rdx_openh264::Plane<'_>) -> Plane<'_> {
    Plane {
        bytes: plane.bytes,
        stride: plane.stride,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::encoder::{Encoder, EncoderConfig, VuiConfig};
    use openh264::formats::YUVBuffer;
    use openh264::OpenH264API;

    /// A solid picture of Y, Cb and Cr as H.264 access units whose VUI says BT.709, full
    /// range, encoded by the `openh264` crate's own build, not the system's: what the decoder
    /// reads of it is what the shader applies.
    fn stream(width: usize, height: usize, yuv: [u8; 3], frames: usize) -> Vec<Vec<u8>> {
        let mut planes = vec![yuv[0]; width * height];
        planes.extend(std::iter::repeat_n(yuv[1], width * height / 4));
        planes.extend(std::iter::repeat_n(yuv[2], width * height / 4));
        let source = YUVBuffer::from_vec(planes, width, height);
        let config = EncoderConfig::new().vui(VuiConfig::bt709_full());
        let api = OpenH264API::from_source();
        let mut encoder = Encoder::with_api_config(api, config).expect("openh264 encoder");
        // A frame the encoder skipped is no access unit.
        (0..frames)
            .map(|_| encoder.encode(&source).expect("encoded").to_vec())
            .filter(|unit| !unit.is_empty())
            .collect()
    }

    /// A real stream decodes through the system's openh264 at its size, one picture per unit,
    /// into NV12 with Cb first and the colour its SPS carries; after a reset it decodes again
    /// from its key frame.
    ///
    /// Needs openh264 2.3 to 2.6 (Ubuntu and Debian: `libopenh264-7`). Run on arm64 Ubuntu
    /// 24.04 with 2.4.1 by `cargo test -p rdx-app-linux -- --ignored the_systems_openh264`.
    #[test]
    #[ignore = "needs the system's openh264"]
    fn the_systems_openh264_decodes_a_stream_into_nv12_with_its_colour() {
        let mut decoder = OpenH264Decoder::open().expect("the system's openh264");
        let units = stream(320, 240, [81, 90, 240], 3);
        let mut pictures = Vec::new();
        for unit in &units {
            pictures.extend(decoder.decode(unit).expect("a frame decodes"));
        }
        assert_eq!(
            pictures.len(),
            units.len(),
            "one picture per unit, none held back"
        );
        let Picture::Cpu(picture) = pictures.last().unwrap() else {
            panic!("openh264 always produces CPU NV12");
        };
        assert_eq!((picture.width, picture.height), (320, 240));
        assert_eq!(picture.planes.len(), 320 * 240 + 160 * 2 * 120);
        let centre = |plane: &[u8], at: usize| i32::from(plane[at]);
        assert!((centre(picture.luma(), 120 * 320 + 160) - 81).abs() <= 2);
        let pair = 60 * 320 + 160;
        assert!((centre(picture.chroma(), pair) - 90).abs() <= 2, "Cb first");
        assert!((centre(picture.chroma(), pair + 1) - 240).abs() <= 2);
        assert_eq!(
            picture.colour,
            Colour::from_stream(1, true),
            "BT.709, full range"
        );

        decoder.reset();
        let again = decoder
            .decode(&units[0])
            .expect("the key frame decodes again");
        assert_eq!(
            again.map(|picture| picture.colour()),
            Some(Colour::from_stream(1, true))
        );
        // The picture that follows that key frame, after a reset between them.
        decoder.reset();
        assert_eq!(
            decoder.decode(&units[1]).err(),
            Some(DecodeError::NeedsKeyFrame),
            "the stream before the reset is forgotten"
        );
    }
}
