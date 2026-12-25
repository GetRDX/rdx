//! Linux: the openh264 the user installed through their OS, opened at run time
//! (`rdx-openh264`), as the Linux app decodes with it.

use super::{i420_to_rgba, Colour, Decoded, I420};

pub(super) struct Backend {
    decoder: rdx_openh264::Decoder,
}

impl Backend {
    pub(super) fn new() -> Result<Self, String> {
        Ok(Self {
            decoder: rdx_openh264::Decoder::open()?,
        })
    }

    pub(super) fn decode(
        &mut self,
        frame_id: u32,
        data: &[u8],
        _units: &[&[u8]],
        colour: Colour,
        wants_rgba: bool,
    ) -> Result<Vec<Decoded>, ()> {
        let Some(picture) = self.decoder.decode(data).map_err(|_| ())? else {
            return Ok(Vec::new());
        };
        let rgba = if wants_rgba {
            let planes = I420 {
                width: picture.width,
                height: picture.height,
                y: (picture.y.bytes, picture.y.stride),
                cb: (picture.cb.bytes, picture.cb.stride),
                cr: (picture.cr.bytes, picture.cr.stride),
            };
            Some(i420_to_rgba(&planes, colour).ok_or(())?)
        } else {
            None
        };
        Ok(vec![Decoded {
            frame_id,
            width: picture.width,
            height: picture.height,
            rgba,
        }])
    }
}
