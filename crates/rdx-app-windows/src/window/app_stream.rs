//! How a window that shows one application's window (`rdx stream`, the app-stream design) is
//! sized and moved, by the same rules as the macOS app's (`AppStream.swift`).
//!
//! The host gives its window's size in points, and a point here is a DIP: a window of a host
//! window's points has those points times this display's scale in pixels. The rules work in
//! points, so that a window moved to a display of another scale keeps its size and asks the
//! host for nothing. The person's resize goes to the host, the host's size becomes the
//! window's, and neither feeds the other. A press in the remote window's title bar is a click
//! until it travels more than 3 points, then it moves the window. The window has no frame of
//! its own at the top: a band of the top edge resizes it, and the sides and the bottom keep
//! the system's resize borders.

use crate::window::layout::Size;

/// The host window's size in points, as the host's state of it gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostPoints {
    pub width: u16,
    pub height: u16,
}

/// A size in points on this side, which need not be whole.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Points {
    pub width: f64,
    pub height: f64,
}

/// A rectangle of the screen in pixels: a monitor's work area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Which part of the window's top edge a position is on, where the window resizes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    None,
    Top,
    TopLeft,
    TopRight,
}

/// The title bar's height where the host does not say it (0): a standard macOS title bar.
pub const STANDARD_TITLE_BAR: f64 = 28.0;

/// The least size of the window in points: the application keeps its own minimum, which the
/// host reports back as the size it made.
pub const MINIMUM_POINTS: f64 = 64.0;

/// How long the person's size stands against a host state that shows another. The core sends
/// a size once it held still 300 ms, at most one each 500 ms; the host applies one at most
/// each 500 ms and says so within 250 ms.
pub const HOLD_MS: u64 = 1500;

/// How far a press in the title bar travels, in points, before it moves the window.
pub const DRAG_POINTS: f64 = 3.0;

/// The edges the host takes, in points (`rdx_input::app_window::MAX_POINTS`).
const MAXIMUM_POINTS: f64 = 16384.0;

/// The dots per inch of a display at 100 %, where a point is a pixel.
const POINT_DPI: f64 = 96.0;

/// `pixels` of a display of `dpi` in points.
pub fn points_of(pixels: Size, dpi: u32) -> Points {
    let dpi = f64::from(dpi.max(1));
    Points {
        width: f64::from(pixels.width) * POINT_DPI / dpi,
        height: f64::from(pixels.height) * POINT_DPI / dpi,
    }
}

/// `points` in whole pixels of a display of `dpi`.
pub fn pixels_of(points: Points, dpi: u32) -> Size {
    let pixels = |points: f64| (points * f64::from(dpi) / POINT_DPI).round().max(0.0) as u32;
    Size {
        width: pixels(points.width),
        height: pixels(points.height),
    }
}

/// The window's size for a host window of `host` points: those points where `available`
/// holds them, otherwise smaller with the same shape, in whole points. None for a window that
/// has no size yet.
pub fn content_size(host: HostPoints, available: Points) -> Option<Points> {
    if host.width == 0 || host.height == 0 || available.width < 1.0 || available.height < 1.0 {
        return None;
    }
    let width = f64::from(host.width);
    let height = f64::from(host.height);
    let shrink = (available.width / width)
        .min(available.height / height)
        .min(1.0);
    Some(Points {
        width: whole_points(width * shrink, available.width),
        height: whole_points(height * shrink, available.height),
    })
}

/// `value` in whole points, at least 1 and no more than `limit` holds. A product such as
/// 2001 × (870 / 2001) can land a hair under the whole edge it stands for, which counts as
/// that edge.
fn whole_points(value: f64, limit: f64) -> f64 {
    let nearest = value.round();
    let whole = if (value - nearest).abs() < 0.001 {
        nearest
    } else {
        value.floor()
    };
    whole.min(limit.floor()).max(1.0)
}

/// The host points to ask for a size of `content` points: whole points within the host's
/// range.
fn asked_points(content: Points) -> Option<HostPoints> {
    if !content.width.is_finite() || !content.height.is_finite() {
        return None;
    }
    let edge = |points: f64| points.round().clamp(1.0, MAXIMUM_POINTS) as u16;
    Some(HostPoints {
        width: edge(content.width),
        height: edge(content.height),
    })
}

/// Two sizes are the same window size when they differ by less than half a point.
fn is_same(one: Points, other: Points) -> bool {
    (one.width - other.width).abs() < 0.5 && (one.height - other.height).abs() < 0.5
}

/// Whether `y` pixels below the top of a picture `client_height` pixels high falls in the
/// remote window's title bar, which the host gives in its own points (`reported`, 0 when
/// unknown).
pub fn title_bar_contains(y: f64, reported: u16, host: HostPoints, client_height: f64) -> bool {
    let bar = if reported == 0 {
        STANDARD_TITLE_BAR
    } else {
        f64::from(reported)
    };
    let scale = if host.height > 0 {
        client_height / f64::from(host.height)
    } else {
        1.0
    };
    y >= 0.0 && y < bar * scale
}

/// The two ways the window changes size, kept apart so that neither feeds the other: the
/// host says the size its window has, and the window takes it; the person resizes the window,
/// and the host is asked for that size. A size the window took from the host is never asked
/// back, and a size the person asked for is held against the host's older states for
/// [`HOLD_MS`], after which the host's size wins (an application that keeps a minimum of its
/// own makes another size than the one asked for).
#[derive(Default)]
pub struct AppWindowSizing {
    /// The size the person asked for last and when, until the host made it or the hold ended.
    asked: Option<(HostPoints, u64)>,
    /// The size the window last took from the host.
    taken: Option<Points>,
}

impl AppWindowSizing {
    /// The window became `content` points at `now`, by anything but taking the host's size:
    /// the size to ask the host for, or None.
    pub fn resized(&mut self, content: Points, now: u64) -> Option<HostPoints> {
        let is_taken = self.taken.is_some_and(|taken| is_same(content, taken));
        if self.asked.is_none() && is_taken {
            return None;
        }
        let size = asked_points(content)?;
        if self.asked.is_some_and(|(asked, _)| asked == size) {
            return None;
        }
        self.asked = Some((size, now));
        Some(size)
    }

    /// The size the window should take for a host window of `host` points, or None where it
    /// keeps its size: while the person drags its edge, while a size they asked for may still
    /// come, and where it has that size already.
    pub fn target(
        &mut self,
        host: HostPoints,
        current: Points,
        available: Points,
        is_live_resizing: bool,
        now: u64,
    ) -> Option<Points> {
        if is_live_resizing {
            return None;
        }
        let fit = content_size(host, available)?;
        if let Some((asked, at)) = self.asked {
            if asked != host && now < at.saturating_add(HOLD_MS) {
                return None;
            }
            self.asked = None;
        }
        self.taken = Some(fit);
        (!is_same(fit, current)).then_some(fit)
    }
}

/// A press in the remote window's title bar, which is part of the picture: a click goes to
/// the host, and a press that travels more than [`DRAG_POINTS`] moves this window instead.
/// Positions are on the screen, in pixels.
#[derive(Clone, Copy)]
pub struct TitleBarPress {
    start: (i32, i32),
    is_dragging: bool,
}

impl TitleBarPress {
    pub fn new(start: (i32, i32)) -> Self {
        Self {
            start,
            is_dragging: false,
        }
    }

    /// The pointer is at `to` on a display of `dpi`: whether the press is a drag now. Once it
    /// is one it stays one.
    pub fn moved(&mut self, to: (i32, i32), dpi: u32) -> bool {
        let across = f64::from(to.0) - f64::from(self.start.0);
        let down = f64::from(to.1) - f64::from(self.start.1);
        let distance = DRAG_POINTS * f64::from(dpi) / POINT_DPI;
        if across.hypot(down) > distance {
            self.is_dragging = true;
        }
        self.is_dragging
    }
}

/// The part of the top edge that `at` (client pixels) is on, in a client area `width` pixels
/// wide whose top `band` pixels resize the window, and whose first and last `corner` pixels of
/// that band resize it both ways. The sides and the bottom keep the system's own resize
/// borders, outside the client area.
pub fn top_edge_at(at: (i32, i32), width: i32, band: i32, corner: i32) -> Edge {
    let (x, y) = at;
    if !(0..width).contains(&x) || !(0..band).contains(&y) {
        return Edge::None;
    }
    if x < corner {
        Edge::TopLeft
    } else if x >= width - corner {
        Edge::TopRight
    } else {
        Edge::Top
    }
}

/// Where a window of `size` pixels whose top left is `origin` stands to be inside `work`:
/// moved only as far as it takes, its top left at the area's where it is larger.
pub fn kept_inside(origin: (i32, i32), size: Size, work: Area) -> (i32, i32) {
    let (width, height) = signed(size);
    (
        origin.0.min(work.right - width).max(work.left),
        origin.1.min(work.bottom - height).max(work.top),
    )
}

/// The top left of a window of `size` pixels centred in `work`.
pub fn centred(size: Size, work: Area) -> (i32, i32) {
    let (width, height) = signed(size);
    (
        work.left + ((work.right - work.left - width) / 2).max(0),
        work.top + ((work.bottom - work.top - height) / 2).max(0),
    )
}

/// The tab that shows and hides the pill, in points: a small notch on the top edge.
pub const TAB_POINTS: Points = Points {
    width: 36.0,
    height: 10.0,
};

/// Where the tab stands on the screen, in pixels, and whether it is inside the picture's top
/// edge rather than above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabPlace {
    pub rect: Area,
    pub is_inside: bool,
}

/// The tab for a picture whose client area is `client` (screen pixels) on a display of
/// `dpi`: centred on its top edge and just above it, where it covers none of the
/// application's window. A maximised window, or one with no room above it in `work`, has the
/// tab just inside its top edge.
pub fn tab_place(client: Area, work: Area, is_maximised: bool, dpi: u32) -> TabPlace {
    let size = pixels_of(TAB_POINTS, dpi);
    let (width, height) = signed(size);
    let left = client.left + (client.right - client.left - width) / 2;
    let is_inside = is_maximised || client.top - height < work.top;
    let top = if is_inside {
        client.top
    } else {
        client.top - height
    };
    TabPlace {
        rect: Area {
            left,
            top,
            right: left + width,
            bottom: top + height,
        },
        is_inside,
    }
}

/// The caption bar's height in points: Windows 11's.
pub const CAPTION_POINTS: f64 = 32.0;

/// One caption button's width in points: Windows 11's.
pub const CAPTION_BUTTON_POINTS: f64 = 46.0;

/// How much of the window's top edge, in points, brings the caption bar up.
pub const REVEAL_POINTS: f64 = 4.0;

/// How long the pointer may stay away from the bar and the edge before the bar hides.
pub const CAPTION_HIDE_MS: u64 = 400;

/// How long the bar stays up from the moment the top edge reveals it, wherever the pointer goes.
pub const CAPTION_HOLD_MS: u64 = 5000;

/// The caption bar's buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionButton {
    Minimize,
    Maximize,
    Close,
}

/// The buttons from the bar's left to its right edge, where they stand at.
pub const CAPTION_BUTTONS: [CaptionButton; 3] = [
    CaptionButton::Minimize,
    CaptionButton::Maximize,
    CaptionButton::Close,
];

/// Where the pointer is against the caption bar and the edge that brings it up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionPointer {
    Away,
    Edge,
    Bar,
}

/// What a position on the bar is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionHit {
    /// The window's own resize band above the bar's face: the press goes to the window.
    Through,
    /// The icon, the title and the empty bar: a press moves the window.
    Title,
    Button(CaptionButton),
}

/// Where the caption bar stands on the screen for a picture whose client area is `client`
/// (screen pixels) on a display of `dpi`: across its top edge, over the application's title bar.
pub fn caption_place(client: Area, dpi: u32) -> Area {
    let height = signed(pixels_of(
        Points {
            width: 0.0,
            height: CAPTION_POINTS,
        },
        dpi,
    ))
    .1;
    Area {
        bottom: (client.top + height).min(client.bottom),
        ..client
    }
}

/// Where `pointer` (screen pixels) is against the bar of a picture whose client area is
/// `client`: on the top edge that brings the bar up, on the rest of the bar, or neither.
pub fn caption_pointer(pointer: (i32, i32), client: Area, dpi: u32) -> CaptionPointer {
    let bar = caption_place(client, dpi);
    let (x, y) = pointer;
    if !(bar.left..bar.right).contains(&x) || !(bar.top..bar.bottom).contains(&y) {
        return CaptionPointer::Away;
    }
    let edge = signed(pixels_of(
        Points {
            width: 0.0,
            height: REVEAL_POINTS,
        },
        dpi,
    ))
    .1
    .max(1);
    if y < bar.top + edge {
        CaptionPointer::Edge
    } else {
        CaptionPointer::Bar
    }
}

/// One caption button's width on a bar `width` pixels wide: Windows 11's, or a third of a
/// bar too narrow for three.
fn caption_button_width(width: i32, dpi: u32) -> i32 {
    let wide = signed(pixels_of(
        Points {
            width: CAPTION_BUTTON_POINTS,
            height: 0.0,
        },
        dpi,
    ))
    .0;
    wide.min(width / 3).max(0)
}

/// The columns, from `left` to just before `right`, that `button` takes on a bar `width`
/// pixels wide.
pub fn caption_button_span(button: CaptionButton, width: i32, dpi: u32) -> (i32, i32) {
    let each = caption_button_width(width, dpi);
    let from_right = match button {
        CaptionButton::Close => 1,
        CaptionButton::Maximize => 2,
        CaptionButton::Minimize => 3,
    };
    (width - each * from_right, width - each * (from_right - 1))
}

/// What `at` (pixels from the bar's top left) is on a bar `width` pixels wide. The top
/// `through` pixels of a window that has a resize border there belong to the window.
pub fn caption_hit(at: (i32, i32), width: i32, dpi: u32, through: i32) -> CaptionHit {
    let (x, y) = at;
    if y < through {
        return CaptionHit::Through;
    }
    CAPTION_BUTTONS
        .into_iter()
        .find(|&button| {
            let (left, right) = caption_button_span(button, width, dpi);
            (left..right).contains(&x)
        })
        .map_or(CaptionHit::Title, CaptionHit::Button)
}

/// The glyph of `button` in Segoe Fluent Icons, which Segoe MDL2 Assets shares: the middle
/// button restores a maximised window.
pub fn caption_glyph(button: CaptionButton, is_maximised: bool) -> char {
    match (button, is_maximised) {
        (CaptionButton::Minimize, _) => '\u{E921}',
        (CaptionButton::Maximize, false) => '\u{E922}',
        (CaptionButton::Maximize, true) => '\u{E923}',
        (CaptionButton::Close, _) => '\u{E8BB}',
    }
}

/// Whether the caption bar shows, as the pointer comes and goes: the top edge brings it up,
/// the bar keeps it, and it goes [`CAPTION_HIDE_MS`] after the pointer left both, but never
/// before [`CAPTION_HOLD_MS`] have passed since the edge revealed it.
#[derive(Default)]
pub struct CaptionReveal {
    is_shown: bool,
    shown_at: u64,
    away_since: Option<u64>,
}

impl CaptionReveal {
    /// The pointer is `pointer` at `now`, and the window is fit to show the bar or not
    /// (`is_allowed`): whether the bar shows.
    pub fn update(&mut self, is_allowed: bool, pointer: CaptionPointer, now: u64) -> bool {
        if !is_allowed {
            *self = Self::default();
            return false;
        }
        match (self.is_shown, pointer) {
            (false, CaptionPointer::Edge) => {
                self.is_shown = true;
                self.shown_at = now;
                self.away_since = None;
            }
            (false, _) => {}
            (true, CaptionPointer::Away) => {
                let since = *self.away_since.get_or_insert(now);
                let is_held = now.saturating_sub(self.shown_at) < CAPTION_HOLD_MS;
                if !is_held && now.saturating_sub(since) >= CAPTION_HIDE_MS {
                    *self = Self::default();
                }
            }
            (true, _) => self.away_since = None,
        }
        self.is_shown
    }
}

fn signed(size: Size) -> (i32, i32) {
    let edge = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
    (edge(size.width), edge(size.height))
}

/// What every taskbar id of a window that shows one application's window starts with.
const MODEL_ID_PREFIX: &str = "RDX.Stream.";
/// The longest taskbar id (AppUserModelID) Windows takes.
const MAX_MODEL_ID: usize = 128;

/// The taskbar id of a window that shows the application of bundle identifier `app`, which
/// gives it a taskbar button of its own, shared with windows of the same application: the
/// prefix and the identifier, with anything but letters, digits, `-` and `.` made a `-`, cut
/// to the 128 characters Windows takes.
pub fn stream_model_id(app: &str) -> String {
    let kept = app.chars().map(|character| {
        let is_kept = character.is_ascii_alphanumeric() || matches!(character, '-' | '.');
        if is_kept {
            character
        } else {
            '-'
        }
    });
    MODEL_ID_PREFIX
        .chars()
        .chain(kept)
        .take(MAX_MODEL_ID)
        .collect()
}

#[cfg(test)]
mod tests;
