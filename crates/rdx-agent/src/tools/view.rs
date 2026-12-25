//! Turning a pixel of what the agent saw into a pixel of the picture and a wire position.
//!
//! The agent sees a screenshot: a part of the picture (all of it, or a region), maybe
//! downscaled. A point is in pixels of the last screenshot returned, the image the agent
//! looked at; a region is in pixels of the last full screenshot, so that one region after
//! another means what it says. Before any screenshot both are pixels of the picture itself.

use serde::Deserialize;

use super::picture::Rect;

/// A rectangle in the pixels of the last full screenshot.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Region {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct View {
    /// Where the image's left top pixel lies in the picture.
    left: f64,
    top: f64,
    /// Picture pixels per image pixel.
    scale_x: f64,
    scale_y: f64,
    pub(super) image_width: u32,
    pub(super) image_height: u32,
    pub(super) picture_width: u32,
    pub(super) picture_height: u32,
}

/// The screenshots coordinates are read in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Seen {
    /// The last screenshot of the whole picture: regions are in its pixels.
    pub(super) full: View,
    /// The last screenshot returned, whole or a region: points are in its pixels.
    pub(super) last: View,
}

const WIRE_MAX: f64 = 65535.0;

impl View {
    /// The whole picture at its own size.
    pub(super) fn whole(picture_width: u32, picture_height: u32) -> Self {
        let size = (picture_width, picture_height);
        Self::of(Rect::whole(picture_width, picture_height), size, size)
    }

    /// An image of `size` that shows `shown` of a picture of `picture` size.
    pub(super) fn of(shown: Rect, size: (u32, u32), picture: (u32, u32)) -> Self {
        Self {
            left: f64::from(shown.x),
            top: f64::from(shown.y),
            scale_x: f64::from(shown.width) / f64::from(size.0.max(1)),
            scale_y: f64::from(shown.height) / f64::from(size.1.max(1)),
            image_width: size.0,
            image_height: size.1,
            picture_width: picture.0,
            picture_height: picture.1,
        }
    }

    fn check_inside(&self, x: f64, y: f64) -> Result<(), String> {
        let is_inside = x.is_finite()
            && y.is_finite()
            && (0.0..f64::from(self.image_width)).contains(&x)
            && (0.0..f64::from(self.image_height)).contains(&y);
        if is_inside {
            return Ok(());
        }
        Err(format!(
            "{x},{y} is outside the last screenshot, which is {} by {} pixels.",
            self.image_width, self.image_height
        ))
    }

    /// The wire position of image pixel `x`,`y`: 0 to 65535 across the picture.
    pub(super) fn to_wire(self, x: f64, y: f64) -> Result<(u16, u16), String> {
        self.check_inside(x, y)?;
        let picture_x = self.left + x * self.scale_x;
        let picture_y = self.top + y * self.scale_y;
        Ok((
            wire(picture_x, self.picture_width),
            wire(picture_y, self.picture_height),
        ))
    }

    /// The picture pixels `region` of this image covers.
    pub(super) fn to_picture(self, region: Region) -> Result<Rect, String> {
        let Region { x, y, w, h } = region;
        let is_valid = [x, y, w, h].iter().all(|v| v.is_finite())
            && x >= 0.0
            && y >= 0.0
            && w >= 1.0
            && h >= 1.0
            && x + w <= f64::from(self.image_width)
            && y + h <= f64::from(self.image_height);
        if !is_valid {
            return Err(format!(
                "A region is in pixels of the last full screenshot, which is {} by {}: it must \
                 lie inside it and be at least one pixel each way.",
                self.image_width, self.image_height
            ));
        }
        let left = (self.left + x * self.scale_x).floor();
        let top = (self.top + y * self.scale_y).floor();
        let right = (self.left + (x + w) * self.scale_x).ceil();
        let bottom = (self.top + (y + h) * self.scale_y).ceil();
        let clamp = |value: f64, max: u32| value.clamp(0.0, f64::from(max)) as u32;
        let rect = Rect {
            x: clamp(left, self.picture_width),
            y: clamp(top, self.picture_height),
            width: clamp(right, self.picture_width).saturating_sub(clamp(left, self.picture_width)),
            height: clamp(bottom, self.picture_height)
                .saturating_sub(clamp(top, self.picture_height)),
        };
        if rect.width == 0 || rect.height == 0 {
            return Err("The region covers no pixel of the picture.".into());
        }
        Ok(rect)
    }
}

fn wire(pixel: f64, dimension: u32) -> u16 {
    let fraction = pixel / f64::from(dimension.max(1));
    (fraction * WIRE_MAX).round().clamp(0.0, WIRE_MAX) as u16
}
