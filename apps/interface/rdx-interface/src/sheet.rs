//! The interface's one modal sheet, drawn inside the window that opens it (no window of its
//! own: windows open only through [`crate::window::open`]). The pairing sheet and the code sheet
//! use it, and the Welcome its [`cover`], which is the same modal dialog as large as the window,
//! with its actions pinned in a footer under the scrolling column.
//!
//! - A scrim (`bg/scrim`) over the whole window takes the pointer: nothing under it is hovered,
//!   clicked or scrolled.
//! - A panel in the Grid look (square, one hairline frame, `bg/raised`), a `Role::Dialog`
//!   named by its title, which it also shows as a heading closed by the heavy rule.
//! - The panel's top is held at the top of the window, the scrim's own padding (`space/xl`)
//!   under it, and the panel is centred across: a line that appears in its body or leaves it
//!   moves only what lies below, never the sheet's top (issue #649).
//! - Modal for accessibility as far as AccessKit carries it: the dialog is marked modal (macOS
//!   reports every dialog modal; AT-SPI and UIA read the flag), and the opener marks what lies
//!   under the sheet hidden while it is open ([`mark_hidden`]), which AccessKit's consumer
//!   leaves out of the tree on every platform, so a screen reader's own navigation does not
//!   reach it either.
//! - Its own key context, deeper than the window's: Tab and Shift-Tab move only among the
//!   sheet's controls, wrapping ([`Modal::advance`]); Escape asks the opener to cancel.
//! - Where focus goes when it closes is the opener's to say: the sheet has no opener of its own.

use crate::a11y::mark_disabled;
use crate::appearance::{colour, rem};
use crate::kit::{ButtonLook, Kit, PANE_MARGIN, Press, RADIUS_PANEL, hover_fill, pressable, size};
use gpui::{
    A11ySubtreeBuilder, AnyElement, App, FocusHandle, InteractiveElement, IntoElement, KeyBinding,
    MouseButton, ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Window, div, prelude::FluentBuilder,
};
use rdx_app::look::resolve::Block;

gpui::actions!(rdx_interface, [SheetNext, SheetPrev, SheetCancel]);

/// The key context a sheet's panel gives its bindings in.
pub const KEY_CONTEXT: &str = "RdxSheet";

/// The panel's width in points at 100% text size, wide enough for the pairing code beside its QR.
const SHEET_WIDTH: u16 = 500;

/// A sheet's bindings, given in the panel's own key context, so they win over the window's
/// while focus is inside the sheet.
pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("tab", SheetNext, context),
        KeyBinding::new("shift-tab", SheetPrev, context),
        KeyBinding::new("escape", SheetCancel, context),
    ]);
}

/// What lies under an open sheet: hidden from accessibility, with everything inside it. The
/// element needs an id and a role of its own for AccessKit to carry the flag.
pub fn mark_hidden(builder: &mut A11ySubtreeBuilder) {
    builder.parent_node().set_hidden();
}

fn mark_modal(builder: &mut A11ySubtreeBuilder) {
    builder.parent_node().set_modal();
}

/// A sheet's focus: the panel's own handle, which holds every control of the sheet. It is no
/// tab stop of its own.
#[derive(Clone)]
pub struct Modal {
    panel: FocusHandle,
}

impl Modal {
    pub fn new(cx: &mut App) -> Self {
        Self {
            panel: cx.focus_handle(),
        }
    }

    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.panel.contains_focused(window, cx)
    }

    /// Moves the keyboard one tab stop on (or back) among the sheet's own controls, wrapping:
    /// every stop outside the sheet is passed over, as gpui-base's focus trap passes them. Where
    /// no stop in the sheet is reachable, `first` takes the keyboard.
    pub fn advance(
        &self,
        is_forward: bool,
        first: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut visited = Vec::new();
        loop {
            if is_forward {
                window.focus_next(cx);
            } else {
                window.focus_prev(cx);
            }
            if self.contains_focus(window, cx) {
                return;
            }
            let focused = window.focused(cx);
            if visited.contains(&focused) {
                window.focus(first, cx);
                return;
            }
            visited.push(focused);
        }
    }
}

/// What a sheet holds.
pub struct Parts {
    pub id: &'static str,
    /// The sheet's name, shown as its heading.
    pub title: SharedString,
    pub body: Vec<AnyElement>,
    /// Its buttons, at its foot.
    pub actions: Vec<AnyElement>,
    /// A handle, no Tab stop, that makes the sheet's heading focusable, for a sheet that opens
    /// with the keyboard on its title as the pages do: a heading presses nothing, so a stray
    /// Space or Enter does no harm.
    pub heading: Option<FocusHandle>,
    /// What takes the keyboard where Tab finds nothing else in the sheet.
    pub first: FocusHandle,
    /// Escape.
    pub on_cancel: Press,
}

/// The modal dialog itself: named by `title`, holding the sheet's focus, with its Tab trap and,
/// where `on_cancel` is given, Escape. `on_moved` runs after each move of its Tab trap.
fn dialog(
    id: &'static str,
    title: SharedString,
    modal: &Modal,
    first: FocusHandle,
    on_cancel: Option<Press>,
    on_moved: Option<Press>,
) -> gpui::Stateful<gpui::Div> {
    let (next, prev) = (modal.clone(), modal.clone());
    let (first_next, first_prev) = (first.clone(), first);
    let (moved_next, moved_prev) = (on_moved.clone(), on_moved);
    div()
        .id(id)
        .role(Role::Dialog)
        .aria_label(title)
        .a11y_synthetic_children(mark_modal)
        .track_focus(&modal.panel)
        .key_context(KEY_CONTEXT)
        .on_action(move |_: &SheetNext, window, cx| {
            next.advance(true, &first_next, window, cx);
            if let Some(moved) = &moved_next {
                moved(window, cx);
            }
        })
        .on_action(move |_: &SheetPrev, window, cx| {
            prev.advance(false, &first_prev, window, cx);
            if let Some(moved) = &moved_prev {
                moved(window, cx);
            }
        })
        .when_some(on_cancel, |dialog, on_cancel| {
            dialog.on_action(move |_: &SheetCancel, window, cx| on_cancel(window, cx))
        })
}

/// Draws the sheet over its window, its panel's top held at the scrim's top padding whatever
/// its body holds, so the panel grows only downward. The element is laid over the opener's
/// whole content: the opener puts it last among its root's children.
pub fn sheet(kit: &Kit, modal: &Modal, parts: Parts) -> AnyElement {
    let mut scrim = kit.colour("bg/scrim");
    scrim.a *= f32::from(kit.resolved.opacity_percent("bg/scrim")) / 100.;
    let heading_id = (parts.id, 0usize);
    let heading = match &parts.heading {
        Some(focus) => kit.focusable_heading(heading_id, 2, parts.title.clone(), focus),
        None => kit.heading(heading_id, 2, parts.title.clone()),
    };
    let on_scrim = parts.on_cancel.clone();
    let panel = dialog(
        parts.id,
        parts.title.clone(),
        modal,
        parts.first,
        Some(parts.on_cancel),
        None,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .flex()
    .flex_col()
    .gap(size(kit.metrics.space_m))
    .w(rem(SHEET_WIDTH))
    .max_w_full()
    .max_h_full()
    .overflow_y_scroll()
    .p(size(20))
    .rounded(size(RADIUS_PANEL))
    .border(size(kit.metrics.rule_hairline))
    .border_color(kit.colour(if kit.is_high_contrast() {
        "fg/primary"
    } else {
        "border/strong"
    }))
    .bg(kit.colour("bg/raised"))
    .text_color(kit.colour("fg/primary"))
    .child(
        div()
            .flex()
            .flex_col()
            .gap(size(kit.metrics.space_s))
            .child(heading)
            .child(kit.section_rule()),
    )
    .children(parts.body)
    .child(
        div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap(size(kit.metrics.space_s))
            .children(parts.actions),
    );
    div()
        .id((parts.id, 1usize))
        .occlude()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| on_scrim(window, cx))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_start()
        .justify_center()
        .px(size(kit.metrics.space_l))
        .py(size(kit.metrics.space_xl))
        .bg(scrim)
        .child(panel)
        .into_any_element()
}

/// What a cover holds: a sheet as large as its window, for what the window is about until it
/// is done (the Welcome).
pub struct CoverParts {
    pub id: &'static str,
    /// The cover's name. Its body brings its own heading.
    pub title: SharedString,
    pub body: AnyElement,
    /// What stays in view under the scrolling column whatever its length.
    pub footer: Option<AnyElement>,
    /// What takes the keyboard where Tab finds nothing else in the cover.
    pub first: FocusHandle,
    /// Escape, where the cover has one.
    pub on_cancel: Option<Press>,
    /// The scrolling column's, which the opener keeps to scroll what takes the keyboard into
    /// view: GPUI scrolls nothing to follow focus by itself.
    pub scroll: ScrollHandle,
    /// Runs after each move of the cover's Tab trap, for the opener to do that scrolling.
    pub on_moved: Option<Press>,
}

/// The cover's widest column.
const COVER_COLUMN_WIDTH: u16 = 640;

/// Draws a cover over the whole of its window: the page's base, a column in its middle that
/// scrolls, under it the footer where one is given (a bar split from the column by a hairline,
/// its content lined up with the column), and the same modal focus as a sheet. The footer is
/// inside the dialog, so Tab and a screen reader's order reach it after the column. The opener
/// puts the cover last among its root's children and hides what lies under it, as for a sheet.
pub fn cover(kit: &Kit, modal: &Modal, parts: CoverParts) -> AnyElement {
    let column = div()
        .w_full()
        .max_w(rem(COVER_COLUMN_WIDTH))
        .mx_auto()
        .child(parts.body);
    dialog(
        parts.id,
        parts.title,
        modal,
        parts.first,
        parts.on_cancel,
        parts.on_moved,
    )
    .occlude()
    .absolute()
    .top_0()
    .left_0()
    .size_full()
    .flex()
    .flex_col()
    .bg(kit.colour("bg/base"))
    .text_color(kit.colour("fg/primary"))
    .child(
        div()
            .id((parts.id, 1usize))
            .track_scroll(&parts.scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py(size(kit.metrics.space_xl))
            .px(size(PANE_MARGIN))
            .child(column),
    )
    .children(parts.footer.map(|footer| {
        div()
            .flex_none()
            .w_full()
            .border_t(size(kit.metrics.rule_hairline))
            .border_color(kit.colour("border/subtle"))
            .bg(kit.colour("bg/base"))
            .px(size(PANE_MARGIN))
            .py(size(kit.metrics.space_m))
            .child(
                div()
                    .w_full()
                    .max_w(rem(COVER_COLUMN_WIDTH))
                    .mx_auto()
                    .child(footer),
            )
    }))
    .into_any_element()
}

/// A sheet's primary button: the inverted fill;
/// under either contrast trigger it takes the accent's fill instead, as the resolver's frame
/// decides, since the inverted fill would be the page itself. One with no action is drawn as
/// the kit draws a disabled button: dimmed, out of the Tab order, and said to be unavailable.
pub fn primary_button(
    kit: &Kit,
    id: &'static str,
    label: SharedString,
    on_press: Option<Press>,
) -> AnyElement {
    let ring = colour(kit.resolved.focus_ring_on("bg/raised"));
    let base = div().id(id).role(Role::Button).aria_label(label.clone());
    let (base, look) = match on_press {
        Some(on_press) => {
            let frame = kit.resolved.frame(Block::PrimaryButton);
            let fill = colour(frame.fill);
            let look = ButtonLook {
                ring,
                fill: Some(fill),
                hover: Some(hover_fill(fill)),
                ink: colour(frame.ink),
                border: colour(frame.border),
            };
            (pressable(base, None, on_press), look)
        }
        None => (
            base.a11y_synthetic_children(mark_disabled),
            kit.disabled_button_look(ring),
        ),
    };
    kit.button_element(base, label, look)
}
