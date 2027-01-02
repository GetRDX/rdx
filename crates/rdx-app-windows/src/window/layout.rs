//! Where the picture goes in the client area, and when a new picture size takes effect.
//!
//! The presenter's swap chain has the picture's size in pixels, and the shell scales the
//! visual that shows it. Everything here is in device pixels.

/// A size in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// Where the picture's visual stands in the client area: its offset, its scale across and
/// down, and the rectangle it then fills.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub x: f32,
    pub y: f32,
    pub scale_x: f32,
    pub scale_y: f32,
    pub width: f32,
    pub height: f32,
}

/// The picture aspect-fit and centred in the client area, on whole pixels. A picture that
/// needs no scaling is placed with the scale exactly 1, so that it is shown pixel for pixel.
/// None when either has no area.
pub fn fit(client: Size, picture: Size) -> Option<Placement> {
    if client.width == 0 || client.height == 0 || picture.width == 0 || picture.height == 0 {
        return None;
    }
    let across = f64::from(client.width) / f64::from(picture.width);
    let down = f64::from(client.height) / f64::from(picture.height);
    let scale = across.min(down);
    let width = f64::from(picture.width) * scale;
    let height = f64::from(picture.height) * scale;
    Some(Placement {
        x: ((f64::from(client.width) - width) / 2.0).round() as f32,
        y: ((f64::from(client.height) - height) / 2.0).round() as f32,
        scale_x: scale as f32,
        scale_y: scale as f32,
        width: width as f32,
        height: height as f32,
    })
}

pub fn place_for_mode(
    client: Size,
    picture: Size,
    mode: rdx_app_chrome::model::ScaleMode,
) -> Option<Placement> {
    if client.width == 0 || client.height == 0 || picture.width == 0 || picture.height == 0 {
        return None;
    }
    match mode {
        rdx_app_chrome::model::ScaleMode::Fit => fit(client, picture),
        rdx_app_chrome::model::ScaleMode::ActualSize => {
            let width = f64::from(picture.width);
            let height = f64::from(picture.height);
            Some(Placement {
                x: ((f64::from(client.width) - width) / 2.0).round() as f32,
                y: ((f64::from(client.height) - height) / 2.0).round() as f32,
                scale_x: 1.0,
                scale_y: 1.0,
                width: width as f32,
                height: height as f32,
            })
        }
        rdx_app_chrome::model::ScaleMode::Fill => {
            let across = f64::from(client.width) / f64::from(picture.width);
            let down = f64::from(client.height) / f64::from(picture.height);
            let scale = across.max(down);
            let width = f64::from(picture.width) * scale;
            let height = f64::from(picture.height) * scale;
            Some(Placement {
                x: ((f64::from(client.width) - width) / 2.0).round() as f32,
                y: ((f64::from(client.height) - height) / 2.0).round() as f32,
                scale_x: scale as f32,
                scale_y: scale as f32,
                width: width as f32,
                height: height as f32,
            })
        }
    }
}

/// How many pixels, on either axis, a picture may differ from the client area and still be
/// shown unscaled by [`fill`]. The host forces its capture sizes even and derives the height
/// from the width, so an application's picture is a pixel or two off the window's client area.
const UNSCALED_TOLERANCE: u32 = 4;

/// The picture over the client area, with no bars: one application's window has the host
/// window's shape. A picture within [`UNSCALED_TOLERANCE`] pixels of the client area on both
/// axes is placed at the top left at scale 1, so that it is shown pixel for pixel: stretching
/// it by a pixel or two would resample every pixel and blur fine text. The few pixels it
/// leaves uncovered show the window's background, and a picture larger than the client area
/// is cropped at the right and bottom. Any other difference is stretched to the client area.
/// None when either has no area.
pub fn fill(client: Size, picture: Size) -> Option<Placement> {
    if client.width == 0 || client.height == 0 || picture.width == 0 || picture.height == 0 {
        return None;
    }
    if client.width.abs_diff(picture.width) <= UNSCALED_TOLERANCE
        && client.height.abs_diff(picture.height) <= UNSCALED_TOLERANCE
    {
        return Some(Placement {
            x: 0.0,
            y: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            width: picture.width as f32,
            height: picture.height as f32,
        });
    }
    let width = f64::from(client.width);
    let height = f64::from(client.height);
    Some(Placement {
        x: 0.0,
        y: 0.0,
        scale_x: (width / f64::from(picture.width)) as f32,
        scale_y: (height / f64::from(picture.height)) as f32,
        width: width as f32,
        height: height as f32,
    })
}

/// The largest edge the core takes for a viewport.
const MAX_VIEWPORT_EDGE: u32 = 16384;

/// The view's size as the core's `viewport` takes it. None for a size it would ignore.
pub fn viewport(client: Size) -> Option<(u16, u16)> {
    let edge = |pixels: u32| {
        (1..=MAX_VIEWPORT_EDGE)
            .contains(&pixels)
            .then(|| u16::try_from(pixels).ok())
            .flatten()
    };
    Some((edge(client.width)?, edge(client.height)?))
}

/// The dots per inch of a display at 100 %, where a point is a pixel.
const POINT_DPI: u32 = 96;

/// A content size in points as pixels of a display of `dpi`.
pub fn content_size(points: (u32, u32), dpi: u32) -> Size {
    let pixels = |points: u32| (points * dpi + POINT_DPI / 2) / POINT_DPI;
    Size {
        width: pixels(points.0),
        height: pixels(points.1),
    }
}

/// How long a new picture size waits for a present before it takes effect anyway: two
/// frames at 60 Hz.
pub const SETTLE_BOUND_MS: u64 = 34;

/// A new size that waits: since when, and how many frames had been presented then.
#[derive(Clone, Copy)]
struct Waiting {
    size: Size,
    since_ms: u64,
    presented: u64,
}

/// Decides when the picture's visual is placed for a new picture size.
///
/// The presenter tells a new size as the key frame of that size arrives, before that frame
/// is decoded or shown, and does not say when its surface took the size. Placing the visual
/// at once would draw the frame still on screen at the new frame's scale. So a new size
/// waits for the next present, and at most [`SETTLE_BOUND_MS`], since a still screen brings
/// no further frame. That is a guess at the moment the surface changes, and can be a frame
/// early or late.
#[derive(Default)]
pub struct PictureChange {
    placed: Option<Size>,
    waiting: Option<Waiting>,
}

impl PictureChange {
    /// The presenter told a picture size. The size to place the visual for now, if any.
    pub fn announced(&mut self, size: Size, now_ms: u64, presented: u64) -> Option<Size> {
        if self.placed.is_none() {
            // Nothing shows before the first frame, so nothing can be drawn at a wrong scale.
            self.placed = Some(size);
            return self.placed;
        }
        if self.waiting.is_none() && self.placed == Some(size) {
            return None;
        }
        let waiting = self.waiting.unwrap_or(Waiting {
            size,
            since_ms: now_ms,
            presented,
        });
        self.waiting = Some(Waiting { size, ..waiting });
        None
    }

    /// Called while a size waits: the size to place the visual for now, if it is time.
    pub fn settle(&mut self, now_ms: u64, presented: u64) -> Option<Size> {
        let waiting = self.waiting?;
        let is_due = presented > waiting.presented
            || now_ms.saturating_sub(waiting.since_ms) >= SETTLE_BOUND_MS;
        if !is_due {
            return None;
        }
        self.waiting = None;
        self.placed = Some(waiting.size);
        self.placed
    }

    pub fn is_pending(&self) -> bool {
        self.waiting.is_some()
    }

    /// The size the visual is placed for.
    pub fn placed(&self) -> Option<Size> {
        self.placed
    }
}
