//! A guest window's JPEG picture: the core's BGRA pixels on a composition surface of the
//! picture's own size, drawn once with Direct2D, which the visual scales to where the picture
//! stands, as the presenter's swap chain is scaled.
//!
//! The visual stands on the chrome's visual of the window's tree, above the presenter's, and
//! is made transparent while the video is the picture. Window thread.

use windows::core::Result;
use windows::Win32::Foundation::{E_FAIL, POINT};
use windows::Win32::Graphics::Direct3D11::{ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX};
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionDevice, IDCompositionEffectGroup, IDCompositionScaleTransform,
    IDCompositionSurface, IDCompositionVisual, DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM};

use rdx_viewer_core::facade::GuestPicture;

use crate::chrome::win::session::Surfaces;
use crate::window::layout::{Placement, Size};

const BYTES_PER_PIXEL: usize = 4;

pub struct PictureVisual {
    device: IDCompositionDevice,
    frame: IDCompositionVisual,
    visual: IDCompositionVisual,
    scale: IDCompositionScaleTransform,
    opacity: IDCompositionEffectGroup,
    context: Option<ID3D11DeviceContext>,
    surface: Option<(IDCompositionSurface, Size)>,
}

impl PictureVisual {
    pub fn new(surfaces: Surfaces<'_>) -> Result<PictureVisual> {
        unsafe {
            let device = surfaces.device.clone();
            let frame = device.CreateVisual()?;
            let visual = device.CreateVisual()?;
            let scale = device.CreateScaleTransform()?;
            let opacity = device.CreateEffectGroup()?;
            frame.SetEffect(&opacity)?;
            visual.SetTransform(&scale)?;
            visual.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;
            frame.AddVisual(&visual, false, None::<&IDCompositionVisual>)?;
            surfaces
                .parent
                .AddVisual(&frame, false, None::<&IDCompositionVisual>)?;
            Ok(PictureVisual {
                device,
                frame,
                visual,
                scale,
                opacity,
                context: None,
                surface: None,
            })
        }
    }

    pub fn draw(&mut self, picture: &GuestPicture) -> Result<Option<Size>> {
        let size = Size {
            width: u32::from(picture.width),
            height: u32::from(picture.height),
        };
        let pixels = usize::from(picture.width) * usize::from(picture.height);
        if pixels == 0 || picture.bgra.len() != pixels * BYTES_PER_PIXEL {
            return Ok(None);
        }
        let surface = self.surface_of(size)?;
        let mut offset = POINT::default();
        let texture: ID3D11Texture2D = unsafe { surface.BeginDraw(None, &mut offset)? };
        let drawn = self.upload(&texture, offset, picture, size);
        drop(texture);
        let ended = unsafe { surface.EndDraw() };
        drawn.and(ended).map(|()| Some(size))
    }

    pub fn place(&self, placement: Placement) -> Result<()> {
        unsafe {
            self.frame.SetOffsetX2(placement.x)?;
            self.frame.SetOffsetY2(placement.y)?;
            self.scale.SetScaleX2(placement.scale_x)?;
            self.scale.SetScaleY2(placement.scale_y)
        }
    }

    pub fn set_shown(&self, is_shown: bool) -> Result<()> {
        unsafe { self.opacity.SetOpacity2(if is_shown { 1.0 } else { 0.0 }) }
    }

    fn surface_of(&mut self, size: Size) -> Result<IDCompositionSurface> {
        if let Some((surface, made)) = &self.surface {
            if *made == size {
                return Ok(surface.clone());
            }
        }
        let surface = unsafe {
            let surface = self.device.CreateSurface(
                size.width,
                size.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_IGNORE,
            )?;
            self.visual.SetContent(&surface)?;
            surface
        };
        self.surface = Some((surface.clone(), size));
        Ok(surface)
    }

    fn upload(
        &mut self,
        texture: &ID3D11Texture2D,
        offset: POINT,
        picture: &GuestPicture,
        size: Size,
    ) -> Result<()> {
        let context = match &self.context {
            Some(context) => context.clone(),
            None => {
                let d3d = unsafe { texture.GetDevice()? };
                let context = unsafe { d3d.GetImmediateContext()? };
                self.context = Some(context.clone());
                context
            }
        };
        let left = u32::try_from(offset.x).map_err(|_| E_FAIL)?;
        let top = u32::try_from(offset.y).map_err(|_| E_FAIL)?;
        let right = left.checked_add(size.width).ok_or(E_FAIL)?;
        let bottom = top.checked_add(size.height).ok_or(E_FAIL)?;
        let dst_box = D3D11_BOX {
            left,
            top,
            front: 0,
            right,
            bottom,
            back: 1,
        };
        let pitch = size.width * BYTES_PER_PIXEL as u32;
        unsafe {
            context.UpdateSubresource(
                texture,
                0,
                Some(&dst_box),
                picture.bgra.as_ptr().cast(),
                pitch,
                0,
            );
        }
        Ok(())
    }
}
