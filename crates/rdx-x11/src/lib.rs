#[cfg(any(target_os = "linux", test))]
mod pixels;
#[cfg(any(target_os = "linux", test))]
mod wire;

#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod owner;
mod server;
use server::Observation;
#[cfg(target_os = "linux")]
mod connection;
#[cfg(target_os = "linux")]
mod notice;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
pub use connection::{connect_display, input_time};
#[cfg(target_os = "linux")]
pub use notice::{NoticeText, ViewingNotice};

#[cfg(target_os = "linux")]
pub use desktop::{Desktop, DesktopError, DesktopHandle, DesktopPhase, DesktopReport, InputReport};
#[cfg(target_os = "linux")]
pub use owner::{
    dispatch_worker, snapshot, CaptureBinding, CaptureEvent, CaptureOutcome, X11Capture,
};

pub const MAX_DIMENSION: u32 = 8192;
pub const MAX_PIXELS: usize = 16 * 1024 * 1024;
pub const DEFAULT_FRAMES_PER_SECOND: u8 = 60;
pub const MAX_FRAMES_PER_SECOND: u8 = 120;
#[cfg(any(target_os = "linux", test))]
const MAX_TIMESTAMP_US: u64 = i64::MAX as u64 / 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Geometry {
    pub(crate) output: u32,
    pub(crate) crtc: u32,
    pub(crate) x: i16,
    pub(crate) y: i16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) rotation: u16,
    pub(crate) root_width: u16,
    pub(crate) root_height: u16,
}

impl Geometry {
    pub fn stride(self) -> usize {
        usize::from(self.width) * 4
    }

    pub fn output(self) -> u32 {
        self.output
    }
    pub fn crtc(self) -> u32 {
        self.crtc
    }
    pub fn origin(self) -> (i16, i16) {
        (self.x, self.y)
    }
    pub fn dimensions(self) -> (u16, u16) {
        (self.width, self.height)
    }
    pub fn rotation(self) -> u16 {
        self.rotation
    }
    pub fn root_dimensions(self) -> (u16, u16) {
        (self.root_width, self.root_height)
    }

    #[cfg(any(target_os = "linux", test))]
    fn byte_len(self) -> Result<usize, CaptureError> {
        let pixels = usize::from(self.width)
            .checked_mul(usize::from(self.height))
            .ok_or(CaptureError::Dimensions)?;
        if self.width == 0
            || self.height == 0
            || u32::from(self.width) > MAX_DIMENSION
            || u32::from(self.height) > MAX_DIMENSION
            || pixels > MAX_PIXELS
            || self.x < 0
            || self.y < 0
            || u32::from(self.width) + self.x as u32 > u32::from(self.root_width)
            || u32::from(self.height) + self.y as u32 > u32::from(self.root_height)
            || self.output == 0
            || self.crtc == 0
            || self.rotation & !0x3f != 0
            || (self.rotation & 0x0f).count_ones() != 1
        {
            return Err(CaptureError::Dimensions);
        }
        pixels.checked_mul(4).ok_or(CaptureError::Dimensions)
    }
}

/// Bounding rectangle of pixel damage reported by XDamage, in captured output coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl DamageRect {
    /// Clips a root-window rectangle into `geometry`'s output coordinates; None if disjoint or empty.
    pub fn from_root_rect(
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        geometry: Geometry,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let gx0 = i32::from(geometry.x);
        let gy0 = i32::from(geometry.y);
        let gx1 = gx0 + i32::from(geometry.width);
        let gy1 = gy0 + i32::from(geometry.height);
        let x0 = i32::from(x).max(gx0);
        let y0 = i32::from(y).max(gy0);
        let x1 = (i32::from(x) + i32::from(width)).min(gx1);
        let y1 = (i32::from(y) + i32::from(height)).min(gy1);
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        Some(Self {
            x: (x0 - gx0) as u16,
            y: (y0 - gy0) as u16,
            width: (x1 - x0) as u16,
            height: (y1 - y0) as u16,
        })
    }

    /// Bounding box covering both rectangles.
    pub fn union(self, other: Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (u32::from(self.x) + u32::from(self.width))
            .max(u32::from(other.x) + u32::from(other.width));
        let y1 = (u32::from(self.y) + u32::from(self.height))
            .max(u32::from(other.y) + u32::from(other.height));
        Self {
            x: x0,
            y: y0,
            width: (x1 - u32::from(x0)).min(u32::from(u16::MAX)) as u16,
            height: (y1 - u32::from(y0)).min(u32::from(u16::MAX)) as u16,
        }
    }

    /// Whether this rectangle is non-empty and lies wholly inside `geometry`.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn is_within(self, geometry: Geometry) -> bool {
        self.width > 0
            && self.height > 0
            && u32::from(self.x) + u32::from(self.width) <= u32::from(geometry.width)
            && u32::from(self.y) + u32::from(self.height) <= u32::from(geometry.height)
    }
}

#[derive(Debug)]
pub struct BgraFrame {
    pub(crate) observation: Observation,
    pub(crate) generation: u64,
    pub(crate) timestamp_us: u64,
    pub(crate) pixels: Vec<u8>,
    /// The pointer as the capture saw it (XFixes), which `GetImage` never draws: None when
    /// the server has no XFixes, the pointer is hidden, or its image is outside the limits.
    pub(crate) cursor: Option<CursorSample>,
    /// True when the X11 server has XDamage enabled for this capture stream.
    pub(crate) damage_tracked: bool,
    /// True when the frame's pixel contents may differ from the previous frame (or XDamage is
    /// unavailable). False on cursor-only updates when XDamage reported no root damage.
    pub(crate) pixels_damaged: bool,
    /// Optional bounding box of changed pixels in output coordinates when XDamage reported one.
    pub(crate) damage_rect: Option<DamageRect>,
    pub(crate) pixels_omitted: bool,
}

/// The largest pointer image a frame carries, in pixels on a side.
pub const MAX_CURSOR_SIDE: u16 = 256;

/// The X server's pointer at a capture: its image in straight-alpha BGRA rows, its hotspot in
/// the image, where the hotspot is in the captured output's pixels (it may lie outside the
/// output), and the server's serial for the image, which changes whenever the image does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorSample {
    pub(crate) serial: u32,
    pub(crate) x: i16,
    pub(crate) y: i16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) hotspot_x: u16,
    pub(crate) hotspot_y: u16,
    pub(crate) bgra: Vec<u8>,
}

impl CursorSample {
    pub fn serial(&self) -> u32 {
        self.serial
    }
    /// The hotspot in the captured output's pixels.
    pub fn position(&self) -> (i16, i16) {
        (self.x, self.y)
    }
    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    pub fn hotspot(&self) -> (u16, u16) {
        (self.hotspot_x, self.hotspot_y)
    }
    pub fn bgra(&self) -> &[u8] {
        &self.bgra
    }

    /// A pointer image of straight-alpha BGRA rows, or None outside the limits: for a host's
    /// own tests, which make no X server.
    pub fn from_bgra(
        serial: u32,
        position: (i16, i16),
        width: u16,
        height: u16,
        hotspot: (u16, u16),
        bgra: Vec<u8>,
    ) -> Option<Self> {
        let sample = Self {
            serial,
            x: position.0,
            y: position.1,
            width,
            height,
            hotspot_x: hotspot.0,
            hotspot_y: hotspot.1,
            bgra,
        };
        sample.is_valid().then_some(sample)
    }

    /// Validates cursor dimensions and hotspot against `MAX_CURSOR_SIDE` and returns the
    /// expected BGRA byte length using checked arithmetic, without allocating.
    pub(crate) fn checked_byte_len(
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
    ) -> Option<usize> {
        if !(1..=MAX_CURSOR_SIDE).contains(&width)
            || !(1..=MAX_CURSOR_SIDE).contains(&height)
            || hotspot_x >= width
            || hotspot_y >= height
        {
            return None;
        }
        usize::from(width)
            .checked_mul(usize::from(height))?
            .checked_mul(4)
    }

    /// Whether the fields describe an image a frame may carry.
    pub(crate) fn is_valid(&self) -> bool {
        Self::checked_byte_len(self.width, self.height, self.hotspot_x, self.hotspot_y)
            .is_some_and(|len| self.bgra.len() == len)
    }

    /// The image from XFixes' premultiplied ARGB words, made straight. None outside the limits.
    #[cfg(any(target_os = "linux", test))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_argb(
        serial: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        argb: &[u32],
    ) -> Option<Self> {
        let bgra_len = Self::checked_byte_len(width, height, hotspot_x, hotspot_y)?;
        let pixel_count = usize::from(width).checked_mul(usize::from(height))?;
        if argb.len() != pixel_count {
            return None;
        }
        let mut bgra = Vec::new();
        bgra.try_reserve_exact(bgra_len).ok()?;
        for word in argb {
            let [blue, green, red, alpha] = word.to_le_bytes();
            let straight =
                |channel: u8| match alpha {
                    0 => 0,
                    255 => channel,
                    _ => ((u32::from(channel) * 255 + u32::from(alpha) / 2) / u32::from(alpha))
                        .min(255) as u8,
                };
            bgra.extend_from_slice(&[straight(blue), straight(green), straight(red), alpha]);
        }
        Some(Self {
            serial,
            x,
            y,
            width,
            height,
            hotspot_x,
            hotspot_y,
            bgra,
        })
    }
}

impl BgraFrame {
    pub fn geometry(&self) -> Geometry {
        self.observation.geometry
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
    pub fn cursor(&self) -> Option<&CursorSample> {
        self.cursor.as_ref()
    }
    pub fn is_damage_tracked(&self) -> bool {
        self.damage_tracked
    }
    pub fn pixels_damaged(&self) -> bool {
        self.pixels_damaged
    }
    pub fn damage_rect(&self) -> Option<DamageRect> {
        self.damage_rect
    }
    pub fn pixels_omitted(&self) -> bool {
        self.pixels_omitted
    }

    pub fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }

    /// The pixels and the pointer, taken apart.
    pub fn into_parts(self) -> (Vec<u8>, Option<CursorSample>) {
        (self.pixels, self.cursor)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CaptureError {
    Environment = 1,
    Unavailable = 2,
    Dimensions = 3,
    Format = 4,
    Allocation = 5,
    Protocol = 6,
    Io = 7,
    Timeout = 8,
    Invalidated = 9,
    ServerOwner = 10,
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Environment => "capture requires a local X11 session",
            Self::Unavailable => "selected X11 display is unavailable",
            Self::Dimensions => "display dimensions exceed capture limits",
            Self::Format => "unsupported X11 pixel format",
            Self::Allocation => "capture memory allocation failed",
            Self::Protocol => "invalid capture worker response",
            Self::Io => "capture worker communication failed",
            Self::Timeout => "capture worker deadline exceeded",
            Self::Invalidated => "display configuration changed",
            Self::ServerOwner => {
                "the X server is run by another user, so it is not sent this session's authorization"
            }
        })
    }
}

impl std::error::Error for CaptureError {}

#[derive(Clone, Copy, Debug)]
pub struct CaptureOptions {
    frames_per_second: u8,
}

impl CaptureOptions {
    pub fn frames_per_second(self) -> u8 {
        self.frames_per_second
    }

    pub fn new(frames_per_second: u8) -> Result<Self, CaptureError> {
        if !(1..=MAX_FRAMES_PER_SECOND).contains(&frames_per_second) {
            return Err(CaptureError::Environment);
        }
        Ok(Self { frames_per_second })
    }
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            frames_per_second: DEFAULT_FRAMES_PER_SECOND,
        }
    }
}

#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod keyboard;
#[cfg(target_os = "linux")]
mod native_input;
#[cfg(target_os = "linux")]
pub use input::{
    ButtonSet, InPlace, InputCapabilities, InputCleanup, InputError, InputPhase, ReleaseStatus,
    X11Guard, X11Input, X11Sink,
};
