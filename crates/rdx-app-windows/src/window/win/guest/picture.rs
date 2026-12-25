//! A guest window's JPEG picture: the core's BGRA pixels on a composition surface of the
//! picture's own size, drawn once with Direct2D, which the visual scales to where the picture
//! stands, as the presenter's swap chain is scaled.
//!
//! The visual stands on the chrome's visual of the window's tree, above the presenter's, and
//! is made transparent while the video is the picture. Window thread.

use windows::core::Result;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_BITMAP_PROPERTIES, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
};
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionDevice, IDCompositionEffectGroup, IDCompositionScaleTransform,
    IDCompositionSurface, IDCompositionVisual, DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM};
use windows::Win32::Graphics::Dxgi::IDXGISurface;

use rdx_viewer_core::facade::GuestPicture;

use crate::chrome::win::session::Surfaces;
use crate::window::layout::{Placement, Size};

/// Four bytes a pixel: blue, green, red and an alpha of 255.
const BYTES_PER_PIXEL: usize = 4;

pub struct PictureVisual {
    device: IDCompositionDevice,
    /// Parent visual holding the unscaled offset and opacity so letterbox/pillarbox offsets
    /// are never multiplied by `scale` (matching `composition::Tree`).
    frame: IDCompositionVisual,
    /// Child visual holding the scale transform and JPEG surface content.
    visual: IDCompositionVisual,
    scale: IDCompositionScaleTransform,
    /// The first version's visuals have no opacity of their own (`PartVisual` says why).
    opacity: IDCompositionEffectGroup,
    d2d: ID2D1Factory,
    surface: Option<(IDCompositionSurface, Size)>,
}

impl PictureVisual {
    /// A visual above the others on `surfaces`' parent, which shows nothing yet.
    pub fn new(surfaces: Surfaces<'_>) -> Result<PictureVisual> {
        // SAFETY: creates a single-threaded factory, used on this thread alone.
        let d2d =
            unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        // SAFETY: plain DirectComposition calls on live objects of this thread.
        unsafe {
            let device = surfaces.device.clone();
            let frame = device.CreateVisual()?;
            let visual = device.CreateVisual()?;
            let scale = device.CreateScaleTransform()?;
            let opacity = device.CreateEffectGroup()?;
            frame.SetEffect(&opacity)?;
            visual.SetTransform(&scale)?;
            // A picture that is not shown pixel for pixel is smoothed, as the video is.
            visual.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;
            frame.AddVisual(&visual, false, None::<&IDCompositionVisual>)?;
            // With no sibling named, `false` puts the visual above every sibling.
            surfaces
                .parent
                .AddVisual(&frame, false, None::<&IDCompositionVisual>)?;
            Ok(PictureVisual {
                device,
                frame,
                visual,
                scale,
                opacity,
                d2d,
                surface: None,
            })
        }
    }

    /// Draws `picture`, on a surface made again when its size changed. The size drawn, or None
    /// for a picture whose bytes are not its size, which is not drawn: the core never gives
    /// one, and a short buffer must not be read.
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
        // SAFETY: the whole surface is drawn; the update is ended below, whatever happens.
        let dxgi: IDXGISurface = unsafe { surface.BeginDraw(None, &mut offset)? };
        let drawn = self.paint(&dxgi, offset, picture, size);
        // SAFETY: ends the update begun above.
        let ended = unsafe { surface.EndDraw() };
        drawn.and(ended).map(|()| Some(size))
    }

    /// Stands the picture where `placement` says. The caller commits.
    pub fn place(&self, placement: Placement) -> Result<()> {
        // SAFETY: property writes on this visual's own objects, on the window's thread.
        // Offset goes on `frame` and scale on its child `visual` so offsets are not scaled.
        unsafe {
            self.frame.SetOffsetX2(placement.x)?;
            self.frame.SetOffsetY2(placement.y)?;
            self.scale.SetScaleX2(placement.scale_x)?;
            self.scale.SetScaleY2(placement.scale_y)
        }
    }

    /// Shows the picture, or makes it transparent while the video is the picture. The caller
    /// commits.
    pub fn set_shown(&self, is_shown: bool) -> Result<()> {
        // SAFETY: a property write on this visual's effect, on the window's thread.
        unsafe { self.opacity.SetOpacity2(if is_shown { 1.0 } else { 0.0 }) }
    }

    fn surface_of(&mut self, size: Size) -> Result<IDCompositionSurface> {
        if let Some((surface, made)) = &self.surface {
            if *made == size {
                return Ok(surface.clone());
            }
        }
        // SAFETY: makes an opaque surface of a size and format DirectComposition takes, and
        // shows it on this visual.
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

    /// Copies the pixels onto the surface that `BeginDraw` gave, at `offset`, one for one.
    fn paint(
        &self,
        dxgi: &IDXGISurface,
        offset: POINT,
        picture: &GuestPicture,
        size: Size,
    ) -> Result<()> {
        let format = D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        };
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: format,
            // One pixel of the picture is one of the surface.
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: Default::default(),
        };
        let bitmap = D2D1_BITMAP_PROPERTIES {
            pixelFormat: format,
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let pitch = size.width * BYTES_PER_PIXEL as u32;
        let target_rect = D2D_RECT_F {
            left: offset.x as f32,
            top: offset.y as f32,
            right: (offset.x as f32) + size.width as f32,
            bottom: (offset.y as f32) + size.height as f32,
        };
        // SAFETY: a render target over the surface being drawn, drawn and ended here; the
        // bitmap is made from the picture's bytes, whose length was checked against its size,
        // and copies them before the call returns.
        unsafe {
            let target = self.d2d.CreateDxgiSurfaceRenderTarget(dxgi, &properties)?;
            let pixels = target.CreateBitmap(
                D2D_SIZE_U {
                    width: size.width,
                    height: size.height,
                },
                Some(picture.bgra.as_ptr().cast()),
                pitch,
                &bitmap,
            )?;
            target.BeginDraw();
            target.DrawBitmap(
                &pixels,
                Some(&target_rect),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
            );
            target.EndDraw(None, None)
        }
    }
}
