//! The switch machine against a stand-in platform (the display-switch design, section 10):
//! the platform's capture, feed and list are plain values, and its input is the real
//! `rdx_input::Controller` over a sink that records what it applied and to which display's
//! geometry.

use super::*;
use rdx_input::{
    displays::decode_state, viewer::encode, Action, Button, Controller, Edge, Grant, InputSink,
    KeyTransition, Message, PhysicalKey, Point, SessionEpoch,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

/// What the machine asked of the platform, and when it took a layout generation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Close,
    Layout(u16),
    EndLease,
    Repoint(u8),
    Open,
}

/// What the recording sink applied, with the display its geometry was of at that moment, and
/// each time the platform pointed it at another display.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Applied {
    Action(Action, u8),
    Rebound(u8),
}

#[derive(Clone)]
struct Recorder {
    /// The display whose geometry the sink applies actions to.
    geometry: u8,
    log: Rc<RefCell<Vec<Applied>>>,
}

impl InputSink for Recorder {
    type Error = ();
    fn emit(&mut self, action: Action) -> Result<(), ()> {
        self.log
            .borrow_mut()
            .push(Applied::Action(action, self.geometry));
        Ok(())
    }
}

/// The platform: a list to hand out, capture pointed at one display, a feed that encodes
/// samples only while open (and keeps the newest while closed), and the session's input.
struct Stand {
    next_list: RefCell<Option<Displays>>,
    calls: RefCell<Vec<Call>>,
    /// The display capture samples, and the one a re-point asked for.
    capturing: Cell<u8>,
    asked: Cell<Option<u8>>,
    repoint: Cell<Repoint>,
    can_capture: Cell<bool>,
    is_feed_open: Cell<bool>,
    newest: Cell<Option<u8>>,
    /// Every frame the encoder made, by the display its sample was of.
    encoded: RefCell<Vec<u8>>,
    input: RefCell<Controller<Recorder>>,
    applied: Rc<RefCell<Vec<Applied>>>,
    now: Cell<Duration>,
    showings: RefCell<Vec<Showing>>,
    layout: Cell<u16>,
}

impl Stand {
    fn new(capturing: u8) -> Self {
        let applied = Rc::new(RefCell::new(Vec::new()));
        let sink = Recorder {
            geometry: capturing,
            log: Rc::clone(&applied),
        };
        Self {
            next_list: RefCell::new(None),
            calls: RefCell::new(Vec::new()),
            capturing: Cell::new(capturing),
            asked: Cell::new(None),
            repoint: Cell::new(Repoint::Pending),
            can_capture: Cell::new(true),
            is_feed_open: Cell::new(true),
            newest: Cell::new(None),
            encoded: RefCell::new(Vec::new()),
            input: RefCell::new(Controller::new(SessionEpoch::new(7).unwrap(), sink)),
            applied,
            now: Cell::new(Duration::ZERO),
            showings: RefCell::new(Vec::new()),
            layout: Cell::new(40),
        }
    }

    fn list(&self, displays: Vec<PlatformDisplay>) {
        let capturing = Some(key(self.capturing.get()));
        *self.next_list.borrow_mut() = Some(Displays {
            displays,
            capturing,
        });
    }

    /// Capture hands the feed a sample of the display it is pointed at.
    fn sample(&self) {
        let display = self.capturing.get();
        if self.is_feed_open.get() {
            self.encoded.borrow_mut().push(display);
        } else {
            self.newest.set(Some(display));
        }
    }

    /// The re-pointed capture's first complete sample: it reaches the closed feed, and the
    /// input sink is pointed at the new display, which needs no lease to be armed.
    fn first_sample(&self) {
        let display = self.asked.get().expect("a re-point");
        self.capturing.set(display);
        self.sample();
        let mut input = self.input.borrow_mut();
        let sink = input.sink_mut().expect("no lease is armed during a switch");
        sink.geometry = display;
        self.applied.borrow_mut().push(Applied::Rebound(display));
        self.repoint.set(Repoint::Shown);
    }

    fn calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.calls.borrow_mut())
    }

    fn applied(&self) -> Vec<Applied> {
        std::mem::take(&mut self.applied.borrow_mut())
    }

    fn encoded(&self) -> Vec<u8> {
        std::mem::take(&mut self.encoded.borrow_mut())
    }

    /// A grant, made only while the machine does not hold input, as the session's loop sends
    /// one.
    fn grant(&self, machine: &DisplaySwitch) -> Option<Grant> {
        if machine.is_input_held() {
            return None;
        }
        let mut input = self.input.borrow_mut();
        input.tick(self.now.get()).unwrap()
    }

    fn send(&self, grant: Grant, sequence: u64, message: Message) {
        let packet = encode(grant, sequence, message).unwrap();
        let mut input = self.input.borrow_mut();
        input.receive(packet.as_bytes(), self.now.get()).unwrap();
    }
}

impl DisplayPlatform for Stand {
    fn take_displays(&self) -> Option<Displays> {
        self.next_list.borrow_mut().take()
    }

    fn can_capture(&self) -> bool {
        self.can_capture.get()
    }

    fn close_feed(&self) {
        self.calls.borrow_mut().push(Call::Close);
        self.is_feed_open.set(false);
    }

    fn end_lease(&self) {
        self.calls.borrow_mut().push(Call::EndLease);
        let now = self.now.get();
        self.input.borrow_mut().revoke_lease(now).unwrap();
    }

    fn repoint(&self, display: &DisplayKey) {
        let display = number(display);
        self.calls.borrow_mut().push(Call::Repoint(display));
        self.asked.set(Some(display));
        self.repoint.set(Repoint::Pending);
    }

    fn repoint_state(&self) -> Repoint {
        self.repoint.get()
    }

    fn open_feed(&self) {
        self.calls.borrow_mut().push(Call::Open);
        self.is_feed_open.set(true);
        // The encoder starts with a key frame of the newest sample.
        if let Some(newest) = self.newest.take() {
            self.encoded.borrow_mut().push(newest);
        }
    }

    fn showing(&self, showing: Showing) {
        self.showings.borrow_mut().push(showing);
    }
}

fn key(number: u8) -> DisplayKey {
    DisplayKey::new(&[0xd5, number])
}

fn number(key: &DisplayKey) -> u8 {
    key.0[1]
}

/// A 1920 x 1080 display at `x` points, selectable.
fn display(number: u8, x: i32) -> PlatformDisplay {
    PlatformDisplay {
        key: key(number),
        is_main: false,
        is_built_in: false,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: 3840,
        pixel_height: 2160,
        scale_percent: 200,
        x,
        y: 0,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        rotation: 0,
    }
}

fn main_display(number: u8) -> PlatformDisplay {
    PlatformDisplay {
        is_main: true,
        is_built_in: true,
        ..display(number, 0)
    }
}

/// The main display 1, display 2 to its right and display 3 to the right of that.
fn three() -> Vec<PlatformDisplay> {
    vec![main_display(1), display(2, 1920), display(3, 3840)]
}

const MS: Duration = Duration::from_millis(1);

/// The machine and its platform at a clock the test moves.
struct Desk {
    machine: DisplaySwitch,
    stand: Stand,
}

impl Desk {
    /// A session showing display 1 of `displays`, its first state sent.
    fn started(displays: Vec<PlatformDisplay>) -> Self {
        let mut desk = Self {
            machine: DisplaySwitch::new(),
            stand: Stand::new(1),
        };
        desk.stand.list(displays);
        desk.turn().expect("the first turn");
        desk.sent().expect("the first state");
        desk
    }

    fn at(&mut self, time: Duration) {
        self.stand.now.set(time);
    }

    fn turn(&mut self) -> Result<(), &'static str> {
        let stand = &self.stand;
        let mut begin_layout = || {
            let layout = stand.layout.get().wrapping_add(1);
            stand.layout.set(layout);
            stand.calls.borrow_mut().push(Call::Layout(layout));
            layout
        };
        self.machine.turn(stand.now.get(), stand, &mut begin_layout)
    }

    /// The state due now, decoded, which is then sent.
    fn sent(&mut self) -> Option<State> {
        let now = self.stand.now.get();
        let bytes = self.machine.state_due(now)?;
        self.machine.state_sent(now);
        Some(decode_state(&bytes).expect("a state within the rules"))
    }

    fn select(&mut self, display: u8, serial: u16) {
        self.machine.select(Select { display, serial });
    }
}

fn press(key_usage: u16) -> Action {
    Action::Key {
        key: PhysicalKey::new(key_usage).unwrap(),
        transition: KeyTransition::Down,
    }
}

fn button(edge: Edge) -> Action {
    Action::Button {
        button: Button::Primary,
        edge,
        point: Point { x: 10, y: 20 },
    }
}

/// "A frame is submitted between the closed feed and the first new sample; a state goes out
/// before that sample" (section 10, switch machine). The six steps of section 5 in their
/// order: the feed closes before anything else, the layout generation is taken while nothing
/// of the old display can be encoded, the lease ends, capture is re-pointed; samples of the
/// old display that still come are not encoded, no state goes out until the new display's
/// first sample, and then the feed opens with that sample and the state holds input for the
/// new picture.
#[test]
fn a_switch_encodes_nothing_of_the_old_display_and_says_nothing_until_the_new_one_is_sampled() {
    let mut desk = Desk::started(three());
    desk.stand.sample();
    assert_eq!(desk.stand.encoded(), [1]);

    // Past the 250 ms that keep states apart, so the state waits only for the sample.
    desk.at(300 * MS);
    desk.select(2, 1);
    desk.turn().unwrap();
    assert_eq!(
        desk.stand.calls(),
        [
            Call::Close,
            Call::Layout(41),
            Call::EndLease,
            Call::Repoint(2)
        ]
    );
    for _ in 0..3 {
        desk.stand.sample();
        desk.at(desk.stand.now.get() + 20 * MS);
        desk.turn().unwrap();
        assert_eq!(
            desk.sent(),
            None,
            "no state before the new display's sample"
        );
    }
    assert!(
        desk.stand.encoded().is_empty(),
        "the old display after the feed closed"
    );
    assert_eq!(desk.stand.calls(), []);

    desk.stand.first_sample();
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls(), [Call::Open]);
    assert_eq!(
        desk.stand.encoded(),
        [2],
        "the key frame is of the new display"
    );
    let state = desk.sent().expect("the state of the new picture");
    assert_eq!(
        (state.is_input_held, state.picture_gen, state.layout_gen),
        (true, 2, 41)
    );
    assert_eq!(
        (
            state.current_display,
            state.select_serial,
            state.select_result,
            state.reason
        ),
        (2, 1, SelectResult::Applied, PictureReason::Requested)
    );
    let last = desk.stand.showings.borrow().last().copied().unwrap();
    assert_eq!(
        (last.position, last.count, last.picture_gen),
        (Some(2), 3, 2)
    );
    assert_eq!(
        last.lifecycle_line(),
        "session display gen=2 reason=requested displays=3"
    );
}

/// "The 1.5 s bound does not return to the old display" (section 10): a switch whose display
/// gives no sample returns, after 1.5 s and not before, to the display it left, as a new picture
/// with reason 4 and select result 2; one that fails at once returns at once; and a return that
/// fails too goes on to the main display, then to none.
#[test]
fn a_switch_that_shows_no_sample_returns_to_the_display_it_left() {
    let mut desk = Desk::started(three());
    desk.select(2, 1);
    desk.turn().unwrap();
    desk.stand.calls();
    desk.at(1499 * MS);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls(), [], "not before the bound");
    desk.at(1500 * MS);
    desk.turn().unwrap();
    assert_eq!(
        desk.stand.calls(),
        [
            Call::Close,
            Call::Layout(42),
            Call::EndLease,
            Call::Repoint(1)
        ]
    );
    desk.stand.first_sample();
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    assert_eq!(
        (state.current_display, state.picture_gen, state.layout_gen),
        (1, 3, 42)
    );
    assert_eq!(
        (state.reason, state.select_result, state.select_serial),
        (PictureReason::CaptureFailed, SelectResult::CaptureFailed, 1)
    );
    assert_eq!(desk.machine.totals().fallbacks, 1);

    // From display 2 to 3, which fails at once, and back to 2, which fails too: on to the
    // main display.
    desk.at(3 * Duration::from_secs(1));
    desk.select(2, 2);
    desk.turn().unwrap();
    desk.stand.first_sample();
    desk.turn().unwrap();
    desk.sent().unwrap();
    desk.at(4 * Duration::from_secs(1));
    desk.select(3, 3);
    desk.turn().unwrap();
    desk.stand.calls();
    desk.stand.repoint.set(Repoint::Failed);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls().last(), Some(&Call::Repoint(2)));
    desk.stand.repoint.set(Repoint::Failed);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls().last(), Some(&Call::Repoint(1)));
    desk.stand.repoint.set(Repoint::Failed);
    desk.turn().unwrap();
    let calls = desk.stand.calls();
    assert!(!calls.contains(&Call::Repoint(3)), "{calls:?}");
    let state = desk.sent().expect("a state of no display");
    assert_eq!((state.current_display, state.is_input_held), (0, true));
    assert_eq!(state.select_result, SelectResult::CaptureFailed);
}

/// "A result 1 is not given for a not-selectable id" (section 10): an unknown id and one that
/// is listed as not selectable are answered result 1 and switch nothing; the display already
/// shown is answered with its serial and no switch; a select while the desktop cannot be
/// captured is answered result 2 at once.
#[test]
fn a_select_that_cannot_switch_is_answered_without_a_switch() {
    let mut displays = three();
    displays[2].is_selectable = false;
    let mut desk = Desk::started(displays);
    let answers = [
        (3, 1, SelectResult::NoSuchDisplay),
        (9, 2, SelectResult::NoSuchDisplay),
        (1, 3, SelectResult::Applied),
    ];
    let mut at = Duration::ZERO;
    for (display, serial, result) in answers {
        at += SWITCH_INTERVAL;
        desk.at(at);
        desk.select(display, serial);
        desk.turn().unwrap();
        let state = desk.sent().expect("an answer");
        assert_eq!((state.select_serial, state.select_result), (serial, result));
        assert_eq!((state.picture_gen, state.current_display), (1, 1));
        assert!(!state.displays[2].is_selectable);
    }
    desk.stand.can_capture.set(false);
    desk.at(at + SWITCH_INTERVAL);
    desk.select(2, 4);
    desk.turn().unwrap();
    let state = desk.sent().expect("an answer");
    assert_eq!(
        (state.select_serial, state.select_result),
        (4, SelectResult::CaptureFailed)
    );
    assert_eq!(desk.stand.calls(), [], "nothing switched");
}

/// "A release is missing or goes out after the re-point; any action other than a release
/// reaches the sink between the lease's end and DISPLAY_READY; a DISPLAY_READY for an older
/// generation opens input" (section 10, no input on the old display's geometry). A key and a
/// button held on display 1 are released to display 1's geometry when the lease ends, before
/// capture is re-pointed and before the sink is pointed at display 2; input stays held through
/// the switch and past a DISPLAY_READY of the old picture, and what comes under the next grant
/// lands on display 2.
#[test]
fn input_held_on_the_old_display_is_released_there_and_none_lands_until_the_new_one_is_ready() {
    let mut desk = Desk::started(three());
    let grant = desk
        .stand
        .grant(&desk.machine)
        .expect("input is open at the start");
    desk.stand.send(grant, 1, Message::Reset);
    desk.stand.send(grant, 2, Message::Input(press(4)));
    desk.stand
        .send(grant, 3, Message::Input(button(Edge::Down)));
    desk.stand.applied();

    desk.at(300 * MS);
    desk.select(2, 1);
    desk.turn().unwrap();
    let calls = desk.stand.calls();
    let ended = calls
        .iter()
        .position(|call| *call == Call::EndLease)
        .unwrap();
    let repointed = calls
        .iter()
        .position(|call| *call == Call::Repoint(2))
        .unwrap();
    assert!(ended < repointed, "{calls:?}");
    let released = desk.stand.applied();
    let up = Action::Key {
        key: PhysicalKey::new(4).unwrap(),
        transition: KeyTransition::Up,
    };
    assert!(released.contains(&Applied::Action(up, 1)), "{released:?}");
    assert!(
        released.contains(&Applied::Action(button(Edge::Up), 1)),
        "{released:?}"
    );
    assert_eq!(released.len(), 2, "{released:?}");
    // Under the grant of the lease that ended, nothing lands.
    desk.stand.send(grant, 4, Message::Input(press(5)));
    assert_eq!(
        desk.stand.grant(&desk.machine),
        None,
        "no grant during the switch"
    );

    desk.stand.first_sample();
    desk.turn().unwrap();
    assert_eq!(desk.stand.applied(), [Applied::Rebound(2)]);
    desk.machine.ready(Ready { picture_gen: 2 });
    assert!(
        desk.machine.is_input_held(),
        "a ready before the state named the picture"
    );
    let state = desk.sent().unwrap();
    assert!(state.is_input_held);
    desk.machine.ready(Ready { picture_gen: 1 });
    assert!(desk.machine.is_input_held(), "a ready of the old picture");
    assert_eq!(desk.stand.grant(&desk.machine), None);

    desk.machine.ready(Ready { picture_gen: 2 });
    assert!(!desk.machine.is_input_held());
    let next = desk
        .stand
        .grant(&desk.machine)
        .expect("a grant once the viewer is ready");
    desk.stand.send(next, 1, Message::Reset);
    desk.stand.send(next, 2, Message::Input(button(Edge::Down)));
    assert_eq!(
        desk.stand.applied(),
        [Applied::Action(button(Edge::Down), 2)]
    );
}

/// A DISPLAY_READY of the picture the viewer was sent opens input although another display's
/// change has made a state of the same picture owed: that state names no new picture, so input
/// never waits for it.
#[test]
fn a_ready_of_the_sent_picture_opens_input_while_a_new_list_of_it_is_owed() {
    let mut desk = Desk::started(three());
    desk.at(300 * MS);
    desk.select(2, 1);
    desk.turn().unwrap();
    desk.stand.first_sample();
    desk.turn().unwrap();
    let state = desk.sent().expect("the state of the new picture");
    assert_eq!((state.picture_gen, state.is_input_held), (2, true));

    let mut moved = three();
    moved[2].x = 5760;
    desk.stand.list(moved);
    desk.turn().unwrap();
    assert!(!desk.machine.is_switching(), "another display moved");
    desk.machine.ready(Ready { picture_gen: 2 });
    assert!(
        !desk.machine.is_input_held(),
        "input waits for no new picture"
    );
    desk.at(Duration::from_secs(1));
    let state = desk.sent().expect("the new list");
    assert_eq!((state.picture_gen, state.is_input_held), (2, false));
}

/// "The session ends; the fallback is not the main display; a change of another display holds
/// input" (section 10, removal and geometry change). The shown display unplugged falls back to
/// the main display as reason 2; the shown display's new resolution re-points it as reason 3;
/// another display's change is a new list and nothing else; no display at all holds input as
/// display 0 and ends the session only after 30 s, unless a display returns.
#[test]
fn a_display_that_changes_under_the_session_is_followed_and_ends_nothing() {
    let mut desk = Desk::started(three());
    desk.at(300 * MS);
    desk.select(2, 1);
    desk.turn().unwrap();
    desk.stand.first_sample();
    desk.turn().unwrap();
    desk.sent().unwrap();
    desk.machine.ready(Ready { picture_gen: 2 });
    desk.stand.calls();

    desk.at(Duration::from_secs(1));
    desk.stand.list(vec![main_display(1), display(3, 3840)]);
    desk.turn().unwrap();
    assert_eq!(
        desk.stand.calls(),
        [
            Call::Close,
            Call::Layout(42),
            Call::EndLease,
            Call::Repoint(1)
        ]
    );
    desk.stand.first_sample();
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    assert_eq!(
        (state.current_display, state.reason, state.is_input_held),
        (1, PictureReason::DisplayRemoved, true)
    );
    assert_eq!(state.displays.len(), 2);
    desk.machine.ready(Ready { picture_gen: 3 });

    desk.at(Duration::from_secs(2));
    let mut resized = main_display(1);
    (resized.pixel_width, resized.pixel_height) = (2560, 1600);
    desk.stand.list(vec![resized.clone(), display(3, 3840)]);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls().last(), Some(&Call::Repoint(1)));
    desk.stand.first_sample();
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    assert_eq!(
        (state.current_display, state.reason, state.picture_gen),
        (1, PictureReason::GeometryChanged, 4)
    );
    assert_eq!(state.displays[0].pixel_width, 2560);
    desk.machine.ready(Ready { picture_gen: 4 });
    desk.stand.calls();

    desk.at(Duration::from_secs(3));
    let list_rev = state.list_rev;
    desk.stand
        .list(vec![resized.clone(), display(3, 3840), display(2, 5760)]);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls(), [], "another display's change");
    let state = desk.sent().unwrap();
    assert_eq!(
        (state.list_rev, state.picture_gen, state.is_input_held),
        (list_rev.wrapping_add(1), 4, false)
    );
    assert!(!desk.machine.is_input_held());

    desk.at(Duration::from_secs(4));
    desk.stand.list(vec![]);
    desk.turn().unwrap();
    let state = desk.sent().expect("a state of no display");
    assert_eq!((state.current_display, state.is_input_held), (0, true));
    desk.at(Duration::from_secs(33));
    assert_eq!(desk.turn(), Ok(()), "a display returned in time");
    desk.stand.list(vec![resized]);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls().last(), Some(&Call::Repoint(1)));
    desk.stand.first_sample();
    desk.turn().unwrap();
    assert_eq!(desk.sent().unwrap().current_display, 1);

    desk.at(Duration::from_secs(40));
    desk.stand.list(vec![]);
    desk.turn().unwrap();
    desk.at(Duration::from_secs(69));
    assert_eq!(desk.turn(), Ok(()));
    desk.at(Duration::from_secs(70));
    assert_eq!(desk.turn(), Err(NO_DISPLAY));
}

/// "More than two switches are applied, or the last one is not" (section 10, latest wins and
/// spacing): 20 selects in a second, over a clock the test moves and a capture that shows each
/// display at once, apply two switches within that second and then the last one, which the
/// newest state answers.
#[test]
fn of_twenty_selects_in_a_second_two_switch_and_then_the_last() {
    let mut desk = Desk::started(three());
    let mut switches_in_the_second = 0;
    let mut last = 0;
    for step in 0..40u16 {
        desk.at(u32::from(step) * 50 * MS);
        if step < 20 {
            let display = [2, 3, 1][usize::from(step % 3)];
            desk.select(display, step + 1);
            last = display;
        }
        desk.turn().unwrap();
        if desk.stand.repoint.get() == Repoint::Pending && desk.stand.asked.get().is_some() {
            if step < 20 {
                switches_in_the_second += 1;
            }
            desk.stand.first_sample();
            desk.turn().unwrap();
            desk.stand.asked.set(None);
        }
        if let Some(state) = desk.sent() {
            desk.machine.ready(Ready {
                picture_gen: state.picture_gen,
            });
        }
    }
    assert!(
        switches_in_the_second <= 2,
        "{switches_in_the_second} switches"
    );
    let state = desk.machine.state();
    assert_eq!((state.current_display, state.select_serial), (last, 20));
}

/// The id table and the order (section 3): ids are given in the first listing's order, main
/// display first, then by x and y; a display that goes and returns keeps its id and a new one
/// gets the next; more than 16 are listed as 16 with flag bit 1; and states go at most once
/// every 250 ms, the newest winning.
#[test]
fn ids_follow_the_first_order_never_change_and_states_are_spaced() {
    let mut desk = Desk {
        machine: DisplaySwitch::new(),
        stand: Stand::new(1),
    };
    desk.stand.list(vec![
        display(2, -1920),
        display(3, 1920),
        main_display(1),
        PlatformDisplay {
            y: -1080,
            ..display(4, 1920)
        },
    ]);
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    let ids: Vec<_> = state
        .displays
        .iter()
        .map(|entry| (entry.id, entry.x, entry.y))
        .collect();
    assert_eq!(
        ids,
        [(1, 0, 0), (2, -1920, 0), (3, 1920, -1080), (4, 1920, 0)]
    );
    assert_eq!(
        (state.picture_gen, state.reason, state.is_input_held),
        (1, PictureReason::SessionStart, false)
    );

    desk.at(10 * MS);
    desk.stand.list(vec![main_display(1), display(3, 1920)]);
    desk.turn().unwrap();
    assert_eq!(desk.sent(), None, "within 250 ms of the last state");
    desk.at(100 * MS);
    desk.stand.list(vec![
        main_display(1),
        display(3, 1920),
        display(2, -1920),
        display(5, 3840),
    ]);
    desk.turn().unwrap();
    assert_eq!(desk.machine.next_due(100 * MS), Some(150 * MS));
    desk.at(250 * MS);
    desk.turn().unwrap();
    let state = desk.sent().expect("the newest list");
    // Display 3 kept the id 4 of its first listing, behind display 4 above it.
    assert_eq!(
        state
            .displays
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [1, 2, 4, 5]
    );

    desk.at(Duration::from_secs(1));
    // Display 1, shown, stays where it was, so the list is all that changes.
    let many = (1..=17).map(|number| PlatformDisplay {
        is_main: number == 1,
        ..display(number, i32::from(number - 1) * 1920)
    });
    desk.stand.list(many.collect());
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    assert_eq!((state.displays.len(), state.has_more_displays), (16, true));
}

/// Section 5, "Windows", with the desktop not shared (a lock screen or the secure desktop,
/// `docs/direct.md` §21.3): the display shown is unplugged while capture cannot run, and the
/// host makes no switch it could not show and does not end the session; once capture runs
/// again the newest list is taken and the session falls back to the main display.
#[test]
fn a_display_removed_while_the_desktop_cannot_be_captured_is_followed_once_it_can() {
    let mut desk = Desk::started(three());
    desk.at(300 * MS);
    desk.select(2, 1);
    desk.turn().unwrap();
    desk.stand.first_sample();
    desk.turn().unwrap();
    desk.sent().unwrap();
    desk.machine.ready(Ready { picture_gen: 2 });
    desk.stand.calls();

    desk.stand.can_capture.set(false);
    desk.at(Duration::from_secs(1));
    desk.stand.list(vec![main_display(1), display(3, 3840)]);
    desk.turn().unwrap();
    desk.at(Duration::from_secs(90));
    assert_eq!(desk.turn(), Ok(()), "a locked desktop ends nothing");
    assert_eq!(desk.stand.calls(), [], "no switch while capture cannot run");
    assert!(!desk.machine.is_input_held());

    desk.stand.can_capture.set(true);
    desk.at(Duration::from_secs(91));
    desk.turn().unwrap();
    assert_eq!(
        desk.stand.calls(),
        [
            Call::Close,
            Call::Layout(42),
            Call::EndLease,
            Call::Repoint(1)
        ]
    );
    desk.stand.first_sample();
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    assert_eq!(
        (state.current_display, state.reason, state.displays.len()),
        (1, PictureReason::DisplayRemoved, 2)
    );
}

/// The same for a switch that fails while capture cannot run, and for the wait of a session
/// with no display: neither moves on while the desktop is not shared. The failed switch
/// returns to the display it left once capture runs, and the 30 s count only time capture
/// could run.
#[test]
fn a_switch_and_the_wait_for_a_display_stand_still_while_the_desktop_cannot_be_captured() {
    let mut desk = Desk::started(three());
    desk.select(2, 1);
    desk.turn().unwrap();
    desk.stand.calls();
    desk.stand.can_capture.set(false);
    desk.stand.repoint.set(Repoint::Failed);
    desk.at(Duration::from_secs(10));
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls(), [], "no return while capture cannot run");
    assert!(desk.machine.is_switching());
    desk.stand.can_capture.set(true);
    desk.turn().unwrap();
    assert_eq!(desk.stand.calls().last(), Some(&Call::Repoint(1)));
    desk.stand.first_sample();
    desk.turn().unwrap();
    desk.sent().unwrap();

    desk.at(Duration::from_secs(20));
    desk.stand.list(vec![]);
    desk.turn().unwrap();
    assert_eq!(desk.sent().unwrap().current_display, 0);
    desk.at(Duration::from_secs(30));
    desk.stand.can_capture.set(false);
    desk.turn().unwrap();
    desk.at(Duration::from_secs(130));
    assert_eq!(desk.turn(), Ok(()), "a locked desktop ends nothing");
    assert_eq!(desk.machine.next_due(desk.stand.now.get()), None);
    desk.stand.can_capture.set(true);
    desk.turn().unwrap();
    desk.at(Duration::from_secs(149));
    assert_eq!(
        desk.turn(),
        Ok(()),
        "20 s without a display while capture could run"
    );
    desk.at(Duration::from_secs(150));
    assert_eq!(desk.turn(), Err(NO_DISPLAY));
}

/// A still names displays as the viewer was told of them (the native-screenshot design, "The
/// host"): by the ids of the newest DISPLAY_STATE, the selectable ones only, and an id the viewer
/// was not told of, or no longer, names none.
#[test]
fn a_still_resolves_the_ids_the_viewer_was_told_of_and_no_other() {
    let mut desk = Desk {
        machine: DisplaySwitch::new(),
        stand: Stand::new(1),
    };
    let fixed = PlatformDisplay {
        is_selectable: false,
        ..display(2, 1920)
    };
    desk.stand
        .list(vec![main_display(1), fixed, display(3, 3840)]);
    desk.turn().unwrap();
    let state = desk.sent().unwrap();
    let told: Vec<_> = state
        .displays
        .iter()
        .filter(|entry| entry.is_selectable)
        .map(|entry| entry.id)
        .collect();
    let resolved = desk.machine.selectable();
    let ids: Vec<_> = resolved.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, told);
    let numbers: Vec<_> = resolved.iter().map(|(_, key)| number(key)).collect();
    assert_eq!(numbers, [1, 3]);
    assert_eq!(desk.machine.selectable_key(3).as_ref().map(number), Some(3));
    assert_eq!(desk.machine.selectable_key(2), None, "not selectable");
    assert_eq!(desk.machine.selectable_key(9), None, "never listed");

    desk.at(Duration::from_secs(1));
    desk.stand.list(vec![main_display(1), display(2, 1920)]);
    desk.turn().unwrap();
    assert_eq!(desk.machine.selectable_key(3), None, "no longer listed");

    desk.at(Duration::from_secs(2));
    let many = (1..=17).map(|number| PlatformDisplay {
        is_main: number == 1,
        ..display(number, i32::from(number - 1) * 1920)
    });
    desk.stand.list(many.collect());
    desk.turn().unwrap();
    let ids: Vec<_> = desk
        .machine
        .selectable()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        ids,
        (1..=16).collect::<Vec<_>>(),
        "only what a state carries"
    );
    assert_eq!(desk.machine.selectable_key(17), None);
}

#[test]
fn duplicate_platform_display_keys_are_deduplicated_so_state_encodes() {
    let mut desk = Desk {
        machine: DisplaySwitch::new(),
        stand: Stand::new(1),
    };
    desk.stand
        .list(vec![main_display(1), display(1, 0), display(2, 1920)]);
    desk.turn().unwrap();
    let state = desk
        .sent()
        .expect("deduplicated display list encodes cleanly");
    let ids: Vec<_> = state.displays.iter().map(|entry| entry.id).collect();
    assert_eq!(ids, [1, 2]);
    assert_eq!(desk.machine.next_due(Duration::ZERO), None);
}
