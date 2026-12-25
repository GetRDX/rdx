//! A guest's pointer in Windows's terms: what one message (a movement, absolute or relative, and
//! the buttons held after it) posts, in order, with no system call, so that the order is tested
//! on every system (the pointer-lock scope, §2.3 and §2.7).

use std::collections::BTreeSet;

use rdx_input::{Button, Edge, Point};

use crate::app_window::Rect;

/// The most counts one piece of a step moves on either axis: the largest step the PC runs saw
/// Windows pass 1:1 to a game that reads the cursor with "Enhance pointer precision" on (a
/// 200-count step read as 516-517 px; issue #785).
pub(crate) const STEP_COUNTS: i32 = 7;

/// The most pieces one message's step goes as, so that one message's work stays bounded. A step
/// past `MAX_STEPS * STEP_COUNTS` (448 counts, a flick far faster than a hand) goes in larger,
/// equal pieces, which Windows may speed up. Equal to `kMaxMoveSteps` in `native/desktop.cpp`.
pub(crate) const MAX_STEPS: usize = 64;

/// One native call: an absolute move (`rdx_public_move`, one `INPUT`), a relative movement as
/// small relative steps (`rdx_public_move_steps`, one call that sends [`pieces`] of it), or one
/// button's edge where the pointer is (`rdx_public_button`, one `INPUT`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Post {
    MoveTo(Point),
    /// A relative movement (from `Motion::By` or a held drag in an app that has the cursor to
    /// itself), posted as [`pieces`] of at most [`STEP_COUNTS`] counts per `INPUT` in one native
    /// call so Windows "Enhance pointer precision" never magnifies large deltas (issue #785).
    Steps {
        dx: i32,
        dy: i32,
    },
    Button(Button, Edge),
}

/// How the app in front treats the cursor while the guest holds a button.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Drag {
    /// Shown and not clipped, as on the desktop: a drag goes as it always did.
    Free,
    /// Hidden or clipped, as a game does that reads the cursor and puts it back each frame:
    /// such a game reads an absolute point as its whole distance from its anchor, not the step
    /// since the last point (issue #785). `step` is the way from the guest's last absolute point
    /// to this message's, in desktop pixels; None when unknown (the input's first point, or one
    /// that landed nowhere).
    Captured { step: Option<(i32, i32)> },
}

/// A message's movement: to a point of the output (0..=65535 over it), or by the guest's counts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Motion {
    To(Point),
    By { dx: i32, dy: i32 },
}

/// The edges that take the buttons `held` to `after`: every release first, then every press,
/// each in [`Button`]'s order. Releases first, so that a set that swaps one button for another
/// never holds both at once.
pub(crate) fn changes(held: &BTreeSet<Button>, after: &BTreeSet<Button>) -> Vec<(Button, Edge)> {
    let ups = held.difference(after).map(|button| (*button, Edge::Up));
    let downs = after.difference(held).map(|button| (*button, Edge::Down));
    ups.chain(downs).collect()
}

/// The ups of the buttons `held` that `after` drops, in [`Button`]'s order.
pub(crate) fn releases(held: &BTreeSet<Button>, after: &BTreeSet<Button>) -> Vec<Post> {
    held.difference(after)
        .map(|button| Post::Button(*button, Edge::Up))
        .collect()
}

/// What one message posts. Bound to the duplication capture has now: the movement first (none
/// for a movement of nothing), so that a click after a turn lands after the turn, then the
/// buttons' [`changes`]. Not bound (capture lost its duplication and is making it again): only
/// the releases of the held buttons that `after` drops, and no movement or press. Those reach
/// Windows only while the desktop still matches the input's identity, as when a duplication is
/// lost with the desktop unchanged; after a mode change, at the lock screen or under a UAC
/// prompt the native check refuses them, and the input of the next duplication takes over what
/// stays held and lets go of it there (`BoundInput::succeed`).
///
/// While a button is held and the app in front has the cursor to itself ([`Drag::Captured`]),
/// the movement is the message's step as [`Post::Steps`], never one absolute move: such an app
/// reads each absolute point as its whole distance from its anchor (issue #785). A step not
/// known, or of nothing, moves nothing, and a release message moves by its step and then lets
/// go, never back to the guest's point first.
pub(crate) fn plan(
    motion: Motion,
    held: &BTreeSet<Button>,
    after: &BTreeSet<Button>,
    is_bound: bool,
    drag: Drag,
) -> Vec<Post> {
    if !is_bound {
        return releases(held, after);
    }
    let movement = match (motion, drag) {
        (Motion::To(_), Drag::Captured { step }) if !held.is_empty() => step.and_then(steps),
        (Motion::To(point), _) => Some(Post::MoveTo(point)),
        (Motion::By { dx, dy }, _) => steps((dx, dy)),
    };
    let edges = changes(held, after)
        .into_iter()
        .map(|(button, edge)| Post::Button(button, edge));
    movement.into_iter().chain(edges).collect()
}

/// `step` as a post, none for a step of nothing.
fn steps((dx, dy): (i32, i32)) -> Option<Post> {
    ((dx, dy) != (0, 0)).then_some(Post::Steps { dx, dy })
}

/// A step as the small relative moves that add up to it: as many as its longer axis needs at
/// [`STEP_COUNTS`] a piece, at most [`MAX_STEPS`] (past that, larger equal pieces). The nth
/// piece is the difference of the step's shares at n and n - 1 pieces, so they add up exactly,
/// none is a move of nothing and none runs against the step. A step of nothing has none.
pub(crate) fn pieces(dx: i32, dy: i32) -> Vec<(i32, i32)> {
    let per_piece = i64::from(STEP_COUNTS);
    let needed = |counts: i32| (i64::from(counts.unsigned_abs()) + per_piece - 1) / per_piece;
    let most = i64::try_from(MAX_STEPS).unwrap_or(i64::MAX);
    let count = needed(dx).max(needed(dy)).min(most);
    let share = |counts: i32, at: i64| i64::from(counts) * at / count;
    let piece = |counts: i32, at: i64| {
        i32::try_from(share(counts, at) - share(counts, at - 1))
            .expect("a piece never exceeds its step")
    };
    (1..=count)
        .map(|at| (piece(dx, at), piece(dy, at)))
        .collect()
}

/// Where the guest's last absolute point landed, in desktop pixels, so that each next one gives
/// the step from it. Mirrors the Mac host, whose absolute moves carry deltas from the last
/// posted point and whose first move after a bind carries none.
#[derive(Default)]
pub(crate) struct Trail(Option<(i32, i32)>);

impl Trail {
    /// The step from the last point to `here`, which becomes the last. None for the first
    /// point, for no `here` (the trail then forgets its point) and for a difference that
    /// overflows.
    pub(crate) fn step_to(&mut self, here: Option<(i32, i32)>) -> Option<(i32, i32)> {
        let last = std::mem::replace(&mut self.0, here)?;
        let (x, y) = here?;
        Some((x.checked_sub(last.0)?, y.checked_sub(last.1)?))
    }
}

/// Minimum pixel distance between the last posted absolute target and the observed OS cursor
/// before treating a stationary OS cursor as an app-enforced anchor/center warp.
const WARP_MIN_DISTANCE: i32 = 12;
/// Maximum pixel jitter around the pinned OS cursor across consecutive warp checks.
const WARP_PIN_SLOP: i32 = 4;
/// Consecutive pinned observations required to latch (ignores 1-event `SendInput` raw-input
/// thread lag on normal desktop drags).
const WARP_CONFIRM_CHECKS: u8 = 2;

/// Detects games (such as borderless windowed titles with a custom visible cursor) that orbit
/// their camera by calling `SetCursorPos` back to an anchor or screen center on every drag move
/// even when Windows `GetCursorInfo`/`GetClipCursor` report the cursor as visible and unclipped.
///
/// Once the guest has dragged at least [`WARP_MIN_DISTANCE`] pixels away from the observed OS
/// cursor and the OS cursor stays pinned within [`WARP_PIN_SLOP`] pixels across
/// [`WARP_CONFIRM_CHECKS`] consecutive drag moves, this latches captured until [`Self::reset`] so
/// the rest of the drag switches from `Post::MoveTo` to chunked relative `Post::Steps`.
#[derive(Default)]
pub(crate) struct WarpLatch {
    last_posted: Option<(i32, i32)>,
    prev_actual: Option<(i32, i32)>,
    pinned_checks: u8,
    latched: bool,
}

fn chebyshev_distance(a: (i32, i32), b: (i32, i32)) -> i32 {
    a.0.saturating_sub(b.0)
        .saturating_abs()
        .max(a.1.saturating_sub(b.1).saturating_abs())
}

impl WarpLatch {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Records the desktop pixel just posted by an absolute `MoveTo` for a held drag (or press).
    pub(crate) fn record_posted(&mut self, at: (i32, i32)) {
        self.last_posted = Some(at);
    }

    /// Observes the OS cursor before the next move of an active held drag.
    pub(crate) fn observe(&mut self, actual: Option<(i32, i32)>) -> bool {
        if self.latched {
            return true;
        }
        let (Some(actual), Some(posted)) = (actual, self.last_posted) else {
            return false;
        };
        if chebyshev_distance(posted, actual) < WARP_MIN_DISTANCE {
            self.pinned_checks = 0;
            self.prev_actual = Some(actual);
            return false;
        }
        let stayed_pinned = self
            .prev_actual
            .is_some_and(|prev| chebyshev_distance(prev, actual) <= WARP_PIN_SLOP);
        if stayed_pinned {
            self.pinned_checks = self.pinned_checks.saturating_add(1);
            if self.pinned_checks >= WARP_CONFIRM_CHECKS {
                self.latched = true;
                return true;
            }
        } else {
            self.pinned_checks = 1;
        }
        self.prev_actual = Some(actual);
        false
    }
}

/// Posts `plan` in its order through `post`, which gives Ok(false) for a move that landed
/// nowhere (in a session of one window, a point the window does not take) and Ok(true) for any
/// other post that went. Once a post failed only releases go, so that a fault never leaves a
/// button down, and no move or press follows it; after a move that landed nowhere no press of
/// the message goes, while its releases do. Gives the first failure.
pub(crate) fn walk<E>(
    plan: Vec<Post>,
    mut post: impl FnMut(Post) -> Result<bool, E>,
) -> Result<(), E> {
    let mut result = Ok(());
    let mut is_landed = true;
    for each in plan {
        let goes = match each {
            Post::Button(_, Edge::Up) => true,
            Post::Button(_, Edge::Down) => result.is_ok() && is_landed,
            Post::MoveTo(_) | Post::Steps { .. } => result.is_ok(),
        };
        if !goes {
            continue;
        }
        match post(each) {
            Ok(landed) => is_landed &= landed,
            Err(error) => {
                if result.is_ok() {
                    result = Err(error);
                }
            }
        }
    }
    result
}

/// Where a cursor at `x`, `y` that left the output `bounds` goes back to: the nearest of the
/// output's pixels, whose far ones are `right - 1` and `bottom - 1`. None when the cursor is on
/// the output, or the output has no pixels.
pub(crate) fn nearest_on(bounds: &Rect, x: i32, y: i32) -> Option<(i32, i32)> {
    if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
        return None;
    }
    // Neither subtraction overflows: each far side lies past its near one.
    let nearest = (
        x.clamp(bounds.left, bounds.right - 1),
        y.clamp(bounds.top, bounds.bottom - 1),
    );
    (nearest != (x, y)).then_some(nearest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUTTONS: [Button; 3] = [Button::Primary, Button::Secondary, Button::Middle];

    /// Every set of buttons a message can carry.
    fn every_set() -> Vec<BTreeSet<Button>> {
        (0..1u8 << BUTTONS.len())
            .map(|bits| {
                BUTTONS
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| bits & (1 << at) != 0)
                    .map(|(_, button)| *button)
                    .collect()
            })
            .collect()
    }

    /// Scope §2.4: every message carries the whole set held, and the host works out the edges.
    /// From any set to any other, they arrive at exactly the set sent, each button at most once
    /// and every release before any press, so that a message lost before this one can never
    /// leave a button down, or press one twice.
    #[test]
    fn the_edges_take_any_held_set_to_exactly_the_set_sent_releases_first() {
        for held in every_set() {
            for after in every_set() {
                let edges = changes(&held, &after);
                let mut now = held.clone();
                for (button, edge) in &edges {
                    let changed = match edge {
                        Edge::Down => now.insert(*button),
                        Edge::Up => now.remove(button),
                    };
                    assert!(
                        changed,
                        "{held:?} to {after:?}: {edges:?} posts a needless edge"
                    );
                }
                assert_eq!(now, after, "{held:?} to {after:?}: {edges:?}");
                let first_press = edges.iter().position(|(_, edge)| *edge == Edge::Down);
                let last_release = edges.iter().rposition(|(_, edge)| *edge == Edge::Up);
                if let (Some(press), Some(release)) = (first_press, last_release) {
                    assert!(release < press, "{held:?} to {after:?}: {edges:?}");
                }
            }
        }
    }

    /// Scope §2.3: a click after a turn lands after the turn. Bound, the movement goes before
    /// any button's edge, and a movement of nothing posts no move. Not bound, only the ups of
    /// the held buttons the message drops go: no move and no press, and nothing for a button
    /// it still holds.
    #[test]
    fn a_message_moves_before_its_buttons_and_unbound_only_lets_go_of_what_it_dropped() {
        let point = Point { x: 100, y: 200 };
        let held = BTreeSet::from([Button::Secondary, Button::Middle]);
        let after = BTreeSet::from([Button::Primary, Button::Middle]);
        let edges = [
            Post::Button(Button::Secondary, Edge::Up),
            Post::Button(Button::Primary, Edge::Down),
        ];
        let bound = |motion| plan(motion, &held, &after, true, Drag::Free);

        let moved = bound(Motion::To(point));
        assert_eq!(moved.first(), Some(&Post::MoveTo(point)));
        assert_eq!(moved[1..], edges);
        let turned = bound(Motion::By { dx: -3, dy: 7 });
        assert_eq!(turned.first(), Some(&Post::Steps { dx: -3, dy: 7 }));
        assert_eq!(turned[1..], edges);
        assert_eq!(bound(Motion::By { dx: 0, dy: 0 }), edges);

        for motion in [Motion::To(point), Motion::By { dx: 5, dy: 5 }] {
            assert_eq!(
                plan(motion, &held, &after, false, Drag::Free),
                [Post::Button(Button::Secondary, Edge::Up)],
                "{motion:?}"
            );
            assert_eq!(plan(motion, &held, &held, false, Drag::Free), []);
        }
        assert_eq!(
            plan(
                Motion::By { dx: 1, dy: 1 },
                &held,
                &BTreeSet::new(),
                false,
                Drag::Free
            ),
            [
                Post::Button(Button::Secondary, Edge::Up),
                Post::Button(Button::Middle, Edge::Up),
            ]
        );
    }

    /// Issue #785: a game that turns its camera by reading the cursor and putting it back each
    /// frame reads an absolute point as its whole distance from its anchor (a +300 px drag in
    /// 30 messages read as -4350 px). While a button is held and the app in front hides or
    /// clips the cursor, a message goes as its step, relative, whether it came absolute (its
    /// step from the last point) or relative (its own counts), and then its edges: a release
    /// message moves by its step and then lets go, never back to the guest's point first. A
    /// step of nothing, or one not known, moves nothing.
    #[test]
    fn a_held_drag_in_an_app_that_has_the_cursor_goes_by_its_step_then_its_edges() {
        let point = Point { x: 100, y: 200 };
        let primary = BTreeSet::from([Button::Primary]);
        let chord = BTreeSet::from([Button::Primary, Button::Secondary]);
        let none = BTreeSet::new();
        let steps = |dx, dy| Post::Steps { dx, dy };
        let captured = |step| Drag::Captured { step };
        let to = |held: &BTreeSet<_>, after: &BTreeSet<_>, step| {
            plan(Motion::To(point), held, after, true, captured(step))
        };

        assert_eq!(to(&primary, &primary, Some((12, -5))), [steps(12, -5)]);
        assert_eq!(
            to(&primary, &none, Some((3, 0))),
            [steps(3, 0), Post::Button(Button::Primary, Edge::Up)]
        );
        assert_eq!(
            to(&primary, &chord, Some((3, 0))),
            [steps(3, 0), Post::Button(Button::Secondary, Edge::Down)]
        );
        let by = |dx, dy| {
            plan(
                Motion::By { dx, dy },
                &BTreeSet::from([Button::Secondary]),
                &BTreeSet::from([Button::Secondary]),
                true,
                captured(None),
            )
        };
        assert_eq!(by(200, 0), [steps(200, 0)]);
        assert_eq!(by(0, 0), []);
        assert_eq!(to(&primary, &primary, None), []);
        assert_eq!(to(&primary, &primary, Some((0, 0))), []);
        assert_eq!(
            to(&primary, &none, None),
            [Post::Button(Button::Primary, Edge::Up)],
            "the edges still go without a step"
        );
    }

    /// Issue #785's rule holds only while a button is held in an app that has the cursor, and
    /// only bound. A free cursor (a desktop drag) moves as it always did; with nothing held, a
    /// press still lands at the guest's point and a relative move is one move; unbound, only
    /// the releases of what the message drops go.
    #[test]
    fn a_free_cursor_nothing_held_or_no_binding_moves_as_before() {
        let point = Point { x: 100, y: 200 };
        let primary = BTreeSet::from([Button::Primary]);
        let none = BTreeSet::new();
        let captured = Drag::Captured { step: Some((5, 5)) };

        assert_eq!(
            plan(Motion::To(point), &primary, &primary, true, Drag::Free),
            [Post::MoveTo(point)]
        );
        assert_eq!(
            plan(
                Motion::By { dx: 4, dy: 4 },
                &primary,
                &primary,
                true,
                Drag::Free
            ),
            [Post::Steps { dx: 4, dy: 4 }]
        );
        assert_eq!(
            plan(
                Motion::By { dx: 200, dy: -50 },
                &none,
                &none,
                true,
                Drag::Free
            ),
            [Post::Steps { dx: 200, dy: -50 }]
        );
        assert_eq!(
            plan(Motion::To(point), &none, &primary, true, captured),
            [
                Post::MoveTo(point),
                Post::Button(Button::Primary, Edge::Down)
            ]
        );
        assert_eq!(
            plan(Motion::By { dx: 4, dy: 4 }, &none, &none, true, captured),
            [Post::Steps { dx: 4, dy: 4 }]
        );
        assert_eq!(
            plan(Motion::To(point), &primary, &none, false, captured),
            [Post::Button(Button::Primary, Edge::Up)]
        );
    }

    /// Issue #785: Windows passed a 7-count relative step 1:1 to a game that reads the cursor but
    /// read a 200-count one as 516-517 px, so a step goes as small moves that add up to it
    /// exactly, in the step's own direction, at most 64 of them, none of nothing, and each
    /// within 7 counts on either axis up to 448 counts.
    #[test]
    fn a_step_goes_as_small_moves_that_add_up_to_it() {
        let reach = u32::try_from(MAX_STEPS).unwrap() * STEP_COUNTS.unsigned_abs();
        let mut steps: Vec<(i32, i32)> = Vec::new();
        for dx in (-500..=500).step_by(13) {
            for dy in (-500..=500).step_by(13) {
                steps.push((dx, dy));
            }
        }
        for edge in [7, 8, 448, 449, 16384] {
            steps.extend([(edge, 0), (-edge, 0), (0, edge), (0, -edge), (edge, -edge)]);
        }
        steps.extend([
            (7, -2),
            (1, 14),
            (0, 9),
            (i32::MIN, 0),
            (0, i32::MAX),
            (i32::MAX, i32::MIN),
        ]);

        for (dx, dy) in steps {
            let moves = pieces(dx, dy);
            let sum = moves.iter().fold((0i64, 0i64), |sum, (x, y)| {
                (sum.0 + i64::from(*x), sum.1 + i64::from(*y))
            });
            assert_eq!(sum, (i64::from(dx), i64::from(dy)), "({dx}, {dy})");
            assert!(moves.len() <= MAX_STEPS, "({dx}, {dy}): {}", moves.len());
            assert_eq!(moves.is_empty(), (dx, dy) == (0, 0), "({dx}, {dy})");
            let longer = dx.unsigned_abs().max(dy.unsigned_abs());
            for (x, y) in &moves {
                assert_ne!((*x, *y), (0, 0), "({dx}, {dy})");
                assert!(i64::from(*x) * i64::from(dx) >= 0, "({dx}, {dy}): {x}");
                assert!(i64::from(*y) * i64::from(dy) >= 0, "({dx}, {dy}): {y}");
                if longer <= reach {
                    assert!(
                        x.abs() <= STEP_COUNTS && y.abs() <= STEP_COUNTS,
                        "({dx}, {dy}): ({x}, {y})"
                    );
                }
            }
        }
        assert_eq!(pieces(7, -2), [(7, -2)]);
        assert_eq!(pieces(0, 0), []);
    }

    /// Issue #785, PC run A: a guest drags from (1000, 500) in 30 messages of +10 px after the
    /// press's own message at the start point (31 points). Planned with the trail's step each
    /// time, the first posts no movement (no point before it) and each of the other 30 posts a
    /// step of 10, so what reaches Windows adds up to the 300 px the guest dragged, in moves of
    /// 7 counts or fewer, not the -4350 px an absolute post read. A point that landed nowhere
    /// makes the trail forget its point, and a difference that overflows is no step.
    #[test]
    fn a_guest_drag_replays_as_the_steps_it_took() {
        let primary = BTreeSet::from([Button::Primary]);
        let mut trail = Trail::default();
        let mut posted = Vec::new();
        for message in 0..=30 {
            let here = Some((1000 + 10 * message, 500));
            let drag = Drag::Captured {
                step: trail.step_to(here),
            };
            let point = Point { x: 0, y: 0 };
            let message_plan = plan(Motion::To(point), &primary, &primary, true, drag);
            if message == 0 {
                assert_eq!(message_plan, [], "no step is known for the first point");
            } else {
                assert_eq!(
                    message_plan,
                    [Post::Steps { dx: 10, dy: 0 }],
                    "message {message}"
                );
            }
            posted.extend(message_plan);
        }
        let moves: Vec<_> = posted
            .iter()
            .flat_map(|post| match post {
                Post::Steps { dx, dy } => pieces(*dx, *dy),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(moves.iter().map(|(dx, _)| dx).sum::<i32>(), 300);
        assert!(moves
            .iter()
            .all(|(dx, dy)| dx.abs() <= STEP_COUNTS && *dy == 0));

        assert_eq!(trail.step_to(None), None);
        assert_eq!(
            trail.step_to(Some((1300, 500))),
            None,
            "a point that landed nowhere makes the trail forget its point"
        );
        assert_eq!(trail.step_to(Some((1305, 490))), Some((5, -10)));
        assert_eq!(
            trail.step_to(Some((i32::MIN, 0))),
            None,
            "a difference that overflows is no step"
        );
    }

    /// `WarpLatch` latches onto games that warp the cursor back to a drag anchor or screen center
    /// without hiding or clipping it, while never false-triggering on normal desktop drags even
    /// with 1-event `SendInput` cursor lag.
    #[test]
    fn warp_latch_detects_anchor_and_center_warps_without_tripping_normal_drags() {
        // Normal desktop drag with continuous 1-event SendInput lag (20 px/step) never latches.
        let mut normal = WarpLatch::default();
        normal.record_posted((500, 500));
        for step in 1..=10 {
            let lagged_actual = (500 + (step - 1) * 20, 500);
            assert!(
                !normal.observe(Some(lagged_actual)),
                "normal drag must not latch at step {step}"
            );
            normal.record_posted((500 + step * 20, 500));
        }

        // WoW anchor-warp drag: game resets OS cursor to (500, 500) after every MoveTo.
        let mut anchor = WarpLatch::default();
        anchor.record_posted((500, 500));
        assert!(!anchor.observe(Some((500, 500))));
        anchor.record_posted((515, 500));
        assert!(!anchor.observe(Some((500, 500))));
        anchor.record_posted((530, 500));
        assert!(
            anchor.observe(Some((500, 500))),
            "anchor warp latches on second pinned check"
        );
        // Stays latched until reset on button release.
        assert!(anchor.observe(Some((545, 500))));
        anchor.reset();
        assert!(!anchor.observe(Some((500, 500))));

        // Center-warp drag: game warps OS cursor to screen center (960, 540).
        let mut center = WarpLatch::default();
        center.record_posted((500, 500));
        assert!(!center.observe(Some((500, 500))));
        center.record_posted((515, 500));
        assert!(!center.observe(Some((960, 540))));
        center.record_posted((530, 500));
        assert!(
            center.observe(Some((960, 540))),
            "center warp latches on second pinned check"
        );
    }

    /// A message's posts once one of them fails or lands nowhere: what goes on, and the result.
    /// `outcome` says what each post does; the posts that went are given in order.
    fn walked(
        plan: Vec<Post>,
        outcome: impl Fn(&Post) -> Result<bool, &'static str>,
    ) -> (Vec<Post>, Result<(), &'static str>) {
        let mut went = Vec::new();
        let result = walk(plan, |post| {
            went.push(post);
            outcome(&post)
        });
        (went, result)
    }

    /// A fault never leaves a button down and never moves or presses after it: once a post
    /// failed only the releases go on, and the first failure is the result. A move that landed
    /// nowhere drops the message's presses but not its releases, and is no failure.
    #[test]
    fn after_a_failure_or_a_landing_nowhere_only_releases_go() {
        let point = Point { x: 1, y: 2 };
        let held = BTreeSet::from([Button::Secondary, Button::Middle]);
        let message = plan(
            Motion::To(point),
            &held,
            &BTreeSet::from([Button::Primary]),
            true,
            Drag::Free,
        );
        let move_to = Post::MoveTo(point);
        let up = |button| Post::Button(button, Edge::Up);
        let ups = vec![move_to, up(Button::Secondary), up(Button::Middle)];

        assert_eq!(
            walked(message.clone(), |_| Ok(true)),
            (message.clone(), Ok(()))
        );
        let failed = |post: &Post| {
            if *post == move_to {
                Err("move")
            } else {
                Ok(true)
            }
        };
        assert_eq!(walked(message.clone(), failed), (ups.clone(), Err("move")));
        let nowhere = |post: &Post| Ok(*post != move_to);
        assert_eq!(walked(message.clone(), nowhere), (ups.clone(), Ok(())));
        let releases_fail = |post: &Post| match post {
            Post::Button(Button::Secondary, Edge::Up) => Err("first"),
            Post::Button(Button::Middle, Edge::Up) => Err("second"),
            _ => Ok(true),
        };
        assert_eq!(walked(message, releases_fail), (ups, Err("first")));
    }

    /// Scope §2.7: a relative move may take the cursor off the shared output, which may lie left
    /// of and above the primary, at a negative origin. Off any side or corner it goes back to
    /// the output's edge pixel, never one past it; on the output, or for an output without
    /// pixels, it stays where it is.
    #[test]
    fn a_cursor_off_the_output_goes_back_to_its_nearest_edge_pixel() {
        let output = Rect {
            left: -1920,
            top: -200,
            right: 0,
            bottom: 880,
        };
        let back = |x, y| nearest_on(&output, x, y);
        assert_eq!(back(-2500, 300), Some((-1920, 300)), "past the left");
        assert_eq!(
            back(0, 300),
            Some((-1, 300)),
            "on the right's first pixel past it"
        );
        assert_eq!(back(-900, -201), Some((-900, -200)), "past the top");
        assert_eq!(back(-900, 880), Some((-900, 879)), "past the bottom");
        assert_eq!(back(-5000, -5000), Some((-1920, -200)), "past the top left");
        assert_eq!(back(40, 2000), Some((-1, 879)), "past the bottom right");
        assert_eq!(back(-1920, -200), None, "on its first pixel");
        assert_eq!(back(-1, 879), None, "on its last pixel");
        let empty = Rect {
            left: 10,
            top: 0,
            right: 10,
            bottom: 10,
        };
        assert_eq!(nearest_on(&empty, 50, 50), None);
    }
}
