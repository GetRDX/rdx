//! A visual with a surface of its own, drawn by the kit's painter.
//!
//! Each part of the chrome (the pill, a popover, the toast, a card, the statistics) is one
//! of these. The surface has an alpha channel, so a part is a rounded shape with a shadow
//! over the picture; it covers the part's rectangle and the room its shadow needs, and
//! nothing more. The kit's operations are in the window's coordinates, so drawing a part
//! moves them by where its surface starts.

use windows::core::Result;
use windows::Win32::Foundation::POINT;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionDevice, IDCompositionEffectGroup, IDCompositionSurface, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use rdx_app_windows::kit::win::{Host, Painter};
use rdx_app_windows::kit::{ControlId, DrawOp, PxRect};

/// What draws every part: one Direct2D factory and one painter for the window.
pub struct Renderer {
    d2d: ID2D1Factory,
    pub painter: Painter,
}

impl Renderer {
    pub fn new() -> Result<Renderer> {
        // SAFETY: creates a single-threaded factory, used on this thread alone.
        let d2d =
            unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        Ok(Renderer {
            d2d,
            painter: Painter::new()?,
        })
    }
}

impl Renderer {
    /// A target on a window's own client area, for a window that paints itself (a guest
    /// link's question), as big as its client area is now.
    pub fn window_target(&self, hwnd: HWND) -> Result<ID2D1HwndRenderTarget> {
        let mut client = RECT::default();
        // SAFETY: `client` is a live local and `hwnd` is the caller's window.
        unsafe { GetClientRect(hwnd, &mut client)? };
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            // Premultiplied, so that what a window leaves transparent shows the system's
            // backdrop where it extended it into the client area (see `kit::win::backdrop`);
            // elsewhere the system shows the pixels as opaque.
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // Drawing is in pixels: the kit has already applied the window's scale.
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: Default::default(),
        };
        let window = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U {
                width: u32::try_from(client.right - client.left)
                    .unwrap_or(1)
                    .max(1),
                height: u32::try_from(client.bottom - client.top)
                    .unwrap_or(1)
                    .max(1),
            },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        // SAFETY: both property structs are live locals.
        unsafe { self.d2d.CreateHwndRenderTarget(&properties, &window) }
    }
}

/// One part's visual and the surface it shows.
pub struct PartVisual {
    visual: IDCompositionVisual,
    /// The visual's opacity. The window's composition device is the first version's, whose
    /// visuals answer to no later visual interface (`IDCompositionVisual3::SetOpacity` is
    /// refused with E_NOINTERFACE), so opacity is the first version's: an effect group.
    opacity: IDCompositionEffectGroup,
    surface: Option<(IDCompositionSurface, u32, u32)>,
    /// Where the visual stands, in client pixels: the top left of its surface.
    origin: (i32, i32),
    /// What the surface shows now, and where it stands, so that a draw of the same is not
    /// done again.
    drawn: Option<(Vec<DrawOp>, PxRect, i32)>,
    shown: Option<(f32, f32, f32)>,
}

impl PartVisual {
    /// A visual on top of the others under `parent`, which shows nothing yet.
    pub fn new(device: &IDCompositionDevice, parent: &IDCompositionVisual) -> Result<PartVisual> {
        // SAFETY: plain DirectComposition calls on live objects of this thread.
        unsafe {
            let visual = device.CreateVisual()?;
            let opacity = device.CreateEffectGroup()?;
            opacity.SetOpacity2(0.0)?;
            visual.SetEffect(&opacity)?;
            // With no sibling named, `false` puts the visual above every sibling and `true`
            // below them all: a part made later stands above those made before it.
            parent.AddVisual(&visual, false, None::<&IDCompositionVisual>)?;
            Ok(PartVisual {
                visual,
                opacity,
                surface: None,
                origin: (0, 0),
                drawn: None,
                shown: None,
            })
        }
    }

    /// Draws `control` and what is under it on a surface that covers `rect` and `margin`
    /// pixels around it, and stands it there. The surface is made again when its size
    /// changed.
    pub fn paint(
        &mut self,
        device: &IDCompositionDevice,
        renderer: &Renderer,
        host: &Host,
        control: ControlId,
        rect: PxRect,
        margin: i32,
    ) -> Result<bool> {
        let ops = host.subtree_ops(control);
        let is_same = self.surface.is_some()
            && self
                .drawn
                .as_ref()
                .is_some_and(|(shown, at, by)| *shown == ops && *at == rect && *by == margin);
        if is_same {
            return Ok(false);
        }
        let width = u32::try_from(rect.width() + 2 * margin).unwrap_or(1).max(1);
        let height = u32::try_from(rect.height() + 2 * margin)
            .unwrap_or(1)
            .max(1);
        self.origin = (rect.left - margin, rect.top - margin);
        let is_new = !matches!(self.surface, Some((_, w, h)) if (w, h) == (width, height));
        if is_new {
            // SAFETY: makes a surface of a size and format DirectComposition takes.
            let surface = unsafe {
                device.CreateSurface(
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_ALPHA_MODE_PREMULTIPLIED,
                )?
            };
            // SAFETY: the surface was just made, for this visual.
            unsafe { self.visual.SetContent(&surface)? };
            self.surface = Some((surface, width, height));
        }
        let Some((surface, ..)) = &self.surface else {
            return Ok(false);
        };
        let mut offset = POINT::default();
        // SAFETY: the whole surface is drawn; the update is ended below, whatever happens.
        let dxgi: IDXGISurface = unsafe { surface.BeginDraw(None, &mut offset)? };
        let drawn = draw(renderer, host, control, &dxgi, offset, self.origin);
        // SAFETY: ends the update begun above.
        let ended = unsafe { surface.EndDraw() };
        let result = drawn.and(ended);
        if result.is_ok() {
            self.drawn = Some((ops, rect, margin));
        }
        result.map(|()| true)
    }

    /// Lets go of the surface of a part that is gone, which would otherwise hold its pixels
    /// for as long as the window lives.
    pub fn release(&mut self) -> Result<bool> {
        self.drawn = None;
        if self.surface.take().is_none() {
            return Ok(false);
        }
        // SAFETY: takes the content off this visual, on the window's thread.
        unsafe { self.visual.SetContent(None::<&windows::core::IUnknown>)? };
        Ok(true)
    }

    /// Where the visual stands, how opaque it is and how far it is moved down from there: a
    /// part that slides in is above its place.
    pub fn show(&mut self, opacity: f32, slide_px: f32) -> Result<bool> {
        let offset_x = self.origin.0 as f32;
        let offset_y = self.origin.1 as f32 - slide_px;
        let next = (offset_x, offset_y, opacity);
        if self.shown == Some(next) {
            return Ok(false);
        }
        // SAFETY: property writes on this visual, on the window's thread.
        unsafe {
            self.visual.SetOffsetX2(offset_x)?;
            self.visual.SetOffsetY2(offset_y)?;
            self.opacity.SetOpacity2(opacity)?;
        }
        self.shown = Some(next);
        Ok(true)
    }
}

/// Draws one control's subtree on the surface that `begin_draw` gave.
pub(super) fn draw(
    renderer: &Renderer,
    host: &Host,
    control: ControlId,
    dxgi: &IDXGISurface,
    offset: POINT,
    origin: (i32, i32),
) -> Result<()> {
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        // The kit has applied the window's scale to what it draws.
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: Default::default(),
    };
    // SAFETY: a render target over a surface that is being drawn on; drawn and ended here.
    unsafe {
        let target = renderer
            .d2d
            .CreateDxgiSurfaceRenderTarget(dxgi, &properties)?;
        // Cleartype needs an opaque background.
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.BeginDraw();
        target.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
        let painted = host.paint_subtree(
            &renderer.painter,
            &target,
            control,
            (origin.0 - offset.x, origin.1 - offset.y),
        );
        let ended = target.EndDraw(None, None);
        painted.and(ended)
    }
}
