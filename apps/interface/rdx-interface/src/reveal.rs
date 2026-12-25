//! Where the list moves to keep a row in view. Pure, so the rule is tested without a window.

/// A vertical stretch of the window, in pixels: `top` above `bottom`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub top: f32,
    pub bottom: f32,
}

/// How far to move the list's content so that `block` shows whole in `viewport`: positive moves
/// it down (towards the list's start), negative up. None when it already shows whole. A block
/// taller than the viewport is shown from its top, where the row's name is.
pub fn shift_to_show(block: Span, viewport: Span) -> Option<f32> {
    let is_taller = block.bottom - block.top > viewport.bottom - viewport.top;
    let shift = if is_taller || block.top < viewport.top {
        viewport.top - block.top
    } else {
        // Whole in the viewport, or running past its bottom.
        (viewport.bottom - block.bottom).min(0.)
    };
    (shift != 0.).then_some(shift)
}

/// How far to move the content so that the stretch from the top of `first` to the bottom of
/// `then` shows whole, moving as little as possible; None when it already shows. When that
/// stretch is taller than the viewport, what [`shift_to_show`] says for `then` alone, so the
/// block that holds the keyboard is never the one left out.
pub fn shift_to_show_both(first: Span, then: Span, viewport: Span) -> Option<f32> {
    let stretch = Span {
        top: first.top.min(then.top),
        bottom: first.bottom.max(then.bottom),
    };
    if stretch.bottom - stretch.top > viewport.bottom - viewport.top {
        return shift_to_show(then, viewport);
    }
    shift_to_show(stretch, viewport)
}

/// How far to move the list so the row that holds the keyboard shows, given where its join line
/// is when one is drawn. The line is what changed (Connecting…, or the failure with Retry and
/// Dismiss), so with one the row shows whole where it fits and otherwise the line shows whole
/// with as much of the row above it as fits; the row's top alone would leave the line below the
/// fold at large text, and every later reveal would snap back to it. Without a line, what
/// [`shift_to_show`] says for the row.
pub fn shift_to_show_row(row: Span, line: Option<Span>, viewport: Span) -> Option<f32> {
    match line {
        Some(line) => shift_to_show_both(row, line, viewport),
        None => shift_to_show(row, viewport),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWPORT: Span = Span {
        top: 100.,
        bottom: 500.,
    };

    fn block(top: f32, bottom: f32) -> Span {
        Span { top, bottom }
    }

    #[test]
    fn a_block_in_full_view_does_not_move() {
        assert_eq!(shift_to_show(block(150., 250.), VIEWPORT), None);
        assert_eq!(shift_to_show(block(100., 500.), VIEWPORT), None);
    }

    #[test]
    fn a_line_below_the_bottom_moves_the_block_up_by_the_overflow() {
        assert_eq!(shift_to_show(block(420., 530.), VIEWPORT), Some(-30.));
    }

    #[test]
    fn a_block_above_the_top_moves_down_to_meet_it() {
        assert_eq!(shift_to_show(block(60., 160.), VIEWPORT), Some(40.));
    }

    #[test]
    fn a_block_taller_than_the_viewport_shows_from_its_top() {
        assert_eq!(shift_to_show(block(40., 600.), VIEWPORT), Some(60.));
        assert_eq!(shift_to_show(block(150., 650.), VIEWPORT), Some(-50.));
        assert_eq!(shift_to_show(block(520., 1000.), VIEWPORT), Some(-420.));
        assert_eq!(shift_to_show(block(100., 700.), VIEWPORT), None);
    }

    #[test]
    fn a_stretch_in_full_view_does_not_move() {
        assert_eq!(
            shift_to_show_both(block(150., 200.), block(300., 400.), VIEWPORT),
            None
        );
    }

    #[test]
    fn a_first_block_above_the_top_is_brought_down_when_the_stretch_fits() {
        // The stretch 20..420 is as tall as the viewport: its top meets the viewport's.
        assert_eq!(
            shift_to_show_both(block(20., 60.), block(380., 420.), VIEWPORT),
            Some(80.)
        );
    }

    #[test]
    fn a_stretch_running_past_the_bottom_moves_up_by_the_overflow() {
        assert_eq!(
            shift_to_show_both(block(300., 340.), block(480., 530.), VIEWPORT),
            Some(-30.)
        );
    }

    #[test]
    fn a_row_taller_than_the_viewport_shows_its_join_line_whole() {
        // The row 150..650 with its line 560..650 is taller than the 100..500 viewport: the
        // line shows whole at the bottom, not the row from its top.
        assert_eq!(
            shift_to_show_row(block(150., 650.), Some(block(560., 650.)), VIEWPORT),
            Some(-150.)
        );
        assert_eq!(
            shift_to_show_row(block(150., 650.), None, VIEWPORT),
            Some(-50.)
        );
    }

    #[test]
    fn a_stretch_taller_than_the_viewport_keeps_the_later_block_in_view() {
        assert_eq!(
            shift_to_show_both(block(-100., -60.), block(380., 420.), VIEWPORT),
            shift_to_show(block(380., 420.), VIEWPORT)
        );
        assert_eq!(
            shift_to_show_both(block(-100., -60.), block(520., 560.), VIEWPORT),
            Some(-60.)
        );
    }
}
