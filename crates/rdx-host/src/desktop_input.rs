use rdx_input::{Action, Button, Edge, InputSink, KeyTransition};
use std::{ffi::c_void, marker::PhantomData, ptr::NonNull, rc::Rc};

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    display_id: u32,
    pixel_width: u32,
    pixel_height: u32,
    pub(crate) revision: u64,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rotation: f64,
}

impl Geometry {
    /// The display's native backing pixels, width then height.
    pub(crate) fn pixels(&self) -> (u32, u32) {
        (self.pixel_width, self.pixel_height)
    }

    /// The system's number of the display.
    pub(crate) fn display_id(&self) -> u32 {
        self.display_id
    }

    /// A geometry of display `display_id`, `pixels` wide and high at 2x, at revision
    /// `revision`, as capture would give it.
    #[cfg(all(test, feature = "public-session"))]
    pub(crate) fn of_display(display_id: u32, pixels: (u32, u32), revision: u64) -> Self {
        Self {
            display_id,
            pixel_width: pixels.0,
            pixel_height: pixels.1,
            revision,
            x: 0.0,
            y: 0.0,
            width: f64::from(pixels.0) / 2.0,
            height: f64::from(pixels.1) / 2.0,
            rotation: 0.0,
        }
    }
}

/// An input sink of a session that switches displays (the display-switch design, section 5):
/// pointed at another display's geometry once nothing is held and no lease is armed.
pub(crate) trait Rebind {
    fn rebind(&mut self, geometry: &Geometry) -> Result<(), &'static str>;
}

#[repr(C)]
#[derive(Default)]
struct NativeEvent {
    kind: u32,
    code: u32,
    flags: u32,
    modifiers: u32,
    buttons: u32,
    x: u16,
    y: u16,
    wheel_x: i32,
    wheel_y: i32,
    motion_x: i32,
    motion_y: i32,
    display_revision: u64,
}

const POSTED: u32 = 0;
const PERMISSION_MISSING: u32 = 3;
const UNSUPPORTED: u32 = 5;
const OUTSIDE_WINDOW: u32 = 7;
const DOWN: u32 = 1;
const REPEAT: u32 = 2;
const CLEANUP: u32 = 4;
#[cfg(feature = "guest-links")]
const HERE: u32 = 8;
const DELTAS: u32 = 16;
const KEY_EVENT: u32 = 1;
const MOVE_EVENT: u32 = 2;
const BUTTON_EVENT: u32 = 3;
const WHEEL_EVENT: u32 = 4;
const MOTION_EVENT: u32 = 5;
const PRIMARY_BUTTON_CODE: u32 = 0;
const SECONDARY_BUTTON_CODE: u32 = 1;
const MIDDLE_BUTTON_CODE: u32 = 2;
const BACK_BUTTON_CODE: u32 = 3;
const FORWARD_BUTTON_CODE: u32 = 4;

/// The most display points one [`Relative::Motion`] moves on each axis: the native layer
/// refuses more. Mirrors `RDX_INPUT_MOTION_LIMIT` in `desktop_input.h`.
#[cfg(feature = "guest-links")]
pub(crate) const MOTION_LIMIT: i32 = 16_384;

/// Returns whether the event was posted. A key this host cannot map is skipped so one
/// unusual key never ends the session, and so is a pointer event that a single-app window
/// drops (`RDX_INPUT_OUTSIDE_WINDOW`); every other refusal still ends input.
fn post_outcome(kind: u32, status: u32) -> Result<bool, &'static str> {
    match (kind, status) {
        (_, POSTED) => Ok(true),
        (KEY_EVENT, UNSUPPORTED) => Ok(false),
        (MOVE_EVENT | MOTION_EVENT | BUTTON_EVENT | WHEEL_EVENT, OUTSIDE_WINDOW) => Ok(false),
        _ => Err("input_post_failed"),
    }
}

/// Pointer events that land where the pointer last went, not at a point of the picture: a
/// guest's locked pointer (pointer-lock scope §2.6) and the releases that end its input.
#[cfg(feature = "guest-links")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relative {
    /// A movement of display points, each axis within ±[`MOTION_LIMIT`], as a move or a drag
    /// of the buttons held.
    Motion {
        dx: i32,
        dy: i32,
    },
    Button {
        button: Button,
        edge: Edge,
    },
    Wheel {
        horizontal: i16,
        vertical: i16,
    },
}

extern "C" {
    fn rdx_desktop_input_preflight() -> u32;
    fn rdx_desktop_input_create(geometry: *const Geometry, input: *mut *mut c_void) -> u32;
    fn rdx_desktop_input_apply(input: *mut c_void, event: *const NativeEvent) -> u32;
    fn rdx_desktop_input_release(input: *mut c_void) -> u32;
    fn rdx_desktop_input_set_geometry(input: *mut c_void, geometry: *const Geometry) -> u32;
}

pub(crate) struct DesktopInput {
    handle: NonNull<c_void>,
    revision: u64,
    modifiers: u32,
    buttons: u32,
    main_thread: PhantomData<Rc<()>>,
}

impl DesktopInput {
    pub(crate) fn new(geometry: &Geometry) -> Result<Option<Self>, &'static str> {
        match unsafe { rdx_desktop_input_preflight() } {
            POSTED => (),
            PERMISSION_MISSING => return Ok(None),
            _ => return Err("input_preflight_failed"),
        }
        let mut handle = std::ptr::null_mut();
        match unsafe { rdx_desktop_input_create(geometry, &mut handle) } {
            POSTED => (),
            PERMISSION_MISSING => return Ok(None),
            _ => return Err("input_create_failed"),
        }
        Ok(Some(Self {
            handle: NonNull::new(handle).ok_or("input_create_failed")?,
            revision: geometry.revision,
            modifiers: 0,
            buttons: 0,
            main_thread: PhantomData,
        }))
    }

    pub(crate) fn preflight() -> Result<(), &'static str> {
        match unsafe { rdx_desktop_input_preflight() } {
            POSTED => Ok(()),
            _ => Err("input_permission_lost"),
        }
    }

    fn event(&mut self, action: Action) -> NativeEvent {
        let mut event = NativeEvent {
            display_revision: self.revision,
            ..NativeEvent::default()
        };
        match action {
            Action::Key { key, transition } => {
                event.kind = KEY_EVENT;
                event.code = key.usage().into();
                event.flags = match transition {
                    KeyTransition::Down => DOWN,
                    KeyTransition::Repeat => DOWN | REPEAT,
                    KeyTransition::Up => CLEANUP,
                };
                if key.is_modifier() {
                    let bit = 1 << (key.usage() - 0xe0);
                    let is_key_release = transition == KeyTransition::Up;
                    if is_key_release {
                        self.modifiers &= !bit;
                    } else {
                        self.modifiers |= bit;
                    }
                }
            }
            Action::Move(point) => {
                event.kind = MOVE_EVENT;
                event.x = point.x;
                event.y = point.y;
                // P-M1: macOS leaves a posted event's delta fields at zero unless they are set,
                // so a game that reads deltas gets no movement. This holds for every absolute
                // move this host posts, a guest's and a Direct session's.
                event.flags = DELTAS;
            }
            Action::Button {
                button,
                edge,
                point,
            } => {
                event.kind = BUTTON_EVENT;
                (event.code, event.flags) = self.button(button, edge);
                event.x = point.x;
                event.y = point.y;
            }
            Action::Wheel {
                point,
                horizontal,
                vertical,
            } => {
                event.kind = WHEEL_EVENT;
                event.x = point.x;
                event.y = point.y;
                event.wheel_x = horizontal.into();
                event.wheel_y = vertical.into();
            }
        }
        event.modifiers = self.modifiers;
        event.buttons = self.buttons;
        event
    }

    /// A button's code and flags, with the buttons held updated: every release is a cleanup,
    /// which the native layer posts even once the display changed.
    fn button(&mut self, button: Button, edge: Edge) -> (u32, u32) {
        let code = match button {
            Button::Primary => PRIMARY_BUTTON_CODE,
            Button::Secondary => SECONDARY_BUTTON_CODE,
            Button::Middle => MIDDLE_BUTTON_CODE,
            Button::Back => BACK_BUTTON_CODE,
            Button::Forward => FORWARD_BUTTON_CODE,
        };
        let bit = 1 << code;
        if edge == Edge::Down {
            self.buttons |= bit;
            (code, DOWN)
        } else {
            self.buttons &= !bit;
            (code, CLEANUP)
        }
    }

    #[cfg(feature = "guest-links")]
    fn relative_event(&mut self, relative: Relative) -> NativeEvent {
        let mut event = NativeEvent {
            display_revision: self.revision,
            ..NativeEvent::default()
        };
        match relative {
            Relative::Motion { dx, dy } => {
                event.kind = MOTION_EVENT;
                event.motion_x = dx;
                event.motion_y = dy;
            }
            Relative::Button { button, edge } => {
                event.kind = BUTTON_EVENT;
                let (code, flags) = self.button(button, edge);
                (event.code, event.flags) = (code, flags | HERE);
            }
            Relative::Wheel {
                horizontal,
                vertical,
            } => {
                event.kind = WHEEL_EVENT;
                event.flags = HERE;
                event.wheel_x = horizontal.into();
                event.wheel_y = vertical.into();
            }
        }
        event.modifiers = self.modifiers;
        event.buttons = self.buttons;
        event
    }
}

/// What the system said of one action this host posted.
pub(crate) struct Posted {
    kind: u32,
    code: u32,
    /// The status `rdx_desktop_input_apply` gave (desktop_input.h).
    pub(crate) status: u32,
}

impl Posted {
    /// Whether the event was posted, as [`post_outcome`] judges its status.
    pub(crate) fn outcome(&self) -> Result<bool, &'static str> {
        post_outcome(self.kind, self.status)
    }
}

impl DesktopInput {
    /// Posts one action and gives the system's status for it.
    pub(crate) fn post(&mut self, action: Action) -> Posted {
        let before = (self.modifiers, self.buttons);
        let event = self.event(action);
        self.apply(&event, before)
    }

    /// Posts one pointer event where the pointer last went and gives the system's status for it.
    #[cfg(feature = "guest-links")]
    pub(crate) fn post_relative(&mut self, relative: Relative) -> Posted {
        let before = (self.modifiers, self.buttons);
        let event = self.relative_event(relative);
        self.apply(&event, before)
    }

    /// Posts `event`, made from the modifiers and buttons `before` it. A modifier or button the
    /// system was not given is not held: a post that failed puts them back (the native layer
    /// refuses an event only before it gives it to the system), so a press that failed makes no
    /// later move a drag of it, a modifier whose down failed rides on no later event, and a
    /// release that failed leaves its modifier or button held. One posted, or dropped outside a
    /// single-app window, keeps the change.
    fn apply(&mut self, event: &NativeEvent, before: (u32, u32)) -> Posted {
        // SAFETY: `handle` is live until Drop and `event` outlives the call.
        let status = unsafe { rdx_desktop_input_apply(self.handle.as_ptr(), event) };
        let posted = Posted {
            kind: event.kind,
            code: event.code,
            status,
        };
        if posted.outcome().is_err() {
            (self.modifiers, self.buttons) = before;
        }
        posted
    }
}

impl InputSink for DesktopInput {
    type Error = &'static str;

    fn emit(&mut self, action: Action) -> Result<(), Self::Error> {
        let posted = self.post(action);
        if !posted.outcome()? && posted.kind == KEY_EVENT {
            eprintln!(
                "{}",
                serde_json::json!({"schema_version":1, "kind":"input_key_unsupported",
                "usage":posted.code})
            );
        }
        Ok(())
    }
}

impl Rebind for DesktopInput {
    /// Fails when the geometry is not the display's as it is now, and leaves the sink where
    /// it was.
    fn rebind(&mut self, geometry: &Geometry) -> Result<(), &'static str> {
        // SAFETY: `handle` is live until Drop and `geometry` outlives the call.
        match unsafe { rdx_desktop_input_set_geometry(self.handle.as_ptr(), geometry) } {
            POSTED => {
                self.revision = geometry.revision;
                Ok(())
            }
            _ => Err("input_rebind_failed"),
        }
    }
}

impl Drop for DesktopInput {
    fn drop(&mut self) {
        // Controller closes its held-input ledger before dropping the native source.
        unsafe { rdx_desktop_input_release(self.handle.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unmapped_key_is_ignored_without_ending_input() {
        assert_eq!(post_outcome(KEY_EVENT, UNSUPPORTED), Ok(false));
        assert_eq!(post_outcome(KEY_EVENT, POSTED), Ok(true));
    }

    /// A single-app window drops a pointer event that would land outside the window or on
    /// another application's window covering it; that ends nothing. A key is never dropped so.
    #[test]
    fn a_pointer_event_outside_the_app_window_is_skipped_without_ending_input() {
        for kind in [MOVE_EVENT, MOTION_EVENT, BUTTON_EVENT, WHEEL_EVENT] {
            assert_eq!(post_outcome(kind, OUTSIDE_WINDOW), Ok(false));
        }
        assert_eq!(
            post_outcome(KEY_EVENT, OUTSIDE_WINDOW),
            Err("input_post_failed")
        );
    }

    #[test]
    fn other_post_failures_still_end_input() {
        assert_eq!(
            post_outcome(BUTTON_EVENT, UNSUPPORTED),
            Err("input_post_failed")
        );
        assert_eq!(
            post_outcome(KEY_EVENT, PERMISSION_MISSING),
            Err("input_post_failed")
        );
        assert_eq!(post_outcome(MOVE_EVENT, 6), Err("input_post_failed"));
    }

    /// A desktop input whose events are only mapped: its handle is never called, and it is
    /// never dropped, so no native release is asked of it.
    fn mapping_only() -> std::mem::ManuallyDrop<DesktopInput> {
        std::mem::ManuallyDrop::new(DesktopInput {
            handle: NonNull::dangling(),
            revision: 3,
            modifiers: 0,
            buttons: 0,
            main_thread: PhantomData,
        })
    }

    /// A post the system refused leaves no modifier or button held that it was not given, and
    /// lets go of none it was not given the release of: later events carry the flags and
    /// buttons from before it. The native layer refuses a post off the main thread before it
    /// reads the handle, which is how this test makes one fail.
    #[test]
    fn a_post_that_failed_leaves_the_modifiers_and_buttons_as_they_were() {
        std::thread::spawn(|| {
            let mut input = mapping_only();
            (input.modifiers, input.buttons) = (0b0001, 0b001);
            let point = rdx_input::Point { x: 1, y: 1 };
            let shift = rdx_input::PhysicalKey::new(0xe1).unwrap();
            let control = rdx_input::PhysicalKey::new(0xe0).unwrap();
            for action in [
                Action::Key {
                    key: shift,
                    transition: KeyTransition::Down,
                },
                Action::Key {
                    key: control,
                    transition: KeyTransition::Up,
                },
                Action::Button {
                    button: Button::Secondary,
                    edge: Edge::Down,
                    point,
                },
                Action::Button {
                    button: Button::Primary,
                    edge: Edge::Up,
                    point,
                },
            ] {
                assert!(input.post(action).outcome().is_err(), "{action:?}");
                assert_eq!((input.modifiers, input.buttons), (0b0001, 0b001));
            }
        })
        .join()
        .unwrap();
    }

    /// What the native layer is asked: kind, code, flags, held buttons, movement, wheel and
    /// the display revision it was made for.
    type Asked = (u32, u32, u32, u32, (i32, i32), (i32, i32), u64);

    fn asked(event: &NativeEvent) -> Asked {
        (
            event.kind,
            event.code,
            event.flags,
            event.buttons,
            (event.motion_x, event.motion_y),
            (event.wheel_x, event.wheel_y),
            event.display_revision,
        )
    }

    /// P-M1: macOS leaves a posted event's delta fields at zero, so every absolute move asks
    /// for them; a button and a wheel have none to carry.
    #[test]
    fn only_an_absolute_move_asks_for_its_deltas() {
        let mut input = mapping_only();
        let point = rdx_input::Point { x: 100, y: 200 };
        let cases = [
            (Action::Move(point), (MOVE_EVENT, DELTAS)),
            (
                Action::Button {
                    button: Button::Primary,
                    edge: Edge::Down,
                    point,
                },
                (BUTTON_EVENT, DOWN),
            ),
            (
                Action::Wheel {
                    point,
                    horizontal: 0,
                    vertical: 3,
                },
                (WHEEL_EVENT, 0),
            ),
        ];
        for (action, expected) in cases {
            let event = asked(&input.event(action));
            assert_eq!((event.0, event.2), expected, "{action:?}");
        }
    }

    /// A relative button lands where the pointer last went, its release is a cleanup (posted
    /// even once the display changed, and let go in a single-app window), and the buttons it
    /// holds make the motions meanwhile drags of them; the wheel lands there too.
    #[test]
    #[cfg(feature = "guest-links")]
    fn relative_events_land_where_the_pointer_went_and_a_held_button_drags() {
        let mut input = mapping_only();
        let press = Relative::Button {
            button: Button::Secondary,
            edge: Edge::Down,
        };
        let release = Relative::Button {
            button: Button::Secondary,
            edge: Edge::Up,
        };
        let motion = Relative::Motion { dx: 5, dy: -3 };
        let steps = [
            (
                press,
                (BUTTON_EVENT, 1, DOWN | HERE, 0b010, (0, 0), (0, 0), 3),
            ),
            (motion, (MOTION_EVENT, 0, 0, 0b010, (5, -3), (0, 0), 3)),
            (
                release,
                (BUTTON_EVENT, 1, CLEANUP | HERE, 0, (0, 0), (0, 0), 3),
            ),
            (motion, (MOTION_EVENT, 0, 0, 0, (5, -3), (0, 0), 3)),
            (
                Relative::Wheel {
                    horizontal: 2,
                    vertical: -40,
                },
                (WHEEL_EVENT, 0, HERE, 0, (0, 0), (2, -40), 3),
            ),
        ];
        for (relative, expected) in steps {
            assert_eq!(
                asked(&input.relative_event(relative)),
                expected,
                "{relative:?}"
            );
        }
    }
}
