//! A Linux host's desktop on Wayland:
//! - wlroots compositors (labwc, sway, Wayfire, Hyprland and Raspberry Pi OS): screen capture
//!   through `wlr-screencopy` (preferring `zwp_linux_dmabuf_v1` + `libgbm.so.1` zero-copy buffers
//!   with automatic `wl_shm` fallback) and input through `wlr-virtual-pointer` and
//!   `virtual-keyboard`.
//! - GNOME and KDE compositors without wlroots capture/virtual-input protocols: automatic fallback
//!   to the XDG ScreenCast + RemoteDesktop Portal (`zbus`) and PipeWire (`libpipewire-0.3.so.0`).
//!
//! The rules that need no compositor (pixel formats, DRM FourCC/modifier mapping, key and button
//! codes, wheel steps, Portal DBus path formatting, SPA POD parsing, and backend fallback rules)
//! are plain Rust and tested everywhere; the Wayland/Portal/PipeWire clients compile on Linux only.

pub mod dmabuf;
pub mod keys;
pub mod pixels;
pub mod portal;

#[cfg(target_os = "linux")]
mod client;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod socket;

#[cfg(target_os = "linux")]
pub use client::{snapshot, Client, Frame, OutputInfo, ProbeReport};
#[cfg(target_os = "linux")]
pub use desktop::{
    input_time, Desktop, DesktopError, DesktopFrame, DesktopHandle, DesktopPhase, DesktopReport,
};
#[cfg(target_os = "linux")]
pub use dmabuf::DmabufExport;
#[cfg(target_os = "linux")]
pub use socket::{find_socket, SocketError};

/// A damaged rectangle reported by the compositor in output pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DamageRect {
    /// Clamps this rectangle to `0..width` x `0..height`; None when empty after clamping.
    pub fn clamp(self, max_width: u32, max_height: u32) -> Option<Self> {
        if self.x >= max_width || self.y >= max_height || self.width == 0 || self.height == 0 {
            return None;
        }
        let width = self.width.min(max_width - self.x);
        let height = self.height.min(max_height - self.y);
        (width > 0 && height > 0).then_some(Self {
            x: self.x,
            y: self.y,
            width,
            height,
        })
    }
}

/// Layout geometry of a Wayland `wl_output` used to choose the primary display.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputLayout {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub has_geometry: bool,
}

/// Chooses which Wayland output to capture among all announced outputs:
/// - `None` when no outputs exist.
/// - The single output when only one exists.
/// - Among active outputs (`width > 0 && height > 0`, falling back to all outputs if none
///   reported a mode yet): the first output at layout origin `(0, 0)` (preferring one that
///   reported `wl_output::Event::Geometry`), else the output with lowest `(x, y)` coordinates
///   (tie-broken by announcement order).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn select_output_index(outputs: &[OutputLayout]) -> Option<usize> {
    if outputs.is_empty() {
        return None;
    }
    if outputs.len() == 1 {
        return Some(0);
    }
    let has_active = outputs.iter().any(|o| o.width > 0 && o.height > 0);
    let active = |o: &OutputLayout| !has_active || (o.width > 0 && o.height > 0);

    if let Some((idx, _)) = outputs
        .iter()
        .enumerate()
        .find(|(_, o)| active(o) && o.has_geometry && o.x == 0 && o.y == 0)
    {
        return Some(idx);
    }
    if let Some((idx, _)) = outputs
        .iter()
        .enumerate()
        .find(|(_, o)| active(o) && o.x == 0 && o.y == 0)
    {
        return Some(idx);
    }
    outputs
        .iter()
        .enumerate()
        .filter(|(_, o)| active(o))
        .min_by_key(|(idx, o)| (o.x, o.y, *idx))
        .map(|(idx, _)| idx)
}

/// Why the compositor could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaylandError {
    /// No Wayland socket of this account was found, or it could not be opened.
    NoCompositor,
    /// The compositor offers no `wlr-screencopy` (GNOME and KDE do not).
    NoScreencopy,
    /// The compositor offers no virtual pointer or keyboard.
    NoVirtualInput,
    /// The compositor has no output, or several and none was chosen.
    NoOutput,
    /// A picture's format or size is not one this host converts.
    Format,
    /// The compositor did not answer in time.
    Timeout,
    /// The connection failed.
    Protocol,
    /// A capture failed on the compositor's side.
    CaptureFailed,
    /// Memory for a picture could not be made.
    Allocation,
}

impl std::fmt::Display for WaylandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoCompositor => "no Wayland compositor of this account was found",
            Self::NoScreencopy => {
                "the Wayland compositor offers no screen capture to programs (wlr-screencopy)"
            }
            Self::NoVirtualInput => {
                "the Wayland compositor offers no virtual pointer or keyboard to programs"
            }
            Self::NoOutput => "the Wayland compositor has no single display to capture",
            Self::Format => "unsupported Wayland pixel format",
            Self::Timeout => "the Wayland compositor did not answer in time",
            Self::Protocol => "the Wayland connection failed",
            Self::CaptureFailed => "the Wayland compositor failed a capture",
            Self::Allocation => "capture memory allocation failed",
        })
    }
}

impl std::error::Error for WaylandError {}

#[cfg(test)]
mod tests {
    use super::{select_output_index, DamageRect, OutputLayout};

    /// Compositor damage rects extending past the output bounds are clamped to the output, and
    /// empty or out-of-bounds rects are dropped.
    #[test]
    fn damage_rect_clamps_to_output_bounds() {
        let clipped = DamageRect {
            x: 100,
            y: 200,
            width: 500,
            height: 400,
        }
        .clamp(300, 350);
        assert_eq!(
            clipped,
            Some(DamageRect {
                x: 100,
                y: 200,
                width: 200,
                height: 150,
            })
        );
        assert_eq!(
            DamageRect {
                x: 300,
                y: 0,
                width: 10,
                height: 10,
            }
            .clamp(300, 350),
            None
        );
        assert_eq!(
            DamageRect {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            }
            .clamp(300, 350),
            None
        );
    }

    /// Multi-monitor output selection picks the layout-origin `(0, 0)` display when present,
    /// falls back to the lowest `(x, y)` active output otherwise, and returns `None` only when
    /// zero outputs exist.
    #[test]
    fn multi_monitor_output_selection_picks_origin_then_lowest_coordinates() {
        let out = |x, y, width, height, has_geometry| OutputLayout {
            x,
            y,
            width,
            height,
            has_geometry,
        };
        assert_eq!(select_output_index(&[]), None);
        assert_eq!(
            select_output_index(&[out(1920, 0, 1920, 1080, true)]),
            Some(0)
        );

        // Secondary display placed left of origin (-1920, 0) + primary at (0, 0): picks (0, 0).
        assert_eq!(
            select_output_index(&[out(-1920, 0, 1920, 1080, true), out(0, 0, 2560, 1440, true),]),
            Some(1)
        );
        // Standard left-to-right dual monitor: picks (0, 0).
        assert_eq!(
            select_output_index(&[out(0, 0, 1920, 1080, true), out(1920, 0, 1920, 1080, true),]),
            Some(0)
        );
        // No output at (0, 0): picks lowest (x, y).
        assert_eq!(
            select_output_index(&[
                out(1920, 0, 1920, 1080, true),
                out(0, 1080, 1920, 1080, true),
            ]),
            Some(1)
        );
        // Disabled 0x0 output at (0, 0) is skipped in favor of active output.
        assert_eq!(
            select_output_index(&[out(0, 0, 0, 0, true), out(1920, 0, 1920, 1080, true),]),
            Some(1)
        );
        // Mirrored outputs both at (0, 0): picks first announced.
        assert_eq!(
            select_output_index(&[out(0, 0, 1920, 1080, true), out(0, 0, 1920, 1080, true),]),
            Some(0)
        );
    }
}
