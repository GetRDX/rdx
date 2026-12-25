//! Where the chrome sits over the video, in DIPs from the top left of the client area. The
//! pill's anchor stands at the top edge and the pill hangs [`ANCHOR_GAP`] under it; across the
//! width both follow the anchor's place, which the core lays out. Sizes are steps of the 4 DIP
//! grid: 8 between the pill and the toast, 16 for the window margin.

use rdx_app_windows::kit::{Metrics, Rect};

pub const PILL_HEIGHT: f32 = 36.0;
pub const GAP: f32 = 8.0;
/// Between the anchor and the pill under it.
pub const ANCHOR_GAP: f32 = 2.0;
pub const MARGIN: f32 = 16.0;
/// Inside the pill: round each button, and between the buttons.
pub const PILL_PADDING: f32 = 8.0;
pub const BUTTON_GAP: f32 = 4.0;
pub const BUTTON_SIZE: f32 = 28.0;
/// Between the pill and the hint of what the keyboard does.
pub const HINT_GAP: f32 = 4.0;
/// Around the hint's text.
const HINT_PADDING: (f32, f32) = (8.0, 2.0);

/// What a point that is not in the view is, for the pill's machine: it reads such a point
/// as the pointer having left.
pub const OUTSIDE: (f64, f64) = (-1.0, -1.0);

/// The place a pointer position has for the pill's machine: DIPs from the view's top left,
/// or [`OUTSIDE`] when the pointer is not over the view.
pub fn machine_point(position_px: Option<(i32, i32)>, scale: f32) -> (f64, f64) {
    match position_px {
        Some((x, y)) => (
            f64::from(x) / f64::from(scale),
            f64::from(y) / f64::from(scale),
        ),
        None => OUTSIDE,
    }
}

/// The pill with the hint under it. The machine's rectangle is the capsule alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PillPanel {
    /// Capsule and hint together: where the toast stands below.
    pub whole: Rect,
    pub capsule: Rect,
    pub hint: Option<Rect>,
}

/// The capsule at `left`, [`ANCHOR_GAP`] under the anchor's bottom edge, and the hint
/// centred under the capsule and kept inside the view. `hint` is the size of the hint's
/// text, if there is one.
pub fn pill_panel(
    view_width: f32,
    left: f32,
    anchor_bottom: f32,
    capsule_width: f32,
    hint: Option<(f32, f32)>,
) -> PillPanel {
    let capsule = Rect::new(left, anchor_bottom + ANCHOR_GAP, capsule_width, PILL_HEIGHT);
    let hint = hint.map(|(width, height)| {
        let (w, h) = (width + 2.0 * HINT_PADDING.0, height + 2.0 * HINT_PADDING.1);
        let centred = capsule.x + capsule.w / 2.0 - w / 2.0;
        let x = centred.min(view_width - w).max(0.0);
        Rect::new(x, capsule.bottom() + HINT_GAP, w, h)
    });
    let whole = hint.map_or(capsule, |hint| union(capsule, hint));
    PillPanel {
        whole,
        capsule,
        hint,
    }
}

fn union(a: Rect, b: Rect) -> Rect {
    let (left, top) = (a.x.min(b.x), a.y.min(b.y));
    let (right, bottom) = (a.right().max(b.right()), a.bottom().max(b.bottom()));
    Rect::new(left, top, right - left, bottom - top)
}

/// The buttons of the pill from their widths (none less than a button's size), and the
/// capsule's width. Each is `BUTTON_SIZE` high.
pub fn pill_buttons(widths: &[f32]) -> (f32, Vec<Rect>) {
    let y = (PILL_HEIGHT - BUTTON_SIZE) / 2.0;
    let mut x = PILL_PADDING;
    let mut buttons = Vec::with_capacity(widths.len());
    for width in widths {
        let width = width.max(BUTTON_SIZE);
        buttons.push(Rect::new(x, y, width, BUTTON_SIZE));
        x += width + BUTTON_GAP;
    }
    let end = if buttons.is_empty() {
        x
    } else {
        x - BUTTON_GAP
    };
    (end + PILL_PADDING, buttons)
}

/// Below the pill's place whether or not the pill shows, so the two never overlap.
pub fn toast_frame(pill: Rect, size: (f32, f32)) -> Rect {
    Rect::new(
        pill.x + pill.w / 2.0 - size.0 / 2.0,
        pill.bottom() + GAP,
        size.0,
        size.1,
    )
}

/// Top right, under the pill's row, so that on a narrow window it never covers a button.
pub fn stats_frame(view_width: f32, pill: Rect, size: (f32, f32)) -> Rect {
    Rect::new(
        view_width - size.0 - MARGIN,
        pill.bottom() + GAP,
        size.0,
        size.1,
    )
}

/// Centred in the view.
pub fn card_frame(view: (f32, f32), size: (f32, f32)) -> Rect {
    Rect::new(
        (view.0 - size.0) / 2.0,
        (view.1 - size.1) / 2.0,
        size.0,
        size.1,
    )
}

/// The widest a toast gets once its message has to wrap.
pub const TOAST_WRAP_WIDTH: f32 = 560.0;
/// The height of a toast's action buttons.
pub const TOAST_ACTION_HEIGHT: f32 = 28.0;

/// What a toast's parts measure, in DIPs, before it is laid out.
pub struct ToastMeasure<'a> {
    /// The message on one line.
    pub message_width: f32,
    /// How tall the message is when wrapped to a width.
    pub wrapped_height: &'a dyn Fn(f32) -> f32,
    /// One line of the message.
    pub line_height: f32,
    /// Each action's button.
    pub action_widths: &'a [f32],
}

/// Where a toast's parts stand in the view, in DIPs.
#[derive(Clone, Debug, PartialEq)]
pub struct ToastPlan {
    pub frame: Rect,
    /// One line in a pill; otherwise a rounded panel, the message wrapped and the actions
    /// under it.
    pub is_pill: bool,
    pub dot: Rect,
    pub message: Rect,
    pub actions: Vec<Rect>,
    pub close: Rect,
}

/// The toast under `pill`: on one line when that fits the view within its margins, and
/// otherwise at most [`TOAST_WRAP_WIDTH`] wide with the message wrapped and the actions in
/// rows under it. Always inside the view's margins.
pub fn toast_plan(view_width: f32, pill: Rect, measure: &ToastMeasure<'_>) -> ToastPlan {
    let actions_width: f32 = measure
        .action_widths
        .iter()
        .map(|width| width + Metrics::GAP_INNER)
        .sum();
    let one_line = Metrics::GAP_GROUP
        + DOT_COLUMN
        + measure.message_width
        + Metrics::GAP_INNER
        + actions_width
        + BUTTON_SIZE
        + Metrics::GAP_INNER;
    let limit = (view_width - 2.0 * MARGIN).max(2.0 * BUTTON_SIZE);
    if one_line <= limit {
        plan_one_line(view_width, pill, measure, one_line)
    } else {
        plan_wrapped(view_width, pill, measure, limit.min(TOAST_WRAP_WIDTH))
    }
}

/// What the amber dot takes at the toast's left: the dot and the gap after it.
const DOT_COLUMN: f32 = Metrics::STATUS_DOT + Metrics::GAP_INNER;

/// The frame of the toast centred on the pill, moved inside the view's margins.
fn place_toast(view_width: f32, pill: Rect, size: (f32, f32)) -> Rect {
    let centred = toast_frame(pill, size);
    let x = centred.x.min(view_width - MARGIN - size.0).max(MARGIN);
    Rect::new(x, centred.y, size.0, size.1)
}

fn plan_one_line(view_width: f32, pill: Rect, measure: &ToastMeasure<'_>, width: f32) -> ToastPlan {
    let frame = place_toast(view_width, pill, (width, PILL_HEIGHT));
    let dot = Rect::new(
        frame.x + Metrics::GAP_GROUP,
        frame.y,
        Metrics::STATUS_DOT + 4.0,
        PILL_HEIGHT,
    );
    let mut x = dot.x + DOT_COLUMN;
    let message = Rect::new(x, frame.y, measure.message_width, PILL_HEIGHT);
    x += measure.message_width + Metrics::GAP_INNER;
    let mut actions = Vec::with_capacity(measure.action_widths.len());
    for action_width in measure.action_widths {
        let top = frame.y + (PILL_HEIGHT - TOAST_ACTION_HEIGHT) / 2.0;
        actions.push(Rect::new(x, top, *action_width, TOAST_ACTION_HEIGHT));
        x += action_width + Metrics::GAP_INNER;
    }
    let close = Rect::new(
        x,
        frame.y + (PILL_HEIGHT - BUTTON_SIZE) / 2.0,
        BUTTON_SIZE,
        BUTTON_SIZE,
    );
    ToastPlan {
        frame,
        is_pill: true,
        dot,
        message,
        actions,
        close,
    }
}

fn plan_wrapped(view_width: f32, pill: Rect, measure: &ToastMeasure<'_>, width: f32) -> ToastPlan {
    let inset = Metrics::GAP_INNER;
    let text_x = Metrics::GAP_GROUP + DOT_COLUMN;
    let close_x = width - inset - BUTTON_SIZE;
    let text_width = (close_x - Metrics::GAP_INNER - text_x).max(BUTTON_SIZE);
    let message_height = (measure.wrapped_height)(text_width).max(measure.line_height);
    let first_row = message_height.max(BUTTON_SIZE);
    // The actions flow from the message's left edge, a row at a time.
    let right = width - Metrics::GAP_GROUP;
    let mut relative = Vec::with_capacity(measure.action_widths.len());
    let (mut x, mut y) = (text_x, inset + first_row + Metrics::GAP_INNER);
    let mut bottom = inset + first_row;
    for action_width in measure.action_widths {
        let action_width = action_width.min(right - text_x);
        if x > text_x && x + action_width > right {
            x = text_x;
            y += TOAST_ACTION_HEIGHT + Metrics::GAP_INNER;
        }
        relative.push(Rect::new(x, y, action_width, TOAST_ACTION_HEIGHT));
        bottom = y + TOAST_ACTION_HEIGHT;
        x += action_width + Metrics::GAP_INNER;
    }
    let frame = place_toast(view_width, pill, (width, bottom + inset));
    let at = |rect: Rect| Rect::new(frame.x + rect.x, frame.y + rect.y, rect.w, rect.h);
    ToastPlan {
        frame,
        is_pill: false,
        dot: at(Rect::new(
            Metrics::GAP_GROUP,
            inset,
            Metrics::STATUS_DOT + 4.0,
            measure.line_height,
        )),
        message: at(Rect::new(text_x, inset, text_width, message_height)),
        actions: relative.into_iter().map(at).collect(),
        close: at(Rect::new(close_x, inset, BUTTON_SIZE, BUTTON_SIZE)),
    }
}

/// A popover under the pill, its left edge under the button that opened it, kept inside the
/// view with a margin. A menu taller than the room under the pill is shortened to that room;
/// what does not fit scrolls inside it.
pub fn popover_frame(button: Rect, pill: Rect, view: (f32, f32), size: (f32, f32)) -> Rect {
    let y = pill.bottom() + BUTTON_GAP;
    let room = (view.1 - MARGIN - y).max(0.0);
    let x = button.x.min(view.0 - MARGIN - size.0).max(MARGIN);
    Rect::new(x, y, size.0, size.1.min(room))
}

/// Where a popover's content stands when it is taller than the panel.
///
/// `items` are `(y, height)` from the top of the menu as it would stand with nothing
/// scrolled, each `y` already below `padding`. `available` is the most the panel may be
/// tall. The wheel and the paging buttons land on `stops`: each stop puts one item at the
/// top, so nothing is skipped.
#[derive(Clone, Debug, PartialEq)]
pub struct PopoverScroll {
    pub height: f32,
    pub scroll: f32,
    pub stops: Vec<f32>,
    pub index: usize,
    /// How many stops one press of a paging button moves.
    pub page: usize,
    /// Items fully inside the panel, above the paging buttons.
    pub shown: Vec<usize>,
    pub buttons_y: Option<f32>,
}

impl PopoverScroll {
    pub fn is_paged(&self) -> bool {
        self.buttons_y.is_some()
    }

    /// The scroll after moving `by` stops, when that is a different place.
    pub fn scrolled(&self, by: isize) -> Option<f32> {
        if self.stops.is_empty() {
            return None;
        }
        let last = self.stops.len() - 1;
        let next = (self.index as isize + by).clamp(0, last as isize) as usize;
        (next != self.index).then_some(self.stops[next])
    }

    /// The scroll after one paging button. `down` moves toward the end of the menu.
    pub fn page_delta(&self, down: bool) -> Option<f32> {
        let by = self.page.max(1) as isize;
        self.scrolled(if down { by } else { -by })
    }
}

/// The panel for `items`. It is no taller than `available`. When the menu is taller, it
/// scrolls from `scroll` and keeps a paging button each way.
pub fn popover_scroll(
    items: &[(f32, f32)],
    padding: f32,
    button_height: f32,
    before_buttons: f32,
    available: f32,
    scroll: f32,
) -> PopoverScroll {
    let full = items
        .last()
        .map(|(y, h)| y + h + padding)
        .unwrap_or(padding * 2.0);
    if items.is_empty() || full <= available {
        return PopoverScroll {
            height: full,
            scroll: 0.0,
            stops: vec![0.0],
            index: 0,
            page: 1,
            shown: (0..items.len()).collect(),
            buttons_y: None,
        };
    }
    let height = available.max(0.0);
    let buttons_y = height - padding - button_height;
    let limit = buttons_y - before_buttons;
    if limit <= padding {
        let shown = items
            .iter()
            .enumerate()
            .filter(|(_, (y, h))| *y + *h <= height)
            .map(|(i, _)| i)
            .collect();
        return PopoverScroll {
            height,
            scroll: 0.0,
            stops: vec![0.0],
            index: 0,
            page: 1,
            shown,
            buttons_y: None,
        };
    }
    let align = |y: f32| (y - padding).max(0.0);
    let mut stops = Vec::new();
    for (y, _) in items {
        let stop = align(*y);
        if stops.last().is_none_or(|prev: &f32| stop > *prev + 0.5) {
            stops.push(stop);
        }
    }
    if stops.is_empty() {
        stops.push(0.0);
    }
    let index = stops
        .iter()
        .rposition(|stop| *stop <= scroll + 0.5)
        .unwrap_or(0);
    let scroll = stops[index];
    let viewport = limit - padding;
    let shown = items
        .iter()
        .enumerate()
        .filter(|(_, (y, h))| {
            let top = y - scroll;
            if *h > viewport {
                return (top - padding).abs() <= 0.5;
            }
            top + 0.5 >= padding && top + h <= limit + 0.5
        })
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let page = shown.len().max(1);
    PopoverScroll {
        height,
        scroll,
        stops,
        index,
        page,
        shown,
        buttons_y: Some(buttons_y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn the_pill_hangs_two_dips_under_its_anchor_and_the_toast_eight_below_the_pill() {
        let panel = pill_panel(1000.0, 350.0, 14.0, 300.0, None);
        assert_eq!(panel.capsule, rect(350.0, 16.0, 300.0, 36.0));
        assert_eq!(panel.whole, panel.capsule);
        assert_eq!(panel.hint, None);
        assert_eq!(
            toast_frame(panel.whole, (400.0, 40.0)),
            rect(300.0, 60.0, 400.0, 40.0)
        );
    }

    #[test]
    fn the_hint_stands_under_the_capsule_centred_and_the_toast_under_both() {
        let panel = pill_panel(1000.0, 350.0, 14.0, 300.0, Some((200.0, 15.0)));
        assert_eq!(panel.capsule, rect(350.0, 16.0, 300.0, 36.0));
        // Text 200 x 15 with 8 and 2 around it, 4 below the capsule.
        assert_eq!(panel.hint, Some(rect(392.0, 56.0, 216.0, 19.0)));
        assert_eq!(panel.whole, rect(350.0, 16.0, 300.0, 59.0));
        assert_eq!(toast_frame(panel.whole, (100.0, 40.0)).y, 83.0);
    }

    #[test]
    fn a_hint_wider_than_the_capsule_widens_the_whole_not_the_capsule() {
        let panel = pill_panel(1000.0, 450.0, 14.0, 100.0, Some((300.0, 15.0)));
        assert_eq!(panel.capsule, rect(450.0, 16.0, 100.0, 36.0));
        assert_eq!(panel.whole.x, 342.0);
        assert_eq!(panel.whole.w, 316.0);
    }

    #[test]
    fn a_hint_under_a_capsule_at_the_side_stays_inside_the_view() {
        let panel = pill_panel(1000.0, 8.0, 14.0, 100.0, Some((300.0, 15.0)));
        assert_eq!(panel.hint.map(|hint| hint.x), Some(0.0));
        let panel = pill_panel(1000.0, 892.0, 14.0, 100.0, Some((300.0, 15.0)));
        assert_eq!(panel.hint.map(|hint| hint.right()), Some(1000.0));
    }

    #[test]
    fn the_statistics_sit_top_right_under_the_pill_so_they_never_cover_a_button() {
        let panel = pill_panel(1000.0, 350.0, 36.0, 300.0, Some((10.0, 21.0)));
        assert_eq!(panel.whole.bottom(), 38.0 + 36.0 + 4.0 + 25.0);
        assert_eq!(
            stats_frame(1000.0, rect(350.0, 38.0, 300.0, 57.0), (200.0, 160.0)),
            rect(784.0, 103.0, 200.0, 160.0)
        );
    }

    #[test]
    fn the_card_is_centred() {
        assert_eq!(
            card_frame((1000.0, 700.0), (420.0, 160.0)),
            rect(290.0, 270.0, 420.0, 160.0)
        );
    }

    #[test]
    fn the_buttons_stand_in_a_row_with_the_pill_s_padding() {
        let (width, buttons) = pill_buttons(&[60.0, 28.0, 28.0]);
        assert_eq!(width, 8.0 + 60.0 + 4.0 + 28.0 + 4.0 + 28.0 + 8.0);
        assert_eq!(buttons[0], rect(8.0, 4.0, 60.0, 28.0));
        assert_eq!(buttons[1], rect(72.0, 4.0, 28.0, 28.0));
        assert_eq!(buttons[2], rect(104.0, 4.0, 28.0, 28.0));
        assert_eq!(
            pill_buttons(&[10.0]).1[0].w,
            28.0,
            "never less than a button"
        );
        assert_eq!(pill_buttons(&[]).1.len(), 0);
    }

    #[test]
    fn a_popover_hangs_from_its_button_and_stays_inside_the_view() {
        let pill = rect(350.0, 8.0, 300.0, 36.0);
        let button = rect(420.0, 12.0, 28.0, 28.0);
        let view = (1000.0, 700.0);
        assert_eq!(
            popover_frame(button, pill, view, (240.0, 120.0)),
            rect(420.0, 48.0, 240.0, 120.0)
        );
        let late = popover_frame(rect(900.0, 12.0, 28.0, 28.0), pill, view, (240.0, 120.0));
        assert_eq!(late.right(), 984.0, "a margin from the right edge");
        let early = popover_frame(rect(2.0, 12.0, 28.0, 28.0), pill, view, (240.0, 120.0));
        assert_eq!(early.x, 16.0);
        let tall = popover_frame(button, pill, view, (240.0, 2000.0));
        assert_eq!(tall.y, 48.0);
        assert_eq!(
            tall.bottom(),
            684.0,
            "a margin above the bottom of the view"
        );
    }

    /// Rows as the menu lays them out: 12 of padding, then a row and a gap of 4.
    fn rows(count: usize, height: f32) -> Vec<(f32, f32)> {
        (0..count)
            .map(|i| (12.0 + i as f32 * (height + 4.0), height))
            .collect()
    }

    fn shown_at(items: &[(f32, f32)], scroll: f32) -> Vec<usize> {
        popover_scroll(items, 12.0, 28.0, 10.0, 120.0, scroll).shown
    }

    #[test]
    fn a_popover_that_fits_the_room_shows_every_row_and_does_not_page() {
        let items = rows(3, 28.0);
        let plan = popover_scroll(&items, 12.0, 28.0, 10.0, 400.0, 80.0);
        assert!(plan.buttons_y.is_none());
        assert_eq!(plan.shown, vec![0, 1, 2]);
        assert_eq!(plan.scroll, 0.0);
        assert_eq!(plan.height, 12.0 + 3.0 * 28.0 + 2.0 * 4.0 + 12.0);
    }

    #[test]
    fn a_popover_taller_than_the_room_scrolls_inside_it_and_every_row_can_be_reached() {
        let items = rows(8, 28.0);
        let plan = popover_scroll(&items, 12.0, 28.0, 10.0, 120.0, 0.0);
        assert_eq!(plan.height, 120.0);
        let buttons = plan.buttons_y.expect("paging buttons");
        assert!(buttons >= 12.0 && buttons + 28.0 <= 120.0 - 12.0);
        assert!(plan.scrolled(-1).is_none(), "already at the top");
        assert!(plan.page_delta(true).is_some());

        let mut reached = std::collections::BTreeSet::new();
        let mut scroll = 0.0;
        for _ in 0..items.len() {
            let here = popover_scroll(&items, 12.0, 28.0, 10.0, 120.0, scroll);
            assert_eq!(here.height, 120.0);
            assert!(!here.shown.is_empty(), "a stop shows a row");
            for index in &here.shown {
                let (y, h) = items[*index];
                let top = y - here.scroll;
                assert!(
                    top + 0.5 >= 12.0 && top + h <= here.buttons_y.unwrap() - 10.0 + 0.5,
                    "row {index} fully above the buttons at scroll {scroll}"
                );
                reached.insert(*index);
            }
            scroll = match here.scrolled(1) {
                Some(next) => next,
                None => break,
            };
        }
        assert_eq!(
            reached.len(),
            items.len(),
            "the wheel can land on every row"
        );
        let again = popover_scroll(&items, 12.0, 28.0, 10.0, 120.0, 10_000.0);
        assert_eq!(again.index, again.stops.len() - 1);
        assert!(again.scrolled(1).is_none());
        assert_eq!(shown_at(&items, 0.0).first().copied(), Some(0));
    }

    #[test]
    fn the_machine_is_told_dips_and_a_pointer_that_left_as_a_point_outside() {
        assert_eq!(machine_point(Some((150, 30)), 1.5), (100.0, 20.0));
        assert_eq!(machine_point(Some((0, 0)), 1.0), (0.0, 0.0));
        assert_eq!(machine_point(None, 1.5), OUTSIDE);
        assert!(OUTSIDE.0 < 0.0 && OUTSIDE.1 < 0.0);
    }

    /// A message of 700 DIPs wraps at 18 DIPs a line.
    fn wrapped(width: f32) -> f32 {
        (700.0 / width).ceil() * 18.0
    }

    fn measure(message_width: f32, actions: &[f32]) -> ToastMeasure<'_> {
        ToastMeasure {
            message_width,
            wrapped_height: &wrapped,
            line_height: 18.0,
            action_widths: actions,
        }
    }

    fn is_inside(inner: Rect, outer: Rect) -> bool {
        inner.x >= outer.x
            && inner.y >= outer.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom()
    }

    #[test]
    fn a_toast_that_fits_one_line_is_a_pill_eight_under_the_pill_and_centred_on_it() {
        let pill = rect(350.0, 16.0, 300.0, 36.0);
        let actions = [90.0, 120.0];
        let plan = toast_plan(1000.0, pill, &measure(400.0, &actions));
        assert!(plan.is_pill);
        assert_eq!(plan.frame.h, PILL_HEIGHT);
        assert_eq!(plan.frame.y, pill.bottom() + GAP);
        assert_eq!(plan.frame.x + plan.frame.w / 2.0, pill.x + pill.w / 2.0);
        // Dot, message, actions and close stand left to right in the frame, on its middle.
        let parts: Vec<Rect> = [plan.dot, plan.message]
            .into_iter()
            .chain(plan.actions.iter().copied())
            .chain([plan.close])
            .collect();
        for pair in parts.windows(2) {
            assert!(pair[0].right() <= pair[1].x, "{pair:?}");
        }
        assert!(parts.iter().all(|part| is_inside(*part, plan.frame)));
        assert_eq!(plan.message.w, 400.0, "the message is not cut");
        assert_eq!(plan.actions.len(), 2);
        assert_eq!(plan.actions[0].w, 90.0);
        assert_eq!(plan.close.w, BUTTON_SIZE);
    }

    #[test]
    fn a_toast_too_wide_for_the_view_wraps_its_message_and_puts_the_actions_under_it() {
        let pill = rect(150.0, 16.0, 300.0, 36.0);
        let actions = [150.0, 210.0];
        let plan = toast_plan(600.0, pill, &measure(700.0, &actions));
        assert!(!plan.is_pill);
        assert!(plan.frame.x >= MARGIN && plan.frame.right() <= 600.0 - MARGIN);
        assert_eq!(plan.frame.y, pill.bottom() + GAP);
        assert!(plan.message.h >= 2.0 * 18.0, "wrapped onto lines");
        assert_eq!(plan.message.h, wrapped(plan.message.w));
        for action in &plan.actions {
            assert!(action.y >= plan.message.bottom(), "under the message");
            assert!(is_inside(*action, plan.frame), "{action:?}");
        }
        assert!(is_inside(plan.message, plan.frame));
        assert!(is_inside(plan.close, plan.frame));
        assert!(
            plan.close.x >= plan.message.right(),
            "the close button is not under the text"
        );
    }

    #[test]
    fn a_toast_beside_the_view_s_edge_is_moved_inside_its_margins() {
        let pill = rect(0.0, 16.0, 100.0, 36.0);
        let near = toast_plan(1000.0, pill, &measure(400.0, &[90.0]));
        assert_eq!(near.frame.x, MARGIN);
        let pill = rect(900.0, 16.0, 100.0, 36.0);
        let far = toast_plan(1000.0, pill, &measure(400.0, &[90.0]));
        assert_eq!(far.frame.right(), 1000.0 - MARGIN);
    }

    #[test]
    fn actions_that_do_not_fit_one_row_go_on_to_the_next_and_the_toast_grows_to_hold_them() {
        let pill = rect(60.0, 16.0, 300.0, 36.0);
        let actions = [160.0, 260.0];
        let plan = toast_plan(480.0, pill, &measure(700.0, &actions));
        assert!(!plan.is_pill);
        assert_eq!(plan.actions.len(), 2);
        assert!(
            plan.actions[1].y >= plan.actions[0].bottom(),
            "a row each when two do not stand side by side"
        );
        assert!(plan.actions.iter().all(|a| is_inside(*a, plan.frame)));
        assert_eq!(plan.actions[0].x, plan.actions[1].x);
    }
}
