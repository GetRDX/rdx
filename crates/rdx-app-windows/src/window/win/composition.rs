//! The window's composition tree.
//!
//! ```text
//! root
//! ├── frame     offset to where the picture stands in the client area
//! │   └── video scaled to the picture's rectangle; the presenter's swap chain is its content
//! └── chrome    above the picture: the pill, the popover, the toast, the card and the
//!               statistics each put a visual of their own on it
//! ```
//!
//! The offset and the scale are on two visuals so that neither depends on the order in
//! which one visual would apply them. The presenter never moves, sizes or removes `video`.
//! The tree keeps `chrome` for whoever draws on it, and the Direct3D device its surfaces
//! need: a composition device made with none cannot make a surface.

use std::ffi::c_void;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::{E_FAIL, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionScaleTransform,
    IDCompositionTarget, IDCompositionVisual, DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

use crate::chrome::win::session::Surfaces;
use crate::window::layout::Placement;

/// A composition device, with the Direct3D device it was made on, which the surfaces of the
/// chrome are drawn on: a composition device made with none cannot make a surface.
pub struct Composition {
    pub device: IDCompositionDevice,
    /// Held for as long as the device is.
    _d3d: ID3D11Device,
}

impl Composition {
    pub fn new() -> Result<Composition> {
        let d3d = direct3d_device()?;
        let dxgi: IDXGIDevice = d3d.cast()?;
        // SAFETY: creates a composition device on a live DXGI device.
        let device: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi)? };
        Ok(Composition { device, _d3d: d3d })
    }
}

pub struct Tree {
    device: IDCompositionDevice,
    /// Held for as long as the window shows the tree.
    _composition: Composition,
    /// Held for as long as the window shows the tree.
    _target: IDCompositionTarget,
    _root: IDCompositionVisual,
    frame: IDCompositionVisual,
    video: IDCompositionVisual,
    chrome: IDCompositionVisual,
    scale: IDCompositionScaleTransform,
}

/// A Direct3D device that Direct2D can draw on: the hardware's, or failing that the
/// software rasteriser's.
pub(crate) fn direct3d_device() -> Result<ID3D11Device> {
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        // SAFETY: creates a device and nothing else; the out parameter is a live local.
        let made = unsafe {
            D3D11CreateDevice(
                None::<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>,
                driver,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        if made.is_ok() {
            if let Some(device) = device {
                return Ok(device);
            }
        }
    }
    Err(E_FAIL.into())
}

impl Tree {
    /// Window thread.
    pub fn new(hwnd: HWND) -> Result<Tree> {
        let composition = Composition::new()?;
        let device = composition.device.clone();
        // SAFETY: plain DirectComposition calls on objects made here, on the window's
        // thread; every argument is a live object or a window of this thread.
        unsafe {
            let target = device.CreateTargetForHwnd(hwnd, true)?;
            let root = device.CreateVisual()?;
            let frame = device.CreateVisual()?;
            let video = device.CreateVisual()?;
            let chrome = device.CreateVisual()?;
            let scale = device.CreateScaleTransform()?;
            video.SetTransform(&scale)?;
            // A picture that is not shown pixel for pixel is smoothed, not doubled.
            video.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;
            frame.AddVisual(&video, false, None::<&IDCompositionVisual>)?;
            root.AddVisual(&frame, false, None::<&IDCompositionVisual>)?;
            root.AddVisual(&chrome, true, &frame)?;
            target.SetRoot(&root)?;
            device.Commit()?;
            Ok(Tree {
                device,
                _composition: composition,
                _target: target,
                _root: root,
                frame,
                video,
                chrome,
                scale,
            })
        }
    }

    /// Commits pending DirectComposition changes and reports whether the composition device
    /// is still healthy (`Err` after a GPU TDR / device loss).
    pub fn commit(&self) -> Result<()> {
        // SAFETY: commits this tree's composition device, on the window's thread.
        unsafe { self.device.Commit() }
    }

    /// Puts the picture where `placement` says, and commits.
    pub fn place(&self, placement: Placement) -> Result<()> {
        // SAFETY: property writes on this tree's own objects, on the window's thread.
        unsafe {
            self.frame.SetOffsetX2(placement.x)?;
            self.frame.SetOffsetY2(placement.y)?;
            self.scale.SetScaleX2(placement.scale_x)?;
            self.scale.SetScaleY2(placement.scale_y)?;
            self.device.Commit()
        }
    }

    /// The device as the presenter's display takes it: an `IDCompositionDevice`.
    pub fn device_pointer(&self) -> *mut c_void {
        self.device.as_raw()
    }

    /// The visual the presenter draws on: an `IDCompositionVisual`.
    pub fn video_pointer(&self) -> *mut c_void {
        self.video.as_raw()
    }

    /// What the chrome draws on: the device that makes its visuals and surfaces, and the
    /// visual above the picture that they go on.
    pub fn surfaces(&self) -> Surfaces<'_> {
        Surfaces {
            device: &self.device,
            parent: &self.chrome,
        }
    }
}
