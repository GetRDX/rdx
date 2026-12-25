//! The outputs a Windows host can show (the display-switch design, section 5, "Windows"): the
//! outputs DXGI lists as attached to the desktop, in its own order, and which of them capture
//! can show by itself. Capture, the encoder and input stay one pipeline on the adapter that
//! drives the primary output, which is the encoder's (`direct_encoder.cpp`, `primary_vendor`),
//! so an output on another adapter is listed as not selectable, and so are the outputs capture
//! refuses: a rotated one and one over the frame bound.
//!
//! An output's key (the adapter's LUID with the output's device name) is kept in memory only:
//! its `Debug` shows nothing of it.

use crate::{MAX_DIMENSION, MAX_PIXELS};
use std::fmt;

/// `DXGI_MODE_ROTATION_IDENTITY`; `DXGI_MODE_ROTATION_ROTATE270` is 4.
const ROTATION_IDENTITY: u32 = 1;
const ROTATION_ROTATE270: u32 = 4;

/// `kOutput*` in `desktop.cpp`.
const OUTPUT_PRIMARY: u32 = 1 << 0;
const OUTPUT_BUILT_IN: u32 = 1 << 1;
const OUTPUT_MIRRORED: u32 = 1 << 2;

/// The DPI Windows shows at 100 %.
const BASE_DPI: u64 = 96;

/// The system's key for an output: the adapter's LUID and the output's device name, as
/// `OutputKey` in `desktop.cpp`.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputKey {
    adapter_low: u32,
    adapter_high: i32,
    device_name: [u16; 32],
}

const _: () = assert!(std::mem::size_of::<OutputKey>() == 72);

impl OutputKey {
    /// The key's bytes, for a key the session keeps in memory.
    pub fn to_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(std::mem::size_of::<Self>());
        bytes.extend_from_slice(&self.adapter_low.to_le_bytes());
        bytes.extend_from_slice(&self.adapter_high.to_le_bytes());
        for unit in self.device_name {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    fn is_on_adapter_of(&self, other: &Self) -> bool {
        (self.adapter_low, self.adapter_high) == (other.adapter_low, other.adapter_high)
    }
}

impl fmt::Debug for OutputKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OutputKey(..)")
    }
}

/// One output as `rdx_capture_outputs` describes it (`OutputDescription` in `desktop.cpp`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct OutputDescription {
    pub(crate) key: OutputKey,
    /// The desktop rectangle in physical pixels, the primary's top-left at 0, 0.
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
    /// `DXGI_MODE_ROTATION`.
    pub(crate) rotation: u32,
    /// Hz, 0 when unknown.
    pub(crate) refresh_hz: u32,
    /// The effective DPI, 0 when unknown.
    pub(crate) dpi: u32,
    /// `OUTPUT_*`.
    pub(crate) flags: u32,
}

const _: () = assert!(std::mem::size_of::<OutputDescription>() == 104);

/// One output, in the numbers a display list carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub key: OutputKey,
    /// The primary monitor.
    pub is_primary: bool,
    /// The computer's own panel.
    pub is_built_in: bool,
    /// Other displays show this output's picture.
    pub is_mirrored: bool,
    /// Capture can show it: on the primary output's adapter, unrotated and within the frame
    /// bound.
    pub is_selectable: bool,
    /// The desktop rectangle's edges in physical pixels.
    pub pixel_width: u16,
    pub pixel_height: u16,
    /// Pixels per point in hundredths, from the effective DPI; 0 when unknown.
    pub scale_percent: u16,
    /// The desktop rectangle in points, the primary's top-left at 0, 0.
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    /// Hz, 0 when unknown.
    pub refresh_hz: u16,
    /// Quarter turns, 0 to 3.
    pub rotation: u8,
}

/// The outputs `descriptions` names, in their order. One whose rectangle is empty, or whose
/// edges a list cannot carry, is left out.
pub(crate) fn outputs(descriptions: &[OutputDescription]) -> Vec<Output> {
    let primary = descriptions
        .iter()
        .find(|description| description.flags & OUTPUT_PRIMARY != 0)
        .map(|description| description.key);
    descriptions
        .iter()
        .filter_map(|description| output(description, primary.as_ref()))
        .collect()
}

fn output(description: &OutputDescription, primary: Option<&OutputKey>) -> Option<Output> {
    let pixel_width = edge(description.left, description.right)?;
    let pixel_height = edge(description.top, description.bottom)?;
    let scale = u64::from(description.dpi) * 100 / BASE_DPI;
    let scale_percent = u16::try_from(scale).ok().filter(|scale| *scale > 0);
    let points = |pixels: i64| match scale_percent {
        Some(scale) => (pixels * 100).div_euclid(i64::from(scale)),
        None => pixels,
    };
    let is_on_encoder_adapter =
        primary.is_some_and(|primary| description.key.is_on_adapter_of(primary));
    Some(Output {
        key: description.key,
        is_primary: description.flags & OUTPUT_PRIMARY != 0,
        is_built_in: description.flags & OUTPUT_BUILT_IN != 0,
        is_mirrored: description.flags & OUTPUT_MIRRORED != 0,
        is_selectable: is_on_encoder_adapter
            && description.rotation == ROTATION_IDENTITY
            && is_within_frame_bound(pixel_width, pixel_height),
        pixel_width,
        pixel_height,
        scale_percent: scale_percent.unwrap_or(0),
        x: i32::try_from(points(i64::from(description.left))).ok()?,
        y: i32::try_from(points(i64::from(description.top))).ok()?,
        width: u16::try_from(points(i64::from(pixel_width)))
            .ok()
            .filter(|width| *width > 0)?,
        height: u16::try_from(points(i64::from(pixel_height)))
            .ok()
            .filter(|height| *height > 0)?,
        refresh_hz: u16::try_from(description.refresh_hz).unwrap_or(0),
        rotation: quarter_turns(description.rotation),
    })
}

/// A rectangle's edge, when it is one a list carries.
fn edge(start: i32, end: i32) -> Option<u16> {
    u16::try_from(i64::from(end) - i64::from(start))
        .ok()
        .filter(|edge| *edge > 0)
}

fn quarter_turns(rotation: u32) -> u8 {
    match rotation {
        ROTATION_IDENTITY..=ROTATION_ROTATE270 => u8::try_from(rotation - 1).unwrap_or(0),
        _ => 0,
    }
}

fn is_within_frame_bound(width: u16, height: u16) -> bool {
    let (width, height) = (u32::from(width), u32::from(height));
    width <= MAX_DIMENSION
        && height <= MAX_DIMENSION
        && u64::from(width) * u64::from(height) <= MAX_PIXELS
}

/// The output capture opens for `selection`: the selected output while it is listed and can
/// be shown, else the primary, which is None. A session that follows no selection always
/// shows the primary.
pub(crate) fn chosen(outputs: &[Output], selection: Option<&OutputKey>) -> Option<OutputKey> {
    let selection = selection?;
    outputs
        .iter()
        .find(|output| output.key == *selection && output.is_selectable)
        .map(|output| output.key)
}

#[cfg(windows)]
unsafe extern "C" {
    fn rdx_capture_outputs(outputs: *mut OutputDescription, capacity: u32) -> i32;
    fn rdx_desktop_shared() -> i32;
}

/// Whether the desktop the session shares is the one shown now: false on the lock screen, the
/// secure desktop and in a session that is not the active console's. It asks the system each
/// time, so it is read away from the session's loop.
#[cfg(windows)]
pub fn is_desktop_shared() -> bool {
    // SAFETY: the call takes nothing and only queries the system.
    unsafe { rdx_desktop_shared() == 1 }
}

/// The most outputs one reading takes; a reading of more keeps the first of them.
#[cfg(windows)]
const MAX_READ: usize = 32;

/// The outputs attached to the desktop now, in DXGI's order; None when they could not be read.
#[cfg(windows)]
pub fn list() -> Option<Vec<Output>> {
    let mut descriptions = vec![OutputDescription::default(); MAX_READ];
    // SAFETY: the buffer holds `MAX_READ` descriptions, and the call writes at most that many.
    let count = unsafe { rdx_capture_outputs(descriptions.as_mut_ptr(), MAX_READ as u32) };
    descriptions.truncate(usize::try_from(count).ok()?.min(MAX_READ));
    Some(outputs(&descriptions))
}

/// The units of a NUL-terminated device name, before its NUL.
#[cfg(windows)]
fn device_units(units: &[u16; 32]) -> &[u16] {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    &units[..end]
}

/// Whether `output` is the monitor whose device name is `device` (as a monitor's information
/// names it, NUL-terminated).
#[cfg(windows)]
pub(crate) fn is_device(output: &OutputKey, device: &[u16; 32]) -> bool {
    device_units(&output.device_name) == device_units(device)
}

/// The output listed now whose device name is `device`, when capture can show it by itself.
#[cfg(windows)]
pub(crate) fn list_selectable_by_device(device: &[u16; 32]) -> Option<OutputKey> {
    list()?
        .into_iter()
        .find(|output| output.is_selectable && is_device(&output.key, device))
        .map(|output| output.key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROTATE90: u32 = 2;

    fn key(adapter: u32, name: &str) -> OutputKey {
        let mut device_name = [0u16; 32];
        for (unit, slot) in name.encode_utf16().zip(device_name.iter_mut()) {
            *slot = unit;
        }
        OutputKey {
            adapter_low: adapter,
            adapter_high: 0,
            device_name,
        }
    }

    /// An unrotated output at 100 % of `(left, top, right, bottom)` on `adapter`.
    fn described(adapter: u32, name: &str, rectangle: (i32, i32, i32, i32)) -> OutputDescription {
        let (left, top, right, bottom) = rectangle;
        OutputDescription {
            key: key(adapter, name),
            left,
            top,
            right,
            bottom,
            rotation: ROTATION_IDENTITY,
            refresh_hz: 60,
            dpi: 96,
            flags: 0,
        }
    }

    /// The PC as a table: a primary at 150 % with a second output of its adapter to its left,
    /// and the outputs capture cannot show.
    fn desk() -> Vec<OutputDescription> {
        vec![
            OutputDescription {
                dpi: 144,
                refresh_hz: 144,
                flags: OUTPUT_PRIMARY,
                ..described(7, "PRIMARY", (0, 0, 2560, 1440))
            },
            OutputDescription {
                flags: OUTPUT_BUILT_IN | OUTPUT_MIRRORED,
                ..described(7, "LEFT", (-1920, -200, 0, 880))
            },
            OutputDescription {
                rotation: ROTATE90,
                ..described(7, "ROTATED", (2560, 0, 3640, 1920))
            },
            described(9, "OTHER ADAPTER", (0, 1440, 1920, 2520)),
            described(7, "OVERSIZE", (-8192, 1440, 0, 3488 + 1440)),
        ]
    }

    #[test]
    fn outputs_are_listed_in_points_with_their_scale_turns_and_flags() {
        let listed = outputs(&desk());
        let primary = &listed[0];
        assert!(primary.is_primary && !primary.is_built_in && !primary.is_mirrored);
        assert_eq!(
            (
                primary.pixel_width,
                primary.pixel_height,
                primary.scale_percent
            ),
            (2560, 1440, 150)
        );
        assert_eq!(
            (primary.x, primary.y, primary.width, primary.height),
            (0, 0, 1706, 960)
        );
        assert_eq!(primary.refresh_hz, 144);
        let left = &listed[1];
        assert!(!left.is_primary && left.is_built_in && left.is_mirrored);
        assert_eq!(
            (left.x, left.y, left.width, left.height, left.scale_percent),
            (-1920, -200, 1920, 1080, 100),
            "a negative origin keeps its place left of and above the primary"
        );
        assert_eq!(listed[2].rotation, 1, "a quarter turn");
        assert_eq!(listed.len(), 5);
    }

    #[test]
    fn only_outputs_of_the_primary_adapter_unrotated_within_the_frame_bound_are_selectable() {
        let selectable: Vec<_> = outputs(&desk())
            .iter()
            .map(|output| output.is_selectable)
            .collect();
        assert_eq!(selectable, [true, true, false, false, false]);
        // Without a primary there is no encoder adapter: nothing can be shown.
        let mut headless = desk();
        headless[0].flags = 0;
        assert!(outputs(&headless)
            .iter()
            .all(|output| !output.is_selectable));
    }

    #[test]
    fn an_output_whose_rectangle_a_list_cannot_carry_is_left_out() {
        let mut table = desk();
        table.push(described(7, "EMPTY", (100, 100, 100, 900)));
        table.push(described(7, "UNKNOWN DPI", (0, 0, 1280, 720)));
        table.last_mut().unwrap().dpi = 0;
        let listed = outputs(&table);
        assert_eq!(listed.len(), 6);
        let unknown = listed.last().unwrap();
        assert_eq!(
            (unknown.scale_percent, unknown.width, unknown.height),
            (0, 1280, 720),
            "points are pixels while the scale is unknown"
        );
    }

    #[test]
    fn capture_keeps_its_selection_while_it_can_show_it_and_otherwise_shows_the_primary() {
        let listed = outputs(&desk());
        let left = key(7, "LEFT");
        assert_eq!(chosen(&listed, Some(&left)), Some(left));
        assert_eq!(
            chosen(&listed, None),
            None,
            "no selection follows the primary"
        );
        for (unshowable, why) in [
            (key(7, "UNPLUGGED"), "a vanished selection"),
            (key(7, "ROTATED"), "a rotated output"),
            (key(9, "OTHER ADAPTER"), "another adapter"),
            (key(7, "OVERSIZE"), "over the frame bound"),
        ] {
            assert_eq!(chosen(&listed, Some(&unshowable)), None, "{why}");
        }
    }

    #[test]
    fn a_key_shows_nothing_of_itself() {
        assert_eq!(format!("{:?}", key(7, "LEFT")), "OutputKey(..)");
        assert_ne!(key(7, "LEFT").to_bytes(), key(8, "LEFT").to_bytes());
        assert_ne!(key(7, "LEFT").to_bytes(), key(7, "RIGHT").to_bytes());
    }
}
