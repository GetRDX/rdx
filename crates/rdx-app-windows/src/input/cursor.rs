//! The host's cursor shapes as pixels for a Windows cursor, and which cursor shows.

/// A shape as the core gives it: RGBA with the alpha not multiplied in, rows from the top,
/// `scale` pixels to the point.
#[derive(Clone, Copy)]
pub struct Shape<'a> {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub scale: u8,
    pub rgba: &'a [u8],
}

/// A shape at the size a display draws it: BGRA with the alpha not multiplied in, rows
/// from the top.
#[derive(Debug, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub bgra: Vec<u8>,
}

/// The dots per inch of a display at 100 %, where a point is a pixel.
const POINT_DPI: u32 = 96;
/// The largest edge a cursor is made with; the core gives none larger.
const MAX_EDGE: u32 = 256;

/// The shape at the size a display of `dpi` draws it: as many points as on the host. None
/// for a shape whose pixels do not match its size.
pub fn for_display(shape: Shape<'_>, dpi: u32) -> Option<Pixels> {
    let (width, height) = (u32::from(shape.width), u32::from(shape.height));
    let is_whole = width > 0
        && height > 0
        && shape.scale > 0
        && dpi > 0
        && shape.rgba.len() == width as usize * height as usize * 4;
    if !is_whole {
        return None;
    }
    let host_dpi = POINT_DPI * u32::from(shape.scale);
    let sized = |pixels: u32| ((pixels * dpi + host_dpi / 2) / host_dpi).clamp(1, MAX_EDGE);
    let (out_width, out_height) = (sized(width), sized(height));
    let hotspot =
        |at: u16, edge: u32| ((u32::from(at) * dpi + host_dpi / 2) / host_dpi).min(edge - 1);
    let mut bgra = Vec::with_capacity(out_width as usize * out_height as usize * 4);
    for y in 0..out_height {
        for x in 0..out_width {
            let pixel = if (out_width, out_height) == (width, height) {
                let at = (y * width + x) as usize * 4;
                [
                    shape.rgba[at],
                    shape.rgba[at + 1],
                    shape.rgba[at + 2],
                    shape.rgba[at + 3],
                ]
            } else {
                sample(shape, x, y, out_width, out_height)
            };
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    Some(Pixels {
        width: out_width,
        height: out_height,
        hotspot_x: hotspot(shape.hotspot_x, out_width),
        hotspot_y: hotspot(shape.hotspot_y, out_height),
        bgra,
    })
}

/// One pixel of the resized shape, as RGBA: the four source pixels around its centre,
/// weighed by distance, with the alpha multiplied in while they are mixed.
fn sample(shape: Shape<'_>, x: u32, y: u32, out_width: u32, out_height: u32) -> [u8; 4] {
    let (width, height) = (u32::from(shape.width), u32::from(shape.height));
    let place = |at: u32, out: u32, edge: u32| {
        let centre = (f64::from(at) + 0.5) * f64::from(edge) / f64::from(out) - 0.5;
        let centre = centre.clamp(0.0, f64::from(edge - 1));
        let low = centre.floor();
        (low as u32, (low as u32 + 1).min(edge - 1), centre - low)
    };
    let (left, right, across) = place(x, out_width, width);
    let (top, bottom, down) = place(y, out_height, height);
    let corners = [
        (left, top, (1.0 - across) * (1.0 - down)),
        (right, top, across * (1.0 - down)),
        (left, bottom, (1.0 - across) * down),
        (right, bottom, across * down),
    ];
    let mut sum = [0.0f64; 4];
    for (column, row, weight) in corners {
        let at = (row * width + column) as usize * 4;
        let alpha = f64::from(shape.rgba[at + 3]);
        for (channel, total) in sum.iter_mut().take(3).enumerate() {
            *total += f64::from(shape.rgba[at + channel]) * alpha / 255.0 * weight;
        }
        sum[3] += alpha * weight;
    }
    if sum[3] <= 0.0 {
        return [0; 4];
    }
    let colour = |value: f64| (value * 255.0 / sum[3]).round().clamp(0.0, 255.0) as u8;
    [
        colour(sum[0]),
        colour(sum[1]),
        colour(sum[2]),
        sum[3].round().clamp(0.0, 255.0) as u8,
    ]
}

/// The cursor's mask bitmap: one bit a pixel from the left, set where the pixel is
/// see-through, each row padded with set bits to 16.
pub fn mask(pixels: &Pixels) -> Vec<u8> {
    let row_bytes = (pixels.width as usize).div_ceil(16) * 2;
    let mut mask = vec![0xffu8; row_bytes * pixels.height as usize];
    for y in 0..pixels.height as usize {
        for x in 0..pixels.width as usize {
            let alpha = pixels.bgra[(y * pixels.width as usize + x) * 4 + 3];
            if alpha != 0 {
                mask[y * row_bytes + x / 8] &= !(0x80u8 >> (x % 8));
            }
        }
    }
    mask
}

/// Whether what is typed and clicked in the view goes to the host: the core's `InputState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    ViewOnly,
    Released,
    Controlling,
    Paused,
}

/// What the system cursor is over the window's client area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    Arrow,
    /// No cursor: the host draws its own into the picture.
    Hidden,
    /// The host's shape of this id.
    Shape(u32),
}

/// The cursor for a pointer that is over the picture or beside it. `current` is the shape
/// the host showed last, None for its arrow; `has_cursor_feature` says that the session
/// settled `cursor`, so the host sends shapes and draws none itself.
pub fn shown(
    is_over_picture: bool,
    held: Held,
    has_cursor_feature: bool,
    current: Option<u32>,
) -> Shown {
    if !is_over_picture || held != Held::Controlling {
        return Shown::Arrow;
    }
    if !has_cursor_feature {
        return Shown::Hidden;
    }
    current.map_or(Shown::Arrow, Shown::Shape)
}
