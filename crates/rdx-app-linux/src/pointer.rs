//! Where the picture is in the view, and the pointer, its buttons and the wheel in the wire's
//! terms. The core coalesces moves and wheel steps itself (one packet per 16 ms, as the hosts
//! require), so nothing here holds an event back.

/// A rectangle of the view: logical pixels for the pointer, device pixels for drawing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The picture aspect-fit and centred in a view of `width` by `height`. None while either
/// has no size.
pub fn fit(width: f64, height: f64, picture_width: u32, picture_height: u32) -> Option<Rect> {
    let (picture_width, picture_height) = (f64::from(picture_width), f64::from(picture_height));
    if !(width > 0.0 && height > 0.0 && picture_width > 0.0 && picture_height > 0.0) {
        return None;
    }
    // The limiting edge keeps the view's own length, so no rounding moves it off the edge.
    let (fitted_width, fitted_height) = if width * picture_height >= height * picture_width {
        (height * picture_width / picture_height, height)
    } else {
        (width, width * picture_height / picture_width)
    };
    Some(Rect {
        x: (width - fitted_width) / 2.0,
        y: (height - fitted_height) / 2.0,
        width: fitted_width,
        height: fitted_height,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PictureScale {
    #[default]
    Fit,
    ActualSize,
    Fill,
}

pub fn place(
    width: f64,
    height: f64,
    picture_width: u32,
    picture_height: u32,
    display_scale: f64,
    mode: PictureScale,
) -> Option<Rect> {
    let (pw, ph) = (f64::from(picture_width), f64::from(picture_height));
    if !(width > 0.0 && height > 0.0 && pw > 0.0 && ph > 0.0) {
        return None;
    }
    match mode {
        PictureScale::Fit => fit(width, height, picture_width, picture_height),
        PictureScale::ActualSize => {
            let scale = if display_scale.is_finite() && display_scale > 0.0 {
                display_scale
            } else {
                1.0
            };
            let w = pw / scale;
            let h = ph / scale;
            Some(Rect {
                x: (width - w) / 2.0,
                y: (height - h) / 2.0,
                width: w,
                height: h,
            })
        }
        PictureScale::Fill => {
            let (filled_width, filled_height) = if width * ph >= height * pw {
                (width, width * ph / pw)
            } else {
                (height * pw / ph, height)
            };
            Some(Rect {
                x: (width - filled_width) / 2.0,
                y: (height - filled_height) / 2.0,
                width: filled_width,
                height: filled_height,
            })
        }
    }
}

pub fn clipped_viewport_and_uv(
    view_width: i32,
    view_height: i32,
    placed: Rect,
) -> Option<([i32; 4], [f32; 4])> {
    if view_width <= 0 || view_height <= 0 || !(placed.width > 0.0 && placed.height > 0.0) {
        return None;
    }
    let vw = f64::from(view_width);
    let vh = f64::from(view_height);
    let x0 = placed.x.max(0.0);
    let y0 = placed.y.max(0.0);
    let x1 = (placed.x + placed.width).min(vw);
    let y1 = (placed.y + placed.height).min(vh);
    if !(x1 > x0 && y1 > y0) {
        return None;
    }
    let vx = x0.round() as i32;
    let vy_top = y0.round() as i32;
    let vx1 = x1.round() as i32;
    let vy1_top = y1.round() as i32;
    let vp_w = (vx1 - vx).max(1);
    let vp_h = (vy1_top - vy_top).max(1);
    let vy_gl = view_height - vy1_top;
    let u0 = ((x0 - placed.x) / placed.width).clamp(0.0, 1.0) as f32;
    let v0 = ((y0 - placed.y) / placed.height).clamp(0.0, 1.0) as f32;
    let u_scale = ((x1 - x0) / placed.width).clamp(0.0, 1.0) as f32;
    let v_scale = ((y1 - y0) / placed.height).clamp(0.0, 1.0) as f32;
    Some(([vx, vy_gl, vp_w, vp_h], [u_scale, v_scale, u0, v0]))
}

/// The wire's coordinates run from 0 to this across the picture.
const WIRE_RANGE: f64 = 65535.0;

/// A view position in the wire's coordinates. None outside the picture, unless `is_clamped`
/// (a button is held), when it is the nearest edge.
pub fn wire_point(picture: Rect, x: f64, y: f64, is_clamped: bool) -> Option<(u16, u16)> {
    if !(picture.width > 0.0 && picture.height > 0.0 && x.is_finite() && y.is_finite()) {
        return None;
    }
    let across = (x - picture.x) / picture.width;
    let down = (y - picture.y) / picture.height;
    let is_inside = (0.0..=1.0).contains(&across) && (0.0..=1.0).contains(&down);
    if !is_inside && !is_clamped {
        return None;
    }
    let wire = |fraction: f64| (fraction.clamp(0.0, 1.0) * WIRE_RANGE).round() as u16;
    Some((wire(across), wire(down)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Primary,
    Secondary,
    Middle,
    Back,
    Forward,
}

impl MouseButton {
    /// GDK's button number: 1 primary, 2 middle, 3 secondary. The wire has no others.
    pub fn from_gdk(button: u32) -> Option<MouseButton> {
        match button {
            1 => Some(Self::Primary),
            2 => Some(Self::Middle),
            3 => Some(Self::Secondary),
            8 => Some(Self::Back),
            9 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// The buttons that went down over the picture and are not up yet.
#[derive(Default)]
pub struct Buttons {
    down: u8,
}

impl Buttons {
    fn bit(button: MouseButton) -> u8 {
        match button {
            MouseButton::Primary => 1,
            MouseButton::Secondary => 2,
            MouseButton::Middle => 4,
            MouseButton::Back => 8,
            MouseButton::Forward => 16,
        }
    }

    pub fn press(&mut self, button: MouseButton) {
        self.down |= Self::bit(button);
    }

    /// A button went up. False when it did not go down over the picture: the host is told
    /// nothing.
    pub fn release(&mut self, button: MouseButton) -> bool {
        let was_down = self.down & Self::bit(button) != 0;
        self.down &= !Self::bit(button);
        was_down
    }

    pub fn is_any_down(&self) -> bool {
        self.down != 0
    }

    /// The buttons that are down, which are down no more: the window lost the pointer.
    pub fn take_all(&mut self) -> Vec<MouseButton> {
        let down = std::mem::take(&mut self.down);
        [
            MouseButton::Primary,
            MouseButton::Secondary,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
        ]
        .into_iter()
        .filter(|button| down & Self::bit(*button) != 0)
        .collect()
    }
}

/// What the wire's pixels are for one notch of a wheel: what the Windows app and the web
/// viewer send.
const PIXELS_PER_NOTCH: f64 = 100.0;

/// A scroll's deltas in the wire's pixels, whose positive is down and right as GDK's is.
/// `is_notches` for a wheel that turns in notches (`GDK_SCROLL_UNIT_WHEEL`); a touchpad's
/// deltas are surface pixels already.
pub fn wheel_pixels(dx: f64, dy: f64, is_notches: bool) -> (f64, f64) {
    let scale = if is_notches { PIXELS_PER_NOTCH } else { 1.0 };
    (dx * scale, dy * scale)
}

/// What the cursor is over the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShown {
    Arrow,
    /// None: the host draws its cursor into the picture.
    Hidden,
    /// The host's shape of this id.
    Shape(u32),
}

/// The cursor over the view while input is `is_controlling`. Over the picture it is the
/// host's: the shape it sent last (`current`, None for its arrow) when this computer draws the
/// cursor (`is_local_mode`) and the session settled `cursor`, and none at all where the host
/// draws its own into the picture. Beside the picture, and while input is not live, the arrow.
pub fn cursor_shown(
    is_over_picture: bool,
    is_controlling: bool,
    is_local_mode: bool,
    has_cursor_feature: bool,
    current: Option<u32>,
) -> CursorShown {
    if !is_over_picture || !is_controlling {
        return CursorShown::Arrow;
    }
    if !is_local_mode || !has_cursor_feature {
        return CursorShown::Hidden;
    }
    current.map_or(CursorShown::Arrow, CursorShown::Shape)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ScaledCursor {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub rgba: Vec<u8>,
}

pub fn scale_cursor_rgba(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    scale: u8,
    rgba: &[u8],
) -> Option<ScaledCursor> {
    if width == 0 || height == 0 || scale == 0 {
        return None;
    }
    let src_w = usize::from(width);
    let src_h = usize::from(height);
    let length = src_w.checked_mul(src_h)?.checked_mul(4)?;
    if rgba.len() < length {
        return None;
    }
    if scale == 1 {
        return Some(ScaledCursor {
            width: u32::from(width),
            height: u32::from(height),
            hotspot_x: u32::from(hotspot_x).min(u32::from(width) - 1),
            hotspot_y: u32::from(hotspot_y).min(u32::from(height) - 1),
            rgba: rgba[..length].to_vec(),
        });
    }
    let scale_u32 = u32::from(scale);
    let out_w = ((u32::from(width) + scale_u32 / 2) / scale_u32).max(1);
    let out_h = ((u32::from(height) + scale_u32 / 2) / scale_u32).max(1);
    let hot_x = ((u32::from(hotspot_x) + scale_u32 / 2) / scale_u32).min(out_w - 1);
    let hot_y = ((u32::from(hotspot_y) + scale_u32 / 2) / scale_u32).min(out_h - 1);
    let mut out = vec![0u8; out_w as usize * out_h as usize * 4];
    for oy in 0..out_h as usize {
        let sy0 = oy * src_h / out_h as usize;
        let sy1 = ((oy + 1) * src_h / out_h as usize).max(sy0 + 1).min(src_h);
        for ox in 0..out_w as usize {
            let sx0 = ox * src_w / out_w as usize;
            let sx1 = ((ox + 1) * src_w / out_w as usize).max(sx0 + 1).min(src_w);
            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut sum_a = 0u64;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let at = (sy * src_w + sx) * 4;
                    let a = u64::from(rgba[at + 3]);
                    sum_r += u64::from(rgba[at]) * a;
                    sum_g += u64::from(rgba[at + 1]) * a;
                    sum_b += u64::from(rgba[at + 2]) * a;
                    sum_a += a;
                }
            }
            let dst = (oy * out_w as usize + ox) * 4;
            if let Some(denom) = std::num::NonZeroU64::new(sum_a) {
                let half = denom.get() / 2;
                let count = ((sx1 - sx0) * (sy1 - sy0)) as u64;
                out[dst] = ((sum_r + half) / denom).min(255) as u8;
                out[dst + 1] = ((sum_g + half) / denom).min(255) as u8;
                out[dst + 2] = ((sum_b + half) / denom).min(255) as u8;
                out[dst + 3] = ((denom.get() + count / 2) / count).min(255) as u8;
            }
        }
    }
    Some(ScaledCursor {
        width: out_w,
        height: out_h,
        hotspot_x: hot_x,
        hotspot_y: hot_y,
        rgba: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wide picture is letterboxed and a tall one pillarboxed, centred; positions map
    /// across the picture alone, and leave it only while a button is held.
    #[test]
    fn the_picture_is_fitted_and_the_pointer_mapped_across_it() {
        let wide = fit(1000.0, 1000.0, 1920, 1080).unwrap();
        assert_eq!(
            wide,
            Rect {
                x: 0.0,
                y: 218.75,
                width: 1000.0,
                height: 562.5,
            }
        );
        let tall = fit(1000.0, 500.0, 1000, 1000).unwrap();
        assert_eq!(
            tall,
            Rect {
                x: 250.0,
                y: 0.0,
                width: 500.0,
                height: 500.0,
            }
        );
        assert_eq!(fit(0.0, 500.0, 1000, 1000), None);
        assert_eq!(fit(500.0, 500.0, 0, 1000), None);

        assert_eq!(wire_point(tall, 250.0, 0.0, false), Some((0, 0)));
        assert_eq!(wire_point(tall, 750.0, 500.0, false), Some((65535, 65535)));
        assert_eq!(wire_point(tall, 500.0, 250.0, false), Some((32768, 32768)));
        assert_eq!(
            wire_point(tall, 249.0, 250.0, false),
            None,
            "in the pillarbox"
        );
        assert_eq!(wire_point(tall, 249.0, 600.0, true), Some((0, 65535)));
        assert_eq!(wire_point(tall, f64::NAN, 1.0, true), None);
    }

    #[test]
    fn buttons_reach_the_host_only_when_they_went_down_over_the_picture() {
        let mut buttons = Buttons::default();
        assert!(!buttons.release(MouseButton::Primary));
        buttons.press(MouseButton::Primary);
        buttons.press(MouseButton::Middle);
        assert!(buttons.is_any_down());
        assert!(buttons.release(MouseButton::Primary));
        assert!(!buttons.release(MouseButton::Primary));
        buttons.press(MouseButton::Secondary);
        assert_eq!(
            buttons.take_all(),
            [MouseButton::Secondary, MouseButton::Middle]
        );
        assert!(!buttons.is_any_down());
        assert_eq!(MouseButton::from_gdk(3), Some(MouseButton::Secondary));
        assert_eq!(MouseButton::from_gdk(8), Some(MouseButton::Back));
        assert_eq!(MouseButton::from_gdk(9), Some(MouseButton::Forward));
        assert_eq!(MouseButton::from_gdk(10), None);
        buttons.press(MouseButton::Back);
        buttons.press(MouseButton::Forward);
        assert_eq!(
            buttons.take_all(),
            [MouseButton::Back, MouseButton::Forward]
        );
    }

    #[test]
    fn the_hosts_cursor_shows_over_the_picture_while_input_is_live() {
        use CursorShown::{Arrow, Hidden, Shape};
        // (over the picture, controlling, local mode, cursor settled, current) -> shown
        let cases = [
            ((true, true, true, true, Some(7)), Shape(7)),
            ((true, true, true, true, None), Arrow),
            ((true, true, true, false, Some(7)), Hidden),
            ((true, true, false, true, Some(7)), Hidden),
            ((false, true, true, true, Some(7)), Arrow),
            ((true, false, true, true, Some(7)), Arrow),
            ((true, false, false, false, None), Arrow),
        ];
        for ((over, controlling, local, settled, current), shown) in cases {
            assert_eq!(
                cursor_shown(over, controlling, local, settled, current),
                shown,
                "{over} {controlling} {local} {settled} {current:?}"
            );
        }
    }

    /// One notch scrolls as far as on Windows and in the web viewer, in GDK's direction; a
    /// touchpad's pixels pass as they are.
    #[test]
    fn a_wheel_notch_is_a_hundred_wire_pixels() {
        assert_eq!(wheel_pixels(0.0, 1.0, true), (0.0, 100.0));
        assert_eq!(wheel_pixels(-0.5, -2.0, true), (-50.0, -200.0));
        assert_eq!(wheel_pixels(3.25, -7.5, false), (3.25, -7.5));
    }

    #[test]
    fn scale_cursor_rgba_downscales_hidpi_cursors_and_hotspots() {
        let solid_red = [255u8, 0, 0, 255];
        let clear = [0u8, 255, 0, 0];
        let mut rgba = Vec::new();
        for y in 0..4 {
            for x in 0..4 {
                if x < 2 && y < 2 {
                    rgba.extend_from_slice(&solid_red);
                } else {
                    rgba.extend_from_slice(&clear);
                }
            }
        }
        let scaled = scale_cursor_rgba(4, 4, 2, 2, 2, &rgba).unwrap();
        assert_eq!((scaled.width, scaled.height), (2, 2));
        assert_eq!((scaled.hotspot_x, scaled.hotspot_y), (1, 1));
        assert_eq!(&scaled.rgba[0..4], &solid_red);
        assert_eq!(&scaled.rgba[4..8], &[0, 0, 0, 0]);
        assert_eq!(&scaled.rgba[8..12], &[0, 0, 0, 0]);
        assert_eq!(&scaled.rgba[12..16], &[0, 0, 0, 0]);

        let unscaled = scale_cursor_rgba(2, 2, 1, 0, 1, &rgba[..16]).unwrap();
        assert_eq!((unscaled.width, unscaled.height), (2, 2));
        assert_eq!((unscaled.hotspot_x, unscaled.hotspot_y), (1, 0));
        assert_eq!(unscaled.rgba, rgba[..16]);

        assert_eq!(scale_cursor_rgba(4, 4, 0, 0, 0, &rgba), None);
        assert_eq!(scale_cursor_rgba(4, 4, 0, 0, 2, &rgba[..8]), None);
    }

    #[test]
    fn scale_modes_compute_fit_actual_fill_and_pointer_inverse() {
        let actual_2x = place(1000.0, 1000.0, 1920, 1080, 2.0, PictureScale::ActualSize).unwrap();
        assert_eq!(
            actual_2x,
            Rect {
                x: 20.0,
                y: 230.0,
                width: 960.0,
                height: 540.0,
            }
        );
        assert_eq!(wire_point(actual_2x, 20.0, 230.0, false), Some((0, 0)));
        assert_eq!(
            wire_point(actual_2x, 980.0, 770.0, false),
            Some((65535, 65535))
        );
        assert_eq!(wire_point(actual_2x, 10.0, 230.0, false), None);

        let filled = place(1000.0, 1000.0, 1920, 1080, 1.0, PictureScale::Fill).unwrap();
        assert!((filled.height - 1000.0).abs() < 1e-6);
        assert!((filled.width - (1920.0 * 1000.0 / 1080.0)).abs() < 1e-6);
        assert!(filled.x < 0.0);
        assert_eq!(
            wire_point(filled, 500.0, 500.0, false),
            Some((32768, 32768))
        );

        let (vp, uv) = clipped_viewport_and_uv(1000, 1000, filled).unwrap();
        assert_eq!(vp, [0, 0, 1000, 1000]);
        assert!((uv[0] - (1080.0 / 1920.0)).abs() < 1e-4);
        assert!((uv[1] - 1.0).abs() < 1e-4);
        assert!((uv[2] - ((1.0 - 1080.0 / 1920.0) / 2.0)).abs() < 1e-4);
        assert!(uv[3].abs() < 1e-6);
    }
}
