//! A guest's pointer and keys on this Mac: what [`super::GuestScreen`] posts to the captured
//! display for them, and how far each session's input got.
//!
//! A button or key is held, here and in [`DesktopInput`]'s flags, once its down post did not
//! fail: a post that fails puts both back as they were (`DesktopInput::apply`), and the native
//! layer refuses an event only before it gives it to the system. So a failed down leaves
//! nothing held that no up would clear. A post the native side skipped as unsupported or
//! outside a window still counts as held, and its up goes out as a cleanup.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use rdx_input::{Action, Button, Edge, InputSink, KeyTransition, PhysicalKey, Point};

use crate::desktop_input::{DesktopInput, Geometry, Rebind, Relative};

/// The buttons a guest holds on this Mac: bit 0 primary, 1 secondary, 2 middle, as the
/// pointer-lock scope's tags 17 and 18 and `desktop_input.h`'s `buttons` give them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Held(u8);

/// The order in which buttons are pressed, and let go.
const BUTTONS: [Button; 5] = [
    Button::Primary,
    Button::Secondary,
    Button::Middle,
    Button::Back,
    Button::Forward,
];

impl Held {
    pub(super) const NONE: Self = Self(0);

    /// The one button of a pointer that says only whether it is down (tag 2): the primary.
    pub(super) fn from_down(down: bool) -> Self {
        Self(u8::from(down))
    }

    /// The buttons of a held set as U1's `rdx_guest::Buttons` gives them, which
    /// `SharedDesktop::pointer` and `motion` hand on: bit 0 primary, 1 secondary, 2 middle.
    /// Any other bit is no button and is dropped.
    pub(super) fn from_bits(bits: u8) -> Self {
        Self(bits & 0b111)
    }

    /// The button's place in [`BUTTONS`], and its bit's.
    fn index(button: Button) -> usize {
        match button {
            Button::Primary => 0,
            Button::Secondary => 1,
            Button::Middle => 2,
            Button::Back => 3,
            Button::Forward => 4,
        }
    }

    fn bit(button: Button) -> u8 {
        1 << Self::index(button)
    }

    fn has(self, button: Button) -> bool {
        self.0 & Self::bit(button) != 0
    }

    fn set(&mut self, button: Button, is_held: bool) {
        if is_held {
            self.0 |= Self::bit(button);
        } else {
            self.0 &= !Self::bit(button);
        }
    }
}

/// A sink that also posts pointer events where the pointer last went.
pub(super) trait RelativeSink {
    fn relative(&mut self, relative: Relative) -> Result<(), &'static str>;
}

/// A guest's pointer and keys on this Mac: one sink, made at the guest's first input, that
/// follows the captured display.
pub(super) struct GuestInput<S> {
    sink: Option<S>,
    /// The display geometry the sink is bound to.
    revision: u64,
    /// The guest's buttons held on this Mac.
    held: Held,
    /// The guest's keys held on this Mac: each one whose down posted and whose up has not.
    keys: BTreeSet<PhysicalKey>,
}

impl<S: InputSink + RelativeSink + Rebind> GuestInput<S> {
    pub(super) fn new() -> Self {
        Self {
            sink: None,
            revision: 0,
            held: Held::NONE,
            keys: BTreeSet::new(),
        }
    }

    /// Applies one pointer, in pixels of a picture of `size`, to the display of `geometry`, with
    /// the buttons `held` after it: a move there, then each button that changed, pressed or let
    /// go at that point. With no geometry, only the buttons it lets go of are applied
    /// ([`UNBOUND`]).
    pub(super) fn pointer(
        &mut self,
        geometry: Option<&Geometry>,
        pixel: (u16, u16),
        held: Held,
        size: (u16, u16),
        make: impl FnOnce(&Geometry) -> Result<Option<S>, &'static str>,
    ) -> Result<(), &'static str> {
        let Some(geometry) = geometry else {
            return self.let_go_unbound(held);
        };
        let point = Point {
            x: normalize(pixel.0, size.0),
            y: normalize(pixel.1, size.1),
        };
        let (sink, now) = self.bound(geometry, make)?;
        sink.emit(Action::Move(point)).map_err(|_| POST_FAILED)?;
        change(now, held, |button, edge| {
            sink.emit(Action::Button {
                button,
                edge,
                point,
            })
            .map_err(|_| POST_FAILED)
        })
    }

    /// Applies one movement of `dx`, `dy` display points to the display of `geometry`, with the
    /// buttons `held` after it: the movement first, then each button that changed, pressed or
    /// let go where the movement left the pointer. With no geometry, only the buttons it lets go
    /// of are applied ([`UNBOUND`]).
    pub(super) fn motion(
        &mut self,
        geometry: Option<&Geometry>,
        dx: i32,
        dy: i32,
        held: Held,
        make: impl FnOnce(&Geometry) -> Result<Option<S>, &'static str>,
    ) -> Result<(), &'static str> {
        let Some(geometry) = geometry else {
            return self.let_go_unbound(held);
        };
        let (sink, now) = self.bound(geometry, make)?;
        if (dx, dy) != (0, 0) {
            sink.relative(Relative::Motion { dx, dy })
                .map_err(|_| POST_FAILED)?;
        }
        change(now, held, |button, edge| {
            sink.relative(Relative::Button { button, edge })
                .map_err(|_| POST_FAILED)
        })
    }

    /// Turns the wheel where the pointer is, on the display of `geometry`; with no geometry it
    /// has nowhere to go ([`UNBOUND`]).
    pub(super) fn wheel(
        &mut self,
        geometry: Option<&Geometry>,
        horizontal: i16,
        vertical: i16,
        make: impl FnOnce(&Geometry) -> Result<Option<S>, &'static str>,
    ) -> Result<(), &'static str> {
        let (sink, _) = self.bound(geometry.ok_or(UNBOUND)?, make)?;
        sink.relative(Relative::Wheel {
            horizontal,
            vertical,
        })
        .map_err(|_| POST_FAILED)
    }

    /// Applies one key to the display of `geometry`, as `rdx_input::Controller` does: a down of
    /// a key held, an up of a key not held, and a repeat of a key not held or of a modifier post
    /// nothing. A key is held once its down posted, and stays held while its up could not be
    /// posted, so the next let-go tries again. With no geometry, only the up of a key the guest
    /// holds is applied ([`UNBOUND`]).
    pub(super) fn key(
        &mut self,
        geometry: Option<&Geometry>,
        key: PhysicalKey,
        transition: KeyTransition,
        make: impl FnOnce(&Geometry) -> Result<Option<S>, &'static str>,
    ) -> Result<(), &'static str> {
        let Some(geometry) = geometry else {
            return match &mut self.sink {
                Some(sink) if transition == KeyTransition::Up && self.keys.contains(&key) => {
                    posted(let_go_key(sink, &mut self.keys, key))
                }
                _ => Err(UNBOUND),
            };
        };
        self.bound(geometry, make)?;
        let sink = self.sink.as_mut().expect("bound above");
        let is_held = self.keys.contains(&key);
        let posts = match transition {
            KeyTransition::Down => !is_held,
            KeyTransition::Up => is_held,
            KeyTransition::Repeat => is_held && !key.is_modifier(),
        };
        if !posts {
            return Ok(());
        }
        sink.emit(Action::Key { key, transition })
            .map_err(|_| POST_FAILED)?;
        match transition {
            KeyTransition::Down => self.keys.insert(key),
            KeyTransition::Up => self.keys.remove(&key),
            KeyTransition::Repeat => true,
        };
        Ok(())
    }

    /// While the display's geometry cannot be read (a display that is changing), lets go of the
    /// buttons the guest no longer holds in `wanted` where the pointer last went, through the
    /// sink already bound, as releases the system posts at the last geometry it had
    /// (`RDX_INPUT_CLEANUP`, desktop_input.h); else they would stay down until the guest's next
    /// input or the session's end. A press, a movement or a wheel has nowhere to go: one that
    /// let go of nothing, or that also asked for a press, is dropped as [`UNBOUND`].
    fn let_go_unbound(&mut self, wanted: Held) -> Result<(), &'static str> {
        let Some(sink) = &mut self.sink else {
            return Err(UNBOUND);
        };
        let dropped = Held(self.held.0 & !wanted.0);
        let is_pressing = wanted.0 & !self.held.0 != 0;
        if dropped == Held::NONE {
            return Err(UNBOUND);
        }
        let_go_buttons(sink, &mut self.held, dropped)?;
        if is_pressing {
            Err(UNBOUND)
        } else {
            Ok(())
        }
    }

    /// The sink, made by `make` at the guest's first input, on the display of `geometry`, and
    /// the buttons held. A display of a new geometry gets every held key and button let go
    /// first, and the sink takes the geometry only once its rebind succeeded.
    fn bound(
        &mut self,
        geometry: &Geometry,
        make: impl FnOnce(&Geometry) -> Result<Option<S>, &'static str>,
    ) -> Result<(&mut S, &mut Held), &'static str> {
        if self.sink.is_none() {
            self.sink = Some(make(geometry)?.ok_or("guest_input_unavailable")?);
            self.revision = geometry.revision;
        }
        let sink = self.sink.as_mut().expect("made above");
        if geometry.revision != self.revision {
            let_go(sink, &mut self.held, &mut self.keys)?;
            sink.rebind(geometry)?;
            self.revision = geometry.revision;
        }
        Ok((sink, &mut self.held))
    }

    /// Lets every held key and button go, the buttons where the pointer last went, and lets the
    /// sink go.
    pub(super) fn release(&mut self) -> Result<(), &'static str> {
        let released = match &mut self.sink {
            Some(sink) => let_go(sink, &mut self.held, &mut self.keys),
            None => Ok(()),
        };
        self.sink = None;
        self.held = Held::NONE;
        self.keys.clear();
        released
    }
}

const POST_FAILED: &str = "guest_input_post_failed";
/// An input dropped because the display's geometry could not be read (None to
/// [`GuestInput::pointer`], [`GuestInput::motion`], [`GuestInput::wheel`] and
/// [`GuestInput::key`]: a display that is changing). Its letting go of a key or a button the
/// guest holds is not dropped: it goes through the sink already bound, as an up the system posts
/// at the last geometry it had (`RDX_INPUT_CLEANUP`, desktop_input.h), or the key or button would
/// stay down until the guest's next input or the session's end.
pub(super) const UNBOUND: &str = "guest_input_geometry_unavailable";

fn posted(is_posted: bool) -> Result<(), &'static str> {
    if is_posted {
        Ok(())
    } else {
        Err(POST_FAILED)
    }
}

/// What the system answered the events a guest's input posted, and the presses it took.
#[derive(Debug, Default)]
pub(super) struct Counts {
    /// Every event posted, by the system's status for it (desktop_input.h).
    pub(super) statuses: BTreeMap<u32, u32>,
    /// The presses posted (status 0), by button: primary, secondary, middle.
    pub(super) presses: [u32; 3],
}

impl Counts {
    /// One event the system answered with `status`; `press` names the button it pressed, if
    /// it was a press.
    fn count(&mut self, status: u32, press: Option<Button>) {
        let count = self.statuses.entry(status).or_default();
        *count = count.saturating_add(1);
        if let (POSTED, Some(button)) = (status, press) {
            let presses = &mut self.presses[Held::index(button)];
            *presses = presses.saturating_add(1);
        }
    }
}

/// The posted status of `rdx_desktop_input_apply` (desktop_input.h).
const POSTED: u32 = 0;

/// The counts of a session's input, shared by the screen and the input that counts into them.
pub(super) type Counted = Rc<RefCell<Counts>>;

/// The guest's input on this Mac, counting the system's status for every event it posts and
/// the presses it took.
pub(super) struct CountedInput {
    pub(super) input: DesktopInput,
    pub(super) counts: Counted,
}

impl InputSink for CountedInput {
    type Error = &'static str;

    fn emit(&mut self, action: Action) -> Result<(), Self::Error> {
        let press = match action {
            Action::Button {
                button,
                edge: Edge::Down,
                ..
            } => Some(button),
            _ => None,
        };
        let posted = self.input.post(action);
        self.counts.borrow_mut().count(posted.status, press);
        posted.outcome().map(drop)
    }
}

impl RelativeSink for CountedInput {
    fn relative(&mut self, relative: Relative) -> Result<(), &'static str> {
        let press = match relative {
            Relative::Button {
                button,
                edge: Edge::Down,
            } => Some(button),
            _ => None,
        };
        let posted = self.input.post_relative(relative);
        self.counts.borrow_mut().count(posted.status, press);
        posted.outcome().map(drop)
    }
}

impl Rebind for CountedInput {
    fn rebind(&mut self, geometry: &Geometry) -> Result<(), &'static str> {
        self.input.rebind(geometry)
    }
}

/// How far one session's pointers and keys got, said in one lifecycle line as the session ends,
/// so a pointer that never moves the cursor shows where it stopped. Counts only: no coordinates
/// and no keys.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Passage {
    /// Pointers queued by the desktop thread for the main thread.
    pub(super) posted: u32,
    /// Input asks queued, keys included, then taken back by the session's end before the main
    /// thread took them.
    pub(super) withdrawn: u32,
    /// Input asks taken by the main thread, keys included.
    pub(super) taken: u32,
    /// Taken with no guest capture running, and dropped.
    pub(super) idle: u32,
    /// Taken while the display's geometry could not be read, and dropped. The letting go of a
    /// key or a button the guest held, applied then all the same, is not counted here; its post
    /// is counted in `statuses`.
    pub(super) unbound: u32,
    /// Keys taken by the main thread.
    pub(super) keys: u32,
    /// Keys queued, then taken back by the session's end before the main thread took them.
    pub(super) keys_withdrawn: u32,
    /// The events the guest's input posted, by the system's status for each.
    pub(super) statuses: BTreeMap<u32, u32>,
    /// Movements handed in by the desktop thread, and those of them added into one waiting.
    pub(super) motions: u32,
    pub(super) merged: u32,
    /// Wheels handed in by the desktop thread.
    pub(super) wheels: u32,
    /// The presses posted, by button: primary, secondary, middle.
    pub(super) presses: [u32; 3],
}

impl Passage {
    pub(super) fn line(&self) -> String {
        let statuses = if self.statuses.is_empty() {
            "none".to_owned()
        } else {
            let counts: Vec<_> = self
                .statuses
                .iter()
                .map(|(status, count)| format!("{status}:{count}"))
                .collect();
            counts.join(",")
        };
        format!(
            "guest_input points={} withdrawn={} taken={} idle={} unbound={} keys={} \
             keys_withdrawn={} statuses={statuses} motions={} merged={} wheels={} \
             presses={},{},{}",
            self.posted,
            self.withdrawn,
            self.taken,
            self.idle,
            self.unbound,
            self.keys,
            self.keys_withdrawn,
            self.motions,
            self.merged,
            self.wheels,
            self.presses[0],
            self.presses[1],
            self.presses[2],
        )
    }
}

/// Makes the guest's buttons on this Mac those of `wanted` by `post`: every release first, then
/// every press, each in the order primary, secondary, middle. A button's state changes only once
/// its post succeeded, so one that failed is made by the next input.
fn change(
    held: &mut Held,
    wanted: Held,
    mut post: impl FnMut(Button, Edge) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    for (edge, is_held) in [(Edge::Up, false), (Edge::Down, true)] {
        for button in BUTTONS {
            if wanted.has(button) == is_held && held.has(button) != is_held {
                post(button, edge)?;
                held.set(button, is_held);
            }
        }
    }
    Ok(())
}

/// Lets go of everything the guest holds, in the order `rdx_input::Controller` does: the keys
/// that are not modifiers, then every button where the pointer last went, then the modifiers.
/// Each is tried; one that could not be let go stays held, so the next try lets it go.
fn let_go<S: InputSink + RelativeSink>(
    sink: &mut S,
    held: &mut Held,
    keys: &mut BTreeSet<PhysicalKey>,
) -> Result<(), &'static str> {
    let (modifiers, others): (Vec<_>, Vec<_>) =
        keys.iter().copied().partition(|key| key.is_modifier());
    let mut is_let_go = true;
    for key in others {
        is_let_go &= let_go_key(sink, keys, key);
    }
    is_let_go &= let_go_buttons(sink, held, *held).is_ok();
    for key in modifiers {
        is_let_go &= let_go_key(sink, keys, key);
    }
    posted(is_let_go)
}

/// Lets each of the buttons `which` that is held go where the pointer last went, in the order
/// primary, secondary, middle. Each is tried; one that could not be let go stays held, so the
/// next try lets it go.
fn let_go_buttons<S: RelativeSink>(
    sink: &mut S,
    held: &mut Held,
    which: Held,
) -> Result<(), &'static str> {
    let mut released = Ok(());
    for button in BUTTONS {
        if !held.has(button) || !which.has(button) {
            continue;
        }
        let edge = Edge::Up;
        match sink.relative(Relative::Button { button, edge }) {
            Ok(()) => held.set(button, false),
            Err(_) => released = Err(POST_FAILED),
        }
    }
    released
}

/// Lets one held key go, and says whether it went.
fn let_go_key<S: InputSink>(
    sink: &mut S,
    keys: &mut BTreeSet<PhysicalKey>,
    key: PhysicalKey,
) -> bool {
    let up = Action::Key {
        key,
        transition: KeyTransition::Up,
    };
    let is_posted = sink.emit(up).is_ok();
    if is_posted {
        keys.remove(&key);
    }
    is_posted
}

/// From a pixel of a picture `span` pixels across to the input's 0..=65535, the last pixel
/// reaching the far edge.
fn normalize(pixel: u16, span: u16) -> u16 {
    if span <= 1 {
        return 0;
    }
    let last = u32::from(span - 1);
    let point = u32::from(pixel).min(last) * 65535;
    u16::try_from(point.div_ceil(last)).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{key_of, pointer, A, SIZE};
    use super::*;
    use std::sync::{Arc, Mutex};

    /// One thing a guest's input did to the host's input.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Absolute(Action),
        Relative(Relative),
        /// Rebound to the display of this number.
        Rebind(u32),
    }

    /// What a guest's input did to the host's input, in order.
    #[derive(Default)]
    struct Posted {
        steps: Vec<Step>,
        /// Rebinds that fail before one succeeds.
        failing: usize,
        /// Posts refused once each, which leave no step.
        refused: Vec<Step>,
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Posted>>);

    impl Sink {
        fn post(&self, step: Step) -> Result<(), ()> {
            let mut posted = self.0.lock().unwrap();
            if let Some(index) = posted.refused.iter().position(|refused| *refused == step) {
                posted.refused.remove(index);
                return Err(());
            }
            posted.steps.push(step);
            Ok(())
        }

        fn refuse(&self, step: Step) {
            self.0.lock().unwrap().refused.push(step);
        }

        fn steps(&self) -> Vec<Step> {
            std::mem::take(&mut self.0.lock().unwrap().steps)
        }
    }

    impl InputSink for Sink {
        type Error = ();
        fn emit(&mut self, action: Action) -> Result<(), ()> {
            self.post(Step::Absolute(action))
        }
    }

    impl RelativeSink for Sink {
        fn relative(&mut self, relative: Relative) -> Result<(), &'static str> {
            self.post(Step::Relative(relative))
                .map_err(|()| "input_post_failed")
        }
    }

    impl Rebind for Sink {
        fn rebind(&mut self, geometry: &Geometry) -> Result<(), &'static str> {
            let mut posted = self.0.lock().unwrap();
            posted.steps.push(Step::Rebind(geometry.display_id()));
            if posted.failing > 0 {
                posted.failing -= 1;
                return Err("input_rebind_failed");
            }
            Ok(())
        }
    }

    fn moved(x: u16, y: u16) -> Step {
        Step::Absolute(Action::Move(Point { x, y }))
    }

    fn pressed(button: Button, edge: Edge, x: u16, y: u16) -> Step {
        Step::Absolute(Action::Button {
            button,
            edge,
            point: Point { x, y },
        })
    }

    fn button(edge: Edge, x: u16, y: u16) -> Step {
        pressed(Button::Primary, edge, x, y)
    }

    /// A button where the pointer last went.
    fn here(button: Button, edge: Edge) -> Step {
        Step::Relative(Relative::Button { button, edge })
    }

    fn motion(dx: i32, dy: i32) -> Step {
        Step::Relative(Relative::Motion { dx, dy })
    }

    fn held(buttons: &[Button]) -> Held {
        let mut held = Held::NONE;
        for button in buttons {
            held.set(*button, true);
        }
        held
    }

    const PRIMARY: Button = Button::Primary;
    const SECONDARY: Button = Button::Secondary;
    const MIDDLE: Button = Button::Middle;

    /// A held set from U1's wire keeps its three buttons as themselves and drops any other bit.
    #[test]
    fn a_held_set_from_the_wire_keeps_only_its_three_buttons() {
        assert_eq!(Held::from_bits(0b1111_1010), held(&[SECONDARY]));
    }

    /// A guest's drag presses once and lets go once, wherever it moves meanwhile, and the
    /// picture's last pixel reaches the display's far edge.
    #[test]
    fn a_guest_drag_presses_once_lets_go_once_and_reaches_the_far_edge() {
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let geometry = Geometry::of_display(1, (200, 100), 1);
        for step in [
            pointer(0, 0, false),
            pointer(0, 0, true),
            pointer(50, 5, true),
            pointer(100, 10, true),
            pointer(100, 10, false),
        ] {
            let pixel = (step.x, step.y);
            input
                .pointer(
                    Some(&geometry),
                    pixel,
                    Held::from_down(step.down),
                    SIZE,
                    |_| Ok(Some(sink.clone())),
                )
                .unwrap();
        }
        assert_eq!(
            sink.steps(),
            [
                moved(0, 0),
                moved(0, 0),
                button(Edge::Down, 0, 0),
                moved(32768, 32768),
                moved(65535, 65535),
                moved(65535, 65535),
                button(Edge::Up, 65535, 65535),
            ]
        );
    }

    /// A guest's secondary and middle buttons reach this Mac as themselves, never as the
    /// primary, and a change of several buttons lets go of every one before it presses any,
    /// each in the order primary, secondary, middle, each once.
    #[test]
    fn a_guests_buttons_reach_this_mac_as_themselves_and_come_apart_in_order() {
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let geometry = Geometry::of_display(1, (200, 100), 1);
        let sets: [&[Button]; 8] = [
            &[SECONDARY],
            &[],
            &[MIDDLE],
            &[PRIMARY],
            &[PRIMARY, SECONDARY],
            &[SECONDARY],
            &[PRIMARY, MIDDLE],
            &[],
        ];
        for set in sets {
            input
                .pointer(Some(&geometry), (0, 0), held(set), SIZE, |_| {
                    Ok(Some(sink.clone()))
                })
                .unwrap();
        }
        let buttons: Vec<_> = sink
            .steps()
            .into_iter()
            .filter(|step| *step != moved(0, 0))
            .collect();
        use Edge::{Down, Up};
        assert_eq!(
            buttons,
            [
                pressed(SECONDARY, Down, 0, 0),
                pressed(SECONDARY, Up, 0, 0),
                pressed(MIDDLE, Down, 0, 0),
                pressed(MIDDLE, Up, 0, 0),
                pressed(PRIMARY, Down, 0, 0),
                pressed(SECONDARY, Down, 0, 0),
                pressed(PRIMARY, Up, 0, 0),
                pressed(SECONDARY, Up, 0, 0),
                pressed(PRIMARY, Down, 0, 0),
                pressed(MIDDLE, Down, 0, 0),
                pressed(PRIMARY, Up, 0, 0),
                pressed(MIDDLE, Up, 0, 0),
            ]
        );
    }

    /// A guest's movement goes before the button changes of the same message, which land
    /// where the movement left the pointer; a message that does not move moves nothing, and
    /// the wheel turns where the pointer is.
    #[test]
    fn a_guests_movement_goes_first_and_its_buttons_land_where_it_left_the_pointer() {
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let geometry = Geometry::of_display(1, (200, 100), 1);
        let make = |_: &Geometry| Ok(Some(sink.clone()));
        input
            .motion(Some(&geometry), 7, -2, held(&[SECONDARY]), make)
            .unwrap();
        input
            .motion(Some(&geometry), 0, 0, Held::NONE, make)
            .unwrap();
        input.wheel(Some(&geometry), 3, -40, make).unwrap();
        assert_eq!(
            sink.steps(),
            [
                motion(7, -2),
                here(SECONDARY, Edge::Down),
                here(SECONDARY, Edge::Up),
                Step::Relative(Relative::Wheel {
                    horizontal: 3,
                    vertical: -40,
                }),
            ]
        );
    }

    /// Movement that piles up behind a busy main thread around a button change is posted as
    /// the guest made it: moved, pressed, then dragged; moved, let go, then moved, never one
    /// movement with the press or the release on the wrong side of it.
    #[test]
    fn movement_piled_up_around_a_button_change_is_posted_with_its_own_buttons() {
        use super::super::{Ask, MacDesktop, Mailbox, Slot};
        let desktop = MacDesktop {
            mailbox: Arc::new(Mailbox::new()),
            slot: Arc::new(Slot::default()),
            given: 0,
            sound: None,
            mic: crate::mic_setting::Allowing::new(),
            mic_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let right = held(&[SECONDARY]);
        for (dx, buttons) in [(5, right), (100, right), (5, Held::NONE), (200, Held::NONE)] {
            desktop.queue_motion(dx, 0, buttons).unwrap();
        }
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let geometry = Geometry::of_display(1, (200, 100), 1);
        let make = |_: &Geometry| Ok(Some(sink.clone()));
        for ask in desktop.mailbox.take() {
            let Ask::Motion { dx, dy, held, .. } = ask else {
                panic!("{ask:?}");
            };
            input.motion(Some(&geometry), dx, dy, held, make).unwrap();
        }
        assert_eq!(
            sink.steps(),
            [
                motion(5, 0),
                here(SECONDARY, Edge::Down),
                motion(100, 0),
                motion(5, 0),
                here(SECONDARY, Edge::Up),
                motion(200, 0),
            ]
        );
    }

    /// Every button a guest holds is let go once where the pointer last went, at the sink's
    /// teardown and before input follows a display that changed; a second teardown posts
    /// nothing.
    #[test]
    fn every_held_button_is_let_go_once_at_teardown_and_before_a_rebind() {
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let make = |_: &Geometry| Ok(Some(sink.clone()));
        let first = Geometry::of_display(1, (200, 100), 1);
        let all = held(&[PRIMARY, SECONDARY, MIDDLE]);
        input.motion(Some(&first), 1, 1, all, make).unwrap();
        sink.steps();
        let second = Geometry::of_display(2, (400, 200), 2);
        input.motion(Some(&second), 2, 2, all, make).unwrap();
        let let_go = [
            here(PRIMARY, Edge::Up),
            here(SECONDARY, Edge::Up),
            here(MIDDLE, Edge::Up),
        ];
        let pressed_again = [
            here(PRIMARY, Edge::Down),
            here(SECONDARY, Edge::Down),
            here(MIDDLE, Edge::Down),
        ];
        let mut expected = let_go.to_vec();
        expected.extend([Step::Rebind(2), motion(2, 2)]);
        expected.extend(pressed_again);
        assert_eq!(sink.steps(), expected);
        input.release().unwrap();
        assert_eq!(sink.steps(), let_go);
        input.release().unwrap();
        assert_eq!(sink.steps(), []);
    }

    /// A button whose press or release failed keeps its state on this Mac, so the next input
    /// makes the change again; a release that fails does not keep the others held.
    #[test]
    fn a_button_change_that_failed_is_made_by_the_next_input() {
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let make = |_: &Geometry| Ok(Some(sink.clone()));
        let first = Geometry::of_display(1, (200, 100), 1);
        sink.refuse(pressed(SECONDARY, Edge::Down, 0, 0));
        let all = held(&[PRIMARY, SECONDARY, MIDDLE]);
        assert!(input
            .pointer(Some(&first), (0, 0), all, SIZE, make)
            .is_err());
        input
            .pointer(Some(&first), (0, 0), all, SIZE, make)
            .unwrap();
        assert_eq!(
            sink.steps(),
            [
                moved(0, 0),
                pressed(PRIMARY, Edge::Down, 0, 0),
                moved(0, 0),
                pressed(SECONDARY, Edge::Down, 0, 0),
                pressed(MIDDLE, Edge::Down, 0, 0),
            ]
        );
        sink.refuse(here(PRIMARY, Edge::Up));
        let second = Geometry::of_display(2, (400, 200), 2);
        assert!(input.motion(Some(&second), 1, 0, Held::NONE, make).is_err());
        assert_eq!(
            sink.steps(),
            [here(SECONDARY, Edge::Up), here(MIDDLE, Edge::Up)],
            "the others are let go and the display is not taken"
        );
        input.motion(Some(&second), 1, 0, Held::NONE, make).unwrap();
        assert_eq!(
            sink.steps(),
            [here(PRIMARY, Edge::Up), Step::Rebind(2), motion(1, 0)]
        );
    }

    /// A display that changed under a held button gets the button let go where the pointer
    /// last went before input follows; a rebind that failed leaves input where it was, so the
    /// next pointer tries again, and none of this posts a pointer at the old geometry.
    #[test]
    fn a_held_button_comes_up_before_input_follows_a_display_and_a_failed_rebind_moves_nothing() {
        let sink = Sink::default();
        sink.0.lock().unwrap().failing = 1;
        let mut input = GuestInput::new();
        let make = |_: &Geometry| Ok(Some(sink.clone()));
        let down = Held::from_down(true);
        let first = Geometry::of_display(1, (200, 100), 1);
        input
            .pointer(Some(&first), (50, 5), down, SIZE, make)
            .unwrap();
        let second = Geometry::of_display(2, (400, 200), 2);
        assert_eq!(
            input.pointer(Some(&second), (100, 10), down, SIZE, make),
            Err("input_rebind_failed")
        );
        input
            .pointer(Some(&second), (100, 10), down, SIZE, make)
            .unwrap();
        assert_eq!(
            sink.steps(),
            [
                moved(32768, 32768),
                button(Edge::Down, 32768, 32768),
                here(PRIMARY, Edge::Up),
                Step::Rebind(2),
                Step::Rebind(2),
                moved(65535, 65535),
                button(Edge::Down, 65535, 65535),
            ]
        );
    }

    /// A guest whose session ends with its button down leaves no button held on this Mac:
    /// it is let go where the pointer last went, so a drag that ends with the session does not
    /// jump back to where it began. One that cannot have input (Accessibility not granted)
    /// posts nothing and says so.
    #[test]
    fn an_ended_guest_leaves_no_button_held_and_one_without_input_posts_nothing() {
        let sink = Sink::default();
        let mut input = GuestInput::new();
        let geometry = Geometry::of_display(1, (200, 100), 1);
        let make = |_: &Geometry| Ok(Some(sink.clone()));
        let down = Held::from_down(true);
        input
            .pointer(Some(&geometry), (0, 0), down, SIZE, make)
            .unwrap();
        input
            .pointer(Some(&geometry), (100, 10), down, SIZE, make)
            .unwrap();
        sink.steps();
        input.release().unwrap();
        assert_eq!(sink.steps(), [here(PRIMARY, Edge::Up)]);
        input.release().unwrap();
        assert_eq!(sink.steps(), []);

        let mut none = GuestInput::<Sink>::new();
        assert!(none
            .pointer(Some(&geometry), (0, 0), down, SIZE, |_| Ok(None))
            .is_err());
        assert!(none.release().is_ok());
    }

    const B: u16 = 0x05;
    const SHIFT: u16 = 0xe1;

    fn keyed(usage: u16, transition: KeyTransition) -> Step {
        Step::Absolute(Action::Key {
            key: key_of(usage),
            transition,
        })
    }

    /// The display these tests point at, unless one says otherwise.
    fn display() -> Geometry {
        Geometry::of_display(1, (200, 100), 1)
    }

    /// The guest's input as these tests drive it, posting into `sink`.
    struct Driven {
        input: GuestInput<Sink>,
        sink: Sink,
    }

    impl Driven {
        fn new() -> Self {
            Self {
                input: GuestInput::new(),
                sink: Sink::default(),
            }
        }

        /// A key on the display of `geometry`; None while its geometry cannot be read.
        fn key_on(
            &mut self,
            geometry: Option<&Geometry>,
            usage: u16,
            transition: KeyTransition,
        ) -> Result<(), &'static str> {
            let sink = self.sink.clone();
            self.input
                .key(geometry, key_of(usage), transition, |_| Ok(Some(sink)))
        }

        fn key(&mut self, usage: u16, transition: KeyTransition) -> Result<(), &'static str> {
            self.key_on(Some(&display()), usage, transition)
        }

        /// A pointer on the display of `geometry`, holding `buttons` after it; None while its
        /// geometry cannot be read.
        fn point_on(
            &mut self,
            geometry: Option<&Geometry>,
            pixel: (u16, u16),
            buttons: &[Button],
        ) -> Result<(), &'static str> {
            let sink = self.sink.clone();
            self.input
                .pointer(geometry, pixel, held(buttons), SIZE, |_| Ok(Some(sink)))
        }
    }

    /// A guest's keys reach the screen as a controller would let them, with no pointer first:
    /// a key goes down once however often its down comes, repeats only while it is held and
    /// never as a modifier, and comes up once.
    #[test]
    fn a_guests_keys_go_down_once_repeat_only_while_held_and_come_up_once() {
        let mut driven = Driven::new();
        for (usage, transition) in [
            (A, KeyTransition::Down),
            (A, KeyTransition::Down),
            (A, KeyTransition::Repeat),
            (B, KeyTransition::Repeat),
            (B, KeyTransition::Up),
            (SHIFT, KeyTransition::Down),
            (SHIFT, KeyTransition::Repeat),
            (A, KeyTransition::Up),
            (A, KeyTransition::Up),
            (A, KeyTransition::Repeat),
            (SHIFT, KeyTransition::Up),
        ] {
            driven.key(usage, transition).unwrap();
        }
        assert_eq!(
            driven.sink.steps(),
            [
                keyed(A, KeyTransition::Down),
                keyed(A, KeyTransition::Repeat),
                keyed(SHIFT, KeyTransition::Down),
                keyed(A, KeyTransition::Up),
                keyed(SHIFT, KeyTransition::Up),
            ]
        );
    }

    /// A guest whose session ends holding keys and buttons leaves none of them held, let go as
    /// a controller lets go: the keys that are not modifiers, the buttons where the pointer last
    /// went, then the modifiers.
    #[test]
    fn an_ended_guest_leaves_no_key_held_and_lets_modifiers_go_last() {
        let mut driven = Driven::new();
        driven.key(SHIFT, KeyTransition::Down).unwrap();
        driven.key(A, KeyTransition::Down).unwrap();
        driven
            .point_on(Some(&display()), (0, 0), &[PRIMARY, MIDDLE])
            .unwrap();
        driven.sink.steps();
        driven.input.release().unwrap();
        driven.input.release().unwrap();
        assert_eq!(
            driven.sink.steps(),
            [
                keyed(A, KeyTransition::Up),
                here(PRIMARY, Edge::Up),
                here(MIDDLE, Edge::Up),
                keyed(SHIFT, KeyTransition::Up),
            ],
            "each let go once"
        );
    }

    /// A key is held only once its down posted, as a button is
    /// ([`a_button_change_that_failed_is_made_by_the_next_input`]): one whose down failed is
    /// not held, so its up posts nothing and the next down presses it, and no later event
    /// carries it. A key whose up failed stays held, and the session's end lets go of it.
    #[test]
    fn a_key_is_held_only_once_its_down_posted_and_until_its_up_posted() {
        let mut driven = Driven::new();
        driven.key(A, KeyTransition::Down).unwrap();
        driven.sink.refuse(keyed(A, KeyTransition::Up));
        assert_eq!(driven.key(A, KeyTransition::Up), Err(POST_FAILED));
        driven.sink.refuse(keyed(SHIFT, KeyTransition::Down));
        assert_eq!(driven.key(SHIFT, KeyTransition::Down), Err(POST_FAILED));
        driven.key(SHIFT, KeyTransition::Up).unwrap();
        driven.key(SHIFT, KeyTransition::Repeat).unwrap();
        driven.sink.refuse(keyed(B, KeyTransition::Down));
        assert_eq!(driven.key(B, KeyTransition::Down), Err(POST_FAILED));
        driven.key(B, KeyTransition::Down).unwrap();
        driven.input.release().unwrap();
        assert_eq!(
            driven.sink.steps(),
            [
                keyed(A, KeyTransition::Down),
                keyed(B, KeyTransition::Down),
                keyed(A, KeyTransition::Up),
                keyed(B, KeyTransition::Up),
            ]
        );
    }

    /// A display that changed under held keys gets them let go before input follows it, also
    /// when the rebind then fails; the guest's own up of a key let go so posts nothing.
    #[test]
    fn held_keys_come_up_before_input_follows_a_display() {
        let mut driven = Driven::new();
        driven.key(SHIFT, KeyTransition::Down).unwrap();
        driven.key(A, KeyTransition::Down).unwrap();
        driven.sink.steps();
        driven.sink.0.lock().unwrap().failing = 1;
        let second = Geometry::of_display(2, (400, 200), 2);
        assert_eq!(
            driven.key_on(Some(&second), B, KeyTransition::Down),
            Err("input_rebind_failed")
        );
        assert_eq!(
            driven.sink.steps(),
            [
                keyed(A, KeyTransition::Up),
                keyed(SHIFT, KeyTransition::Up),
                Step::Rebind(2),
            ],
            "let go before the rebind was tried"
        );
        driven.key_on(Some(&second), A, KeyTransition::Up).unwrap();
        driven
            .key_on(Some(&second), B, KeyTransition::Down)
            .unwrap();
        assert_eq!(
            driven.sink.steps(),
            [Step::Rebind(2), keyed(B, KeyTransition::Down)],
            "the up of a key let go posts nothing"
        );
    }

    /// While the display's geometry cannot be read (a display that is changing), what the guest
    /// lets go of still comes up on this Mac, or it would stay down until the guest's next input
    /// or the session's end: the up of a key it holds, and each button a pointer or movement no
    /// longer holds, where the pointer last went, through the sink already bound. Anything else
    /// has nowhere to go and is dropped as unbound, a press asked beside a release too, and
    /// nothing that came up so is let go again at the end.
    #[test]
    fn what_the_guest_lets_go_of_comes_up_while_the_display_geometry_cannot_be_read() {
        let mut driven = Driven::new();
        assert_eq!(driven.key_on(None, A, KeyTransition::Up), Err(UNBOUND));
        driven.key(SHIFT, KeyTransition::Down).unwrap();
        driven
            .point_on(Some(&display()), (50, 0), &[PRIMARY, SECONDARY])
            .unwrap();
        driven.sink.steps();
        assert_eq!(driven.key_on(None, A, KeyTransition::Down), Err(UNBOUND));
        assert_eq!(driven.key_on(None, B, KeyTransition::Up), Err(UNBOUND));
        assert_eq!(
            driven.point_on(None, (60, 5), &[PRIMARY, SECONDARY]),
            Err(UNBOUND)
        );
        let make = |_: &Geometry| Ok(Some(driven.sink.clone()));
        assert_eq!(driven.input.wheel(None, 0, 1, make), Err(UNBOUND));
        driven.key_on(None, SHIFT, KeyTransition::Up).unwrap();
        let make = |_: &Geometry| Ok(Some(driven.sink.clone()));
        assert_eq!(
            driven
                .input
                .motion(None, 3, 3, held(&[SECONDARY, MIDDLE]), make),
            Err(UNBOUND)
        );
        driven.point_on(None, (60, 5), &[]).unwrap();
        assert_eq!(driven.point_on(None, (60, 5), &[]), Err(UNBOUND));
        driven.input.release().unwrap();
        assert_eq!(
            driven.sink.steps(),
            [
                keyed(SHIFT, KeyTransition::Up),
                here(PRIMARY, Edge::Up),
                here(SECONDARY, Edge::Up),
            ]
        );
    }

    /// The line a session's end writes says how far its pointers and keys got, stage by stage,
    /// what the system answered each event the guest's input posted, by status, how many
    /// movements and wheels it handed in and how many were added into one waiting, and the
    /// presses posted, by button. Counts only.
    #[test]
    fn a_sessions_input_line_says_how_far_its_pointers_and_keys_got() {
        let mut passage = Passage {
            posted: 5,
            withdrawn: 1,
            taken: 4,
            idle: 1,
            unbound: 1,
            keys: 6,
            keys_withdrawn: 2,
            ..Passage::default()
        };
        assert_eq!(
            passage.line(),
            "guest_input points=5 withdrawn=1 taken=4 idle=1 unbound=1 keys=6 keys_withdrawn=2 \
             statuses=none motions=0 merged=0 wheels=0 presses=0,0,0"
        );
        passage.statuses.insert(7, 1);
        passage.statuses.insert(0, 3);
        (passage.motions, passage.merged, passage.wheels) = (40, 31, 2);
        passage.presses = [2, 1, 0];
        assert_eq!(
            passage.line(),
            "guest_input points=5 withdrawn=1 taken=4 idle=1 unbound=1 keys=6 keys_withdrawn=2 \
             statuses=0:3,7:1 motions=40 merged=31 wheels=2 presses=2,1,0"
        );
    }

    /// The presses counted for a session's line are those the system took, by button: a
    /// release is no press, and a press the system refused is not counted as one.
    #[test]
    fn only_presses_the_system_took_are_counted_by_button() {
        let counts = Counted::default();
        for (button, edge, status) in [
            (PRIMARY, Edge::Down, 0),
            (SECONDARY, Edge::Down, 0),
            (SECONDARY, Edge::Up, 0),
            (MIDDLE, Edge::Down, 7),
            (SECONDARY, Edge::Down, 0),
        ] {
            counts
                .borrow_mut()
                .count(status, (edge == Edge::Down).then_some(button));
        }
        let counts = counts.borrow();
        assert_eq!(counts.presses, [1, 2, 0]);
        assert_eq!(counts.statuses, BTreeMap::from([(0, 4), (7, 1)]));
    }
}
