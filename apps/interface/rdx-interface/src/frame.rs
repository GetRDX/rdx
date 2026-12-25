//! The window's own frame, drawn where the desktop draws none.
//!
//! GNOME's Wayland session offers no server-side decorations, so GPUI reports
//! [`Decorations::Client`] and expects the app to draw the title bar, the window's edge and
//! the band the pointer resizes it by. [`framed`] wraps the home window's element in them and
//! passes it through unchanged wherever the desktop draws its own (`Decorations::Server`: KDE,
//! wlroots compositors with xdg-decoration, X11 by default, macOS and Windows). It is drawn
//! only on a free desktop (Linux or FreeBSD), so macOS and Windows never draw one even if GPUI
//! ever reported `Client` there.
//!
//! Layout: an invisible resize band of `space/s` outside the visible window on each side that
//! is not tiled (reported to GPUI with `set_client_inset`, mirrored here by padding on the same
//! sides), the visible window inside it with a hairline edge in `border/strong` on those sides,
//! and in it a title bar row of `size/target` above the content. The bar is a row of its own,
//! never laid over the content. Its controls are `size/target` square, in rem like the kit's
//! targets, so the text size reaches them.
//!
//! The title bar's buttons are not Tab stops: GTK 4's window controls take no keyboard focus,
//! the desktop's own keys (Alt+F4, Super+Up) do the same work, and a stop would change the home
//! window's Tab order. They act on a click and on the accessibility Click request.

use crate::appearance::rem;
use crate::kit::{Kit, size};
use gpui::{
    AccessibleAction, AnyElement, App, Bounds, CursorStyle, Decorations, DispatchPhase,
    HitboxBehavior, Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement, PathBuilder, Pixels, Point, ResizeEdge, Role, Size,
    StatefulInteractiveElement, Styled, Tiling, Window, WindowButton, WindowButtonLayout, canvas,
    div, point, prelude::FluentBuilder, px,
};
use rdx_app::look;
use rdx_words::{app, interface};

/// Whether this build runs on a desktop where a window may have to draw its own frame.
pub const IS_FREE_DESKTOP: bool = cfg!(any(target_os = "linux", target_os = "freebsd"));

/// A glyph's side, in points (about 10 pt, centred in its button).
const GLYPH: u16 = 10;
/// What the buttons fall back on where the desktop names none.
const DEFAULT_LAYOUT: WindowButtonLayout = WindowButtonLayout {
    left: [None; 3],
    right: [
        Some(WindowButton::Minimize),
        Some(WindowButton::Maximize),
        Some(WindowButton::Close),
    ],
};

/// The tiling to draw the frame for, or nothing where the frame is not drawn: only a window
/// the desktop asks to draw its own decorations, on a free desktop.
pub fn drawn_for(decorations: Decorations, is_free_desktop: bool) -> Option<Tiling> {
    match decorations {
        Decorations::Client { tiling } if is_free_desktop => Some(tiling),
        Decorations::Client { .. } | Decorations::Server => None,
    }
}

/// The width the layout measures: the window's viewport, less the band and the edge on each
/// side that the frame draws, when it is drawn for `tiling`.
pub fn inner_width(viewport_width: f32, tiling: Option<Tiling>) -> f32 {
    let Some(tiling) = tiling else {
        return viewport_width;
    };
    let metrics = look::metrics();
    let per_side = f32::from(metrics.space_s + metrics.rule_hairline);
    let untiled = [tiling.left, tiling.right]
        .into_iter()
        .filter(|is_tiled| !is_tiled)
        .count();
    viewport_width - per_side * untiled as f32
}

/// The width of the space `window`'s content has, for the layout's width rule: inside the frame
/// where one is drawn.
pub fn content_width(window: &Window) -> f32 {
    inner_width(
        f32::from(window.viewport_size().width),
        drawn_for(window.window_decorations(), IS_FREE_DESKTOP),
    )
}

/// Which end of an axis a point is at.
#[derive(Clone, Copy)]
enum End {
    Start,
    Finish,
}

/// The end of an axis `at` lies within `reach` of, counting only an end that is not tiled.
fn end_within(at: Pixels, length: Pixels, reach: Pixels, are_tiled: (bool, bool)) -> Option<End> {
    let (is_start_tiled, is_finish_tiled) = are_tiled;
    if !is_start_tiled && at < reach {
        Some(End::Start)
    } else if !is_finish_tiled && at >= length - reach {
        Some(End::Finish)
    } else {
        None
    }
}

/// The edge or corner a press at `point` (in the window's own coordinates, `window` its whole
/// surface) resizes from: a point in the invisible `band` outside the visible window on an edge
/// that is not tiled. A point in a band within `corner` of the perpendicular edge counts as that
/// corner, if that edge is not tiled either. A point inside the visible window, or on a tiled
/// edge, resizes nothing.
pub fn resize_edge(
    point: Point<Pixels>,
    window: Size<Pixels>,
    tiling: Tiling,
    band: Pixels,
    corner: Pixels,
) -> Option<ResizeEdge> {
    let vertical = (tiling.top, tiling.bottom);
    let horizontal = (tiling.left, tiling.right);
    let in_vertical = end_within(point.y, window.height, band, vertical);
    let in_horizontal = end_within(point.x, window.width, band, horizontal);
    if in_vertical.is_none() && in_horizontal.is_none() {
        return None;
    }
    let near_vertical = end_within(point.y, window.height, corner, vertical);
    let near_horizontal = end_within(point.x, window.width, corner, horizontal);
    match (
        in_vertical.or(near_vertical),
        in_horizontal.or(near_horizontal),
    ) {
        (Some(End::Start), Some(End::Start)) => Some(ResizeEdge::TopLeft),
        (Some(End::Start), Some(End::Finish)) => Some(ResizeEdge::TopRight),
        (Some(End::Finish), Some(End::Start)) => Some(ResizeEdge::BottomLeft),
        (Some(End::Finish), Some(End::Finish)) => Some(ResizeEdge::BottomRight),
        (Some(End::Start), None) => Some(ResizeEdge::Top),
        (Some(End::Finish), None) => Some(ResizeEdge::Bottom),
        (None, Some(End::Start)) => Some(ResizeEdge::Left),
        (None, Some(End::Finish)) => Some(ResizeEdge::Right),
        (None, None) => None,
    }
}

fn cursor_for(edge: ResizeEdge) -> CursorStyle {
    match edge {
        ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
        ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
    }
}

/// What the window lets its title bar offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offered {
    pub can_minimize: bool,
    pub can_maximize: bool,
}

/// The buttons of the title bar, from the left and the right.
#[derive(Debug, PartialEq, Eq)]
pub struct Buttons {
    pub left: Vec<WindowButton>,
    pub right: Vec<WindowButton>,
}

/// The title bar's buttons: the desktop's layout (GNOME's `button-layout`; its default
/// `appmenu:close` gives a close button on the right only), or minimize, maximize and close on
/// the right where it names none. Minimize and maximize are dropped where the window cannot use
/// them. Close always stays: a layout without one gets it after the others on the right, so the
/// bar always has a way to close the window.
pub fn buttons(layout: Option<WindowButtonLayout>, offered: Offered) -> Buttons {
    let layout = layout
        .filter(|layout| layout.left.iter().chain(&layout.right).any(Option::is_some))
        .unwrap_or(DEFAULT_LAYOUT);
    let keep = |side: [Option<WindowButton>; 3]| -> Vec<WindowButton> {
        side.into_iter()
            .flatten()
            .filter(|button| match button {
                WindowButton::Minimize => offered.can_minimize,
                WindowButton::Maximize => offered.can_maximize,
                WindowButton::Close => true,
            })
            .collect()
    };
    let mut buttons = Buttons {
        left: keep(layout.left),
        right: keep(layout.right),
    };
    let has_close = buttons
        .left
        .iter()
        .chain(&buttons.right)
        .any(|button| *button == WindowButton::Close);
    if !has_close {
        buttons.right.push(WindowButton::Close);
    }
    buttons
}

/// A button's accessible name, in the apps' shared words. Maximize is Restore while the window
/// is maximized.
pub fn button_name(button: WindowButton, is_maximized: bool) -> &'static str {
    match (button, is_maximized) {
        (WindowButton::Minimize, _) => app::MINIMIZE,
        (WindowButton::Maximize, false) => app::MAXIMIZE,
        (WindowButton::Maximize, true) => app::RESTORE,
        (WindowButton::Close, _) => app::CLOSE,
    }
}

/// What a left press on the title bar does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarPress {
    /// The second press of a double click: maximize or restore, as GTK's own title bar does.
    Zoom,
    /// Any other press: arm a move, which the first motion while armed starts.
    ArmMove,
}

/// What a left press on the title bar does, given its click count. The second press zooms where
/// the window can, and that press arms no move, so motion after it never drags the window it
/// just maximized.
pub fn bar_press(click_count: usize, can_zoom: bool) -> BarPress {
    if can_zoom && click_count == 2 {
        BarPress::Zoom
    } else {
        BarPress::ArmMove
    }
}

/// Wraps the home window's `content` in the window's own frame where the desktop draws none, and
/// returns it unchanged where it does. The frame wraps the whole root, sheets and covers
/// included, so the bar stays usable while a sheet is open.
pub fn framed(kit: &Kit, content: AnyElement, window: &mut Window, cx: &mut App) -> AnyElement {
    let Some(tiling) = drawn_for(window.window_decorations(), IS_FREE_DESKTOP) else {
        return content;
    };
    let band = size(kit.metrics.space_s);
    let edge = size(kit.metrics.rule_hairline);
    window.set_client_inset(band);
    let bar = title_bar(kit, window, cx);
    // The visible window: its edge on each side that is not tiled, the bar, a hairline under it
    // and the content in the rest. The band around it has no background, so it stays clear.
    let visible = div()
        .size_full()
        .flex()
        .flex_col()
        .border_color(kit.colour("border/strong"))
        .when(!tiling.top, |visible| visible.border_t(edge))
        .when(!tiling.bottom, |visible| visible.border_b(edge))
        .when(!tiling.left, |visible| visible.border_l(edge))
        .when(!tiling.right, |visible| visible.border_r(edge))
        .child(bar)
        .child(kit.rule(kit.metrics.rule_hairline, "border/subtle"))
        .child(div().flex().flex_col().flex_1().min_h_0().child(content));
    div()
        .relative()
        .size_full()
        .child(resize_band(tiling, band, size(kit.metrics.space_l)))
        .child(
            div()
                .size_full()
                .when(!tiling.top, |frame| frame.pt(band))
                .when(!tiling.bottom, |frame| frame.pb(band))
                .when(!tiling.left, |frame| frame.pl(band))
                .when(!tiling.right, |frame| frame.pr(band))
                .child(visible),
        )
        .into_any_element()
}

/// The band's behaviour, over the whole window and under its content: the matching resize
/// cursor while the pointer is over the band, and a left press in it starts the resize. The
/// window is redrawn only when the pointer crosses from one edge (or none) to another, so the
/// cursor follows without a redraw for every motion.
fn resize_band(tiling: Tiling, band: Pixels, corner: Pixels) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            let edge_at = move |position: Point<Pixels>| {
                resize_edge(position - bounds.origin, bounds.size, tiling, band, corner)
            };
            let current = edge_at(window.mouse_position());
            if let Some(edge) = current {
                window.set_cursor_style(cursor_for(edge), &hitbox);
            }
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
                if phase == DispatchPhase::Capture && edge_at(event.position) != current {
                    window.refresh();
                }
            });
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && let Some(edge) = edge_at(event.position)
                {
                    window.start_window_resize(edge);
                }
            });
        },
    )
    .absolute()
    .size_full()
}

/// The title bar: the left buttons, the window's title and the right buttons, in a row of
/// `size/target`. One accessibility node named by the window's title, which the drawn title
/// (text with no id, so no node of its own) does not repeat.
///
/// A left press on the bar arms a move and the first motion while armed starts it (Zed's title
/// bar does the same). A double click maximizes or restores where the window can, on its second
/// press as GTK's own title bar does, and that press arms no move. A right press opens the window
/// menu where the platform has one. A press on a button never arms a move. The bar has no click
/// listener, so its accessibility node offers no action: a single activation of a title bar does
/// nothing, and maximize stays reachable through the Maximize button, Super+Up and the window
/// menu.
fn title_bar(kit: &Kit, window: &mut Window, cx: &mut App) -> AnyElement {
    let controls = window.window_controls();
    let offered = Offered {
        can_minimize: controls.minimize && window.is_minimizable(),
        can_maximize: controls.maximize && window.is_resizable(),
    };
    let Buttons { left, right } = buttons(cx.button_layout(), offered);
    let is_maximized = window.is_maximized();
    let armed = window.use_keyed_state("frame-move-armed", cx, |_, _| false);
    let (on_press, on_motion, on_release) = (armed.clone(), armed.clone(), armed);
    let has_menu = controls.window_menu;
    let can_zoom = offered.can_maximize;
    let title = kit
        .typed(div(), kit.types.label)
        .flex_1()
        .min_w_0()
        .px(size(kit.metrics.space_l))
        .truncate()
        .text_color(kit.colour("fg/primary"))
        .child(interface::WINDOW_TITLE);
    div()
        .id("title-bar")
        .role(Role::TitleBar)
        .aria_label(interface::WINDOW_TITLE)
        .flex()
        .flex_none()
        .items_center()
        .w_full()
        .h(rem(kit.metrics.target))
        .bg(kit.colour("bg/base"))
        .on_mouse_down(MouseButton::Left, move |event, window, cx| match bar_press(
            event.click_count,
            can_zoom,
        ) {
            BarPress::Zoom => window.zoom_window(),
            BarPress::ArmMove => on_press.update(cx, |is_armed, _| *is_armed = true),
        })
        .on_mouse_move(move |event, window, cx| {
            if event.pressed_button == Some(MouseButton::Left) && *on_motion.read(cx) {
                on_motion.update(cx, |is_armed, _| *is_armed = false);
                window.start_window_move();
            }
        })
        .on_mouse_up(MouseButton::Left, move |_, _, cx| {
            on_release.update(cx, |is_armed, _| *is_armed = false)
        })
        .when(has_menu, |bar| {
            bar.on_mouse_down(MouseButton::Right, |event, window, _| {
                window.show_window_menu(event.position)
            })
        })
        .children(
            left.into_iter()
                .map(|button| control(kit, button, is_maximized)),
        )
        .child(title)
        .children(
            right
                .into_iter()
                .map(|button| control(kit, button, is_maximized)),
        )
        .into_any_element()
}

/// What a title bar button does.
fn act(button: WindowButton, window: &mut Window) {
    match button {
        WindowButton::Minimize => window.minimize_window(),
        WindowButton::Maximize => window.zoom_window(),
        // The path a compositor's close takes when no should-close callback is set.
        WindowButton::Close => window.remove_window(),
    }
}

/// One title bar button: a square of `size/target`, a button named in the apps' words, with its
/// glyph, and on hover a fill and a hairline outline in `border/strong` (the outline's width is
/// set at rest, so hovering shifts nothing). Not a Tab stop. It acts on a click and on the
/// accessibility Click request, and a left press on it stops there so it never arms a move.
fn control(kit: &Kit, button: WindowButton, is_maximized: bool) -> AnyElement {
    let hover = kit.colour("bg/hover");
    let outline = kit.colour("border/strong");
    let ink = kit.colour("fg/primary");
    let stroke = size(kit.metrics.rule_hairline);
    div()
        .id(button.id())
        .role(Role::Button)
        .aria_label(button_name(button, is_maximized))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(rem(kit.metrics.target))
        .border(stroke)
        .hover(move |style| style.bg(hover).border_color(outline))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, _| act(button, window))
        .on_a11y_action(AccessibleAction::Click, move |_, window, _| {
            act(button, window)
        })
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    paint_glyph(window, bounds, button, is_maximized, ink, stroke)
                },
            )
            .flex_none()
            .size(rem(GLYPH)),
        )
        .into_any_element()
}

/// The strokes of a glyph in a square of `side`, each a run of points and whether it closes on
/// itself. Coordinates sit on half pixels, so a hairline is one crisp device pixel at a scale
/// of one.
fn glyph_strokes(
    button: WindowButton,
    is_maximized: bool,
    side: f32,
) -> Vec<(bool, Vec<(f32, f32)>)> {
    const HALF: f32 = 0.5;
    let (low, high) = (HALF, side - HALF);
    match (button, is_maximized) {
        (WindowButton::Minimize, _) => {
            let middle = (side / 2.).floor() + HALF;
            vec![(false, vec![(0., middle), (side, middle)])]
        }
        (WindowButton::Maximize, false) => vec![(
            true,
            vec![(low, low), (high, low), (high, high), (low, high)],
        )],
        (WindowButton::Maximize, true) => {
            let offset = (side / 5.).round();
            vec![
                (
                    true,
                    vec![
                        (low, low + offset),
                        (high - offset, low + offset),
                        (high - offset, high),
                        (low, high),
                    ],
                ),
                (
                    false,
                    vec![
                        (low + offset, low + offset),
                        (low + offset, low),
                        (high, low),
                        (high, high - offset),
                        (high - offset, high - offset),
                    ],
                ),
            ]
        }
        (WindowButton::Close, _) => vec![
            (false, vec![(0., 0.), (side, side)]),
            (false, vec![(side, 0.), (0., side)]),
        ],
    }
}

fn paint_glyph(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    button: WindowButton,
    is_maximized: bool,
    ink: Hsla,
    stroke: Pixels,
) {
    let side = f32::from(bounds.size.width.min(bounds.size.height)).floor();
    let left = f32::from(bounds.origin.x).round();
    let top = f32::from(bounds.origin.y).round();
    let mut builder = PathBuilder::stroke(stroke);
    for (is_closed, points) in glyph_strokes(button, is_maximized, side) {
        for (index, (x, y)) in points.into_iter().enumerate() {
            let at = point(px(left + x), px(top + y));
            if index == 0 {
                builder.move_to(at);
            } else {
                builder.line_to(at);
            }
        }
        if is_closed {
            builder.close();
        }
    }
    // A glyph that cannot be built is left undrawn: its button keeps its name and still works.
    if let Ok(path) = builder.build() {
        window.paint_path(path, ink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{MAX_BUTTONS_PER_SIDE, point, px, size};

    const BAND: f32 = 8.;
    const CORNER: f32 = 16.;

    fn edge_at(x: f32, y: f32, tiling: Tiling) -> Option<ResizeEdge> {
        resize_edge(
            point(px(x), px(y)),
            size(px(800.), px(600.)),
            tiling,
            px(BAND),
            px(CORNER),
        )
    }

    fn layout(left: &[WindowButton], right: &[WindowButton]) -> WindowButtonLayout {
        let side = |buttons: &[WindowButton]| {
            let mut side = [None; MAX_BUTTONS_PER_SIDE];
            for (slot, button) in side.iter_mut().zip(buttons) {
                *slot = Some(*button);
            }
            side
        };
        WindowButtonLayout {
            left: side(left),
            right: side(right),
        }
    }

    #[test]
    fn a_double_press_zooms_where_the_window_can_and_any_other_press_arms_a_move() {
        for (click_count, can_zoom, expected) in [
            (1, true, BarPress::ArmMove),
            (2, true, BarPress::Zoom),
            (2, false, BarPress::ArmMove),
            (3, true, BarPress::ArmMove),
        ] {
            assert_eq!(bar_press(click_count, can_zoom), expected);
        }
    }

    const ALL: Offered = Offered {
        can_minimize: true,
        can_maximize: true,
    };

    fn client(tiling: Tiling) -> Decorations {
        Decorations::Client { tiling }
    }

    /// The window draws its frame only where the desktop asks the window to and the build is
    /// for a free desktop: a desktop that draws its own title bar (`Server`) keeps it, and macOS
    /// and Windows never draw one.
    #[test]
    fn the_frame_is_drawn_only_for_client_decorations_on_a_free_desktop() {
        let tiling = Tiling {
            left: true,
            ..Tiling::default()
        };
        assert_eq!(drawn_for(Decorations::Server, true), None);
        assert_eq!(drawn_for(Decorations::Server, false), None);
        assert_eq!(drawn_for(client(tiling), false), None);
        assert_eq!(drawn_for(client(tiling), true), Some(tiling));
    }

    #[test]
    fn a_point_in_a_band_resizes_from_that_edge_or_corner() {
        let none = Tiling::default();
        for (x, y, edge) in [
            (400., 3., ResizeEdge::Top),
            (400., 597., ResizeEdge::Bottom),
            (3., 300., ResizeEdge::Left),
            (797., 300., ResizeEdge::Right),
            (3., 3., ResizeEdge::TopLeft),
            (797., 3., ResizeEdge::TopRight),
            (3., 597., ResizeEdge::BottomLeft),
            (797., 597., ResizeEdge::BottomRight),
            // Within a corner's reach along the top or bottom band, or along a side band.
            (12., 3., ResizeEdge::TopLeft),
            (788., 597., ResizeEdge::BottomRight),
            (3., 12., ResizeEdge::TopLeft),
            (797., 588., ResizeEdge::BottomRight),
            // Past the reach, the edge itself.
            (20., 3., ResizeEdge::Top),
            (3., 20., ResizeEdge::Left),
        ] {
            assert_eq!(edge_at(x, y, none), Some(edge), "({x}, {y})");
        }
    }

    /// The band is outside the visible window: a point in the visible window resizes nothing,
    /// even within a corner's reach of its edge.
    #[test]
    fn a_point_inside_the_visible_window_resizes_nothing() {
        let none = Tiling::default();
        for (x, y) in [
            (400., 300.),
            (8., 300.),
            (791., 300.),
            (12., 12.),
            (400., 8.),
        ] {
            assert_eq!(edge_at(x, y, none), None, "({x}, {y})");
        }
        // The band's inner boundary is exactly the visible window's edge.
        assert_eq!(edge_at(792., 300., none), Some(ResizeEdge::Right));
    }

    #[test]
    fn a_tiled_edge_has_no_band_and_makes_no_corner() {
        let left = Tiling {
            left: true,
            ..Tiling::default()
        };
        assert_eq!(edge_at(3., 300., left), None);
        assert_eq!(edge_at(3., 3., left), Some(ResizeEdge::Top));
        assert_eq!(edge_at(400., 3., left), Some(ResizeEdge::Top));
        let top = Tiling {
            top: true,
            ..Tiling::default()
        };
        assert_eq!(edge_at(400., 3., top), None);
        assert_eq!(edge_at(3., 3., top), Some(ResizeEdge::Left));
    }

    /// A maximized or fullscreen window is reported tiled on all four sides.
    #[test]
    fn a_window_tiled_on_every_side_resizes_nothing() {
        for (x, y) in [(400., 3.), (3., 300.), (797., 300.), (400., 597.), (3., 3.)] {
            assert_eq!(edge_at(x, y, Tiling::tiled()), None, "({x}, {y})");
        }
    }

    #[test]
    fn without_a_layout_the_buttons_are_minimize_maximize_close_on_the_right() {
        assert_eq!(
            buttons(None, ALL),
            Buttons {
                left: vec![],
                right: vec![
                    WindowButton::Minimize,
                    WindowButton::Maximize,
                    WindowButton::Close
                ],
            }
        );
    }

    /// GNOME's default `button-layout`, `appmenu:close`, names the app menu (which GPUI does not
    /// read) and a close button on the right.
    #[test]
    fn gnomes_default_layout_gives_close_on_the_right_only() {
        assert_eq!(
            buttons(Some(layout(&[], &[WindowButton::Close])), ALL),
            Buttons {
                left: vec![],
                right: vec![WindowButton::Close],
            }
        );
    }

    #[test]
    fn the_desktops_layout_decides_which_side_each_button_is_on() {
        let layout = layout(
            &[WindowButton::Close],
            &[WindowButton::Minimize, WindowButton::Maximize],
        );
        assert_eq!(
            buttons(Some(layout), ALL),
            Buttons {
                left: vec![WindowButton::Close],
                right: vec![WindowButton::Minimize, WindowButton::Maximize],
            }
        );
    }

    #[test]
    fn a_button_the_window_cannot_use_is_dropped() {
        let only_close = Buttons {
            left: vec![],
            right: vec![WindowButton::Close],
        };
        assert_eq!(
            buttons(
                None,
                Offered {
                    can_minimize: false,
                    can_maximize: false
                }
            ),
            only_close
        );
        assert_eq!(
            buttons(
                None,
                Offered {
                    can_minimize: true,
                    can_maximize: false
                }
            )
            .right,
            vec![WindowButton::Minimize, WindowButton::Close]
        );
        assert_eq!(
            buttons(
                None,
                Offered {
                    can_minimize: false,
                    can_maximize: true
                }
            )
            .right,
            vec![WindowButton::Maximize, WindowButton::Close]
        );
    }

    /// A layout that names no button, or none the window can use, still leaves a way to close
    /// the window from its own bar.
    #[test]
    fn close_always_stays() {
        let nothing = Offered {
            can_minimize: false,
            can_maximize: false,
        };
        let only_close = Buttons {
            left: vec![],
            right: vec![WindowButton::Close],
        };
        assert_eq!(
            buttons(Some(layout(&[], &[])), ALL).right.last(),
            Some(&WindowButton::Close)
        );
        assert_eq!(
            buttons(Some(layout(&[], &[WindowButton::Minimize])), nothing),
            only_close
        );
        // A layout without a close button gets one after the others, on the right.
        assert_eq!(
            buttons(Some(layout(&[], &[WindowButton::Minimize])), ALL).right,
            vec![WindowButton::Minimize, WindowButton::Close]
        );
    }

    #[test]
    fn the_buttons_are_named_in_the_apps_words_and_maximize_becomes_restore() {
        assert_eq!(button_name(WindowButton::Minimize, false), "Minimize");
        assert_eq!(button_name(WindowButton::Maximize, false), "Maximize");
        assert_eq!(button_name(WindowButton::Maximize, true), "Restore");
        assert_eq!(button_name(WindowButton::Close, true), "Close");
    }

    /// The space the layout measures is inside the frame: without a frame the whole viewport, and
    /// with one the viewport less a band and an edge on each side that is not tiled.
    #[test]
    fn the_width_inside_the_frame_leaves_out_the_untiled_sides_band_and_edge() {
        let left = Tiling {
            left: true,
            ..Tiling::default()
        };
        assert_eq!(inner_width(980., None), 980.);
        assert_eq!(inner_width(980., Some(Tiling::default())), 980. - 2. * 9.);
        assert_eq!(inner_width(980., Some(left)), 980. - 9.);
        assert_eq!(inner_width(980., Some(Tiling::tiled())), 980.);
    }
}
