//! Multi-codec GPU decode through VA-API (`rdx-vaapi`, `docs/linux-vaapi.md`): H.264, HEVC
//! Main, and AV1 Profile 0 probed from the active driver at runtime. When the presenter's EGL
//! context supports DMA-BUF import, surfaces are exported zero-copy via `vaExportSurfaceHandle`
//! with automatic fallback to CPU NV12 readback.

use std::sync::Arc;

use crate::colour::Colour;
use crate::decode::{DecodeError, DmabufFrame, DmabufPlane, Nv12Pool, Picture, VideoDecoder};
use rdx_vaapi::{Codec, DecodedPicture, Decoder, Error, StreamError};
use rdx_viewer_core::frame_sink::{
    RDX_FRAME_CODEC_AV1, RDX_FRAME_CODEC_H264, RDX_FRAME_CODEC_HEVC,
};

pub struct VaapiDecoder {
    decoder: Decoder,
    dmabuf_output: bool,
    pool: Arc<Nv12Pool>,
}

impl VaapiDecoder {
    /// Opens the first render node whose driver decodes H.264 (also probing HEVC and AV1 on that
    /// device). Err says why not, for the log.
    pub fn open() -> Result<VaapiDecoder, String> {
        Decoder::open()
            .map(|decoder| VaapiDecoder {
                decoder,
                dmabuf_output: false,
                pool: Arc::new(Nv12Pool::default()),
            })
            .map_err(|error| error.to_string())
    }
}

fn codec_bit(codec: Codec) -> u32 {
    let id = match codec {
        Codec::H264 => RDX_FRAME_CODEC_H264,
        Codec::Hevc => RDX_FRAME_CODEC_HEVC,
        Codec::Av1 => RDX_FRAME_CODEC_AV1,
    };
    1u32 << (id - 1)
}

fn vaapi_codec(wire_codec: u16) -> Option<Codec> {
    match u32::from(wire_codec) {
        RDX_FRAME_CODEC_H264 => Some(Codec::H264),
        RDX_FRAME_CODEC_HEVC => Some(Codec::Hevc),
        RDX_FRAME_CODEC_AV1 => Some(Codec::Av1),
        _ => None,
    }
}

fn map_error(error: Error) -> DecodeError {
    match error {
        Error::Stream(StreamError::NeedsKeyFrame(_)) => DecodeError::NeedsKeyFrame,
        // What another decoder may take: the window goes on in openh264 (`Fallback`).
        Error::Stream(StreamError::Unsupported(_)) => DecodeError::Unsupported,
        Error::Va { .. } | Error::Driver(_) | Error::Unavailable(_) => DecodeError::Device,
        Error::Invalid(_) => DecodeError::Failed,
    }
}

fn map_plane(plane: rdx_vaapi::DmabufPlane) -> DmabufPlane {
    DmabufPlane {
        object_index: plane.object_index,
        drm_format: plane.drm_format,
        offset: plane.offset,
        pitch: plane.pitch,
        modifier: plane.modifier,
    }
}

fn cpu_picture(picture: rdx_vaapi::Nv12Picture, pool: &Arc<Nv12Pool>) -> Picture {
    Picture::cpu_pooled(
        picture.width,
        picture.height,
        picture.data,
        Colour::from_stream(picture.colour.matrix, picture.colour.full_range),
        Arc::clone(pool),
    )
}

impl VideoDecoder for VaapiDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture>, DecodeError> {
        let pool = &self.pool;
        if self.dmabuf_output {
            return match self
                .decoder
                .decode_dmabuf_with_buffer(access_unit, |needed| pool.take(needed))
            {
                Ok(Some(DecodedPicture::Dmabuf(picture))) => {
                    Ok(Some(Picture::Dmabuf(DmabufFrame {
                        session_id: picture.session_id,
                        surface_slot: picture.surface_slot,
                        width: picture.width,
                        height: picture.height,
                        coded_width: picture.coded_width,
                        coded_height: picture.coded_height,
                        crop_left: picture.crop_left,
                        crop_top: picture.crop_top,
                        objects: picture.objects,
                        luma: map_plane(picture.luma),
                        chroma: map_plane(picture.chroma),
                        colour: Colour::from_stream(
                            picture.colour.matrix,
                            picture.colour.full_range,
                        ),
                        lease: picture.lease,
                    })))
                }
                Ok(Some(DecodedPicture::Cpu(picture))) => Ok(Some(cpu_picture(picture, pool))),
                Ok(None) => Ok(None),
                Err(error) => Err(map_error(error)),
            };
        }
        match self
            .decoder
            .decode_with_buffer(access_unit, |needed| pool.take(needed))
        {
            Ok(picture) => Ok(picture.map(|pic| cpu_picture(pic, pool))),
            Err(error) => Err(map_error(error)),
        }
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }

    fn supported_codecs(&self) -> u32 {
        self.decoder
            .supported_codecs()
            .into_iter()
            .fold(0u32, |mask, codec| mask | codec_bit(codec))
    }

    fn set_codec(&mut self, codec: u16) -> bool {
        let Some(va_codec) = vaapi_codec(codec) else {
            return false;
        };
        self.decoder.set_codec(va_codec)
    }

    fn set_dmabuf_output(&mut self, enabled: bool) {
        self.dmabuf_output = enabled;
    }
}
