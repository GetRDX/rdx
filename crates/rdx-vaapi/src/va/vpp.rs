//! Zero-copy VA-API Video Post-Processing (VPP) converter: imports a Wayland/DRM PRIME DMA-BUF
//! BGRA/BGRX surface via `VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2` and runs hardware CSC + scaling
//! + optional vertical mirror directly into an encoder's NV12 input surface.

use super::display::Va;
use super::ffi::*;
use crate::error::Error;
use crate::nv12::Matrix;
use std::ffi::c_void;
use std::os::fd::RawFd;
use std::ptr;

/// A borrowed Linux DRM PRIME DMA-BUF frame (BGRA/BGRX) for zero-copy VPP conversion.
#[derive(Clone, Copy, Debug)]
pub struct DmabufInput {
    pub fd: RawFd,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
    pub drm_fourcc: u32,
    pub modifier: u64,
    pub y_invert: bool,
}

/// Maps DRM BGRA/XRGB fourccs to VA-API fourcc constants.
fn va_fourcc_for_drm(drm_fourcc: u32) -> Option<u32> {
    // DRM_FORMAT_ARGB8888 = 'AR24' = 0x3432_5241 -> memory order B,G,R,A = VA_FOURCC_BGRA
    // DRM_FORMAT_XRGB8888 = 'XR24' = 0x3432_5258 -> memory order B,G,R,X = VA_FOURCC_BGRX
    const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
    const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
    match drm_fourcc {
        DRM_FORMAT_ARGB8888 => Some(VA_FOURCC_BGRA),
        DRM_FORMAT_XRGB8888 => Some(VA_FOURCC_BGRX),
        _ => None,
    }
}

/// RAII guard for a temporarily imported DMA-BUF `VASurfaceID`.
struct ImportedSurface {
    va: Va,
    id: VASurfaceID,
}

impl Drop for ImportedSurface {
    fn drop(&mut self) {
        if self.id != VA_INVALID_SURFACE {
            // SAFETY: surface created on `self.va` via `vaCreateSurfaces` and destroyed once.
            unsafe { (self.va.lib.destroy_surfaces)(self.va.dpy, &mut self.id, 1) };
        }
    }
}

/// Persistent VA-API VideoProc config + context used to convert DMA-BUF RGB frames directly into
/// an encoder's NV12 input surface on the GPU.
pub(crate) struct VppConverter {
    va: Va,
    config: VAConfigID,
    context: VAContextID,
}

impl VppConverter {
    /// Opens a `VA_PROFILE_NONE` + `VA_ENTRYPOINT_VIDEO_PROC` VPP pipeline on `va`.
    pub(crate) fn open(va: Va) -> Result<Self, Error> {
        let mut config = VA_INVALID_ID;
        // SAFETY: initialized display; VideoProc takes no mandatory config attributes.
        let status = unsafe {
            (va.lib.create_config)(
                va.dpy,
                VA_PROFILE_NONE,
                VA_ENTRYPOINT_VIDEO_PROC,
                ptr::null_mut(),
                0,
                &mut config,
            )
        };
        va.check(status, "vaCreateConfig(VideoProc)")?;
        let mut context = VA_INVALID_ID;
        // SAFETY: valid VideoProc config; width/height 0 allows dynamic surface sizes.
        let status = unsafe {
            (va.lib.create_context)(va.dpy, config, 0, 0, 0, ptr::null_mut(), 0, &mut context)
        };
        if status != VA_STATUS_SUCCESS {
            // SAFETY: config created above.
            unsafe { (va.lib.destroy_config)(va.dpy, config) };
            va.check(status, "vaCreateContext(VideoProc)")?;
        }
        Ok(Self {
            va,
            config,
            context,
        })
    }

    /// Imports `input` as a DRM PRIME 2 RGB32 surface and converts/scales it into `dst_surface`
    /// (`dst_width` x `dst_height` NV12) on the GPU.
    pub(crate) fn convert(
        &self,
        input: &DmabufInput,
        dst_surface: VASurfaceID,
        dst_width: u32,
        dst_height: u32,
        matrix: Matrix,
    ) -> Result<(), Error> {
        let va_fourcc = va_fourcc_for_drm(input.drm_fourcc)
            .ok_or(Error::Invalid("unsupported DMA-BUF pixel format for VPP"))?;
        if input.fd < 0
            || input.width == 0
            || input.height == 0
            || dst_width == 0
            || dst_height == 0
        {
            return Err(Error::Invalid("invalid DMA-BUF dimensions or fd"));
        }
        let size = input
            .offset
            .checked_add(
                input
                    .stride
                    .checked_mul(input.height)
                    .ok_or(Error::Invalid("DMA-BUF size overflow"))?,
            )
            .ok_or(Error::Invalid("DMA-BUF size overflow"))?;

        let mut prime_desc: VADRMPRIMESurfaceDescriptor = zeroed();
        prime_desc.fourcc = va_fourcc;
        prime_desc.width = input.width;
        prime_desc.height = input.height;
        prime_desc.num_objects = 1;
        prime_desc.objects[0] = VADRMPRIMESurfaceDescriptorObject {
            fd: input.fd,
            size,
            drm_format_modifier: input.modifier,
        };
        prime_desc.num_layers = 1;
        prime_desc.layers[0] = VADRMPRIMESurfaceDescriptorLayer {
            drm_format: input.drm_fourcc,
            num_planes: 1,
            object_index: [0; 4],
            offset: [input.offset, 0, 0, 0],
            pitch: [input.stride, 0, 0, 0],
        };

        let mut attribs = [
            VASurfaceAttrib {
                type_: VA_SURFACE_ATTRIB_MEMORY_TYPE,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VAGenericValue {
                    type_: VA_GENERIC_VALUE_TYPE_INTEGER,
                    value: VAGenericValueData {
                        i: VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 as i32,
                    },
                },
            },
            VASurfaceAttrib {
                type_: VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VAGenericValue {
                    type_: VA_GENERIC_VALUE_TYPE_POINTER,
                    value: VAGenericValueData {
                        p: ptr::from_mut(&mut prime_desc).cast::<c_void>(),
                    },
                },
            },
        ];

        let mut src_id = VA_INVALID_SURFACE;
        // SAFETY: `prime_desc` and `attribs` remain live through `vaCreateSurfaces`; libva
        // imports/dups the DRM PRIME fd without taking ownership of `input.fd`.
        let status = unsafe {
            (self.va.lib.create_surfaces)(
                self.va.dpy,
                VA_RT_FORMAT_RGB32,
                input.width,
                input.height,
                &mut src_id,
                1,
                attribs.as_mut_ptr().cast::<c_void>(),
                attribs.len() as u32,
            )
        };
        self.va.check(status, "vaCreateSurfaces(DRM_PRIME_2)")?;
        let src_surface = ImportedSurface {
            va: self.va,
            id: src_id,
        };

        let src_rect = VARectangle {
            x: 0,
            y: 0,
            width: u16::try_from(input.width).map_err(|_| Error::Invalid("DMA-BUF width > u16"))?,
            height: u16::try_from(input.height)
                .map_err(|_| Error::Invalid("DMA-BUF height > u16"))?,
        };
        let dst_rect = VARectangle {
            x: 0,
            y: 0,
            width: u16::try_from(dst_width).map_err(|_| Error::Invalid("target width > u16"))?,
            height: u16::try_from(dst_height).map_err(|_| Error::Invalid("target height > u16"))?,
        };

        let mut param: VAProcPipelineParameterBuffer = zeroed();
        param.surface = src_surface.id;
        param.surface_region = &src_rect;
        param.surface_color_standard = VA_PROC_COLOR_STANDARD_NONE;
        param.output_region = &dst_rect;
        param.output_background_color = 0xff00_0000;
        param.output_color_standard = match matrix {
            Matrix::Bt709 => VA_PROC_COLOR_STANDARD_BT709,
            Matrix::Bt601 => VA_PROC_COLOR_STANDARD_BT601,
        };
        param.filter_flags = if input.width != dst_width || input.height != dst_height {
            VA_FILTER_SCALING_HQ
        } else {
            VA_FILTER_SCALING_DEFAULT
        };
        param.mirror_state = if input.y_invert {
            VA_MIRROR_VERTICAL
        } else {
            VA_MIRROR_NONE
        };

        let param_buf =
            self.va
                .buffer(self.context, VA_PROC_PIPELINE_PARAMETER_BUFFER_TYPE, &param)?;
        let mut buf_id = param_buf.id;
        // SAFETY: `self.context`, `dst_surface`, `src_surface`, and `param_buf` all belong to
        // `self.va`, and `src_rect`/`dst_rect` remain live across `vaRenderPicture` + `vaEndPicture`.
        unsafe {
            let status = (self.va.lib.begin_picture)(self.va.dpy, self.context, dst_surface);
            self.va.check(status, "vaBeginPicture(VPP)")?;
            let render = (self.va.lib.render_picture)(self.va.dpy, self.context, &mut buf_id, 1);
            let end = (self.va.lib.end_picture)(self.va.dpy, self.context);
            self.va.check(render, "vaRenderPicture(VPP)")?;
            self.va.check(end, "vaEndPicture(VPP)")?;
            let status = (self.va.lib.sync_surface)(self.va.dpy, dst_surface);
            self.va.check(status, "vaSyncSurface(VPP)")?;
        }
        drop(param_buf);
        drop(src_surface);
        Ok(())
    }
}

impl Drop for VppConverter {
    fn drop(&mut self) {
        // SAFETY: context and config created on `self.va`, destroyed in reverse order.
        unsafe {
            if self.context != VA_INVALID_ID {
                (self.va.lib.destroy_context)(self.va.dpy, self.context);
            }
            if self.config != VA_INVALID_ID {
                (self.va.lib.destroy_config)(self.va.dpy, self.config);
            }
        }
    }
}
