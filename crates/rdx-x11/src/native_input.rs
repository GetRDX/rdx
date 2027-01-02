use crate::{
    connection::{self, DeadlineStream},
    input::{ButtonSet, InPlace, InputCapabilities, InputError, ReleaseStatus},
    keyboard,
    server::{self, Observation},
    Geometry,
};
use rdx_input::{Action, Button, Edge, KeyTransition, Point};
use std::{
    cell::Cell,
    collections::BTreeMap,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{ConnectionExt as _, NotifyMask},
        xinput::{self, ConnectionExt as _},
        xkb::{self, ConnectionExt as _},
        xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask, Mapping},
        xtest::ConnectionExt as _,
        Event,
    },
    rust_connection::RustConnection,
};

const KEYBOARD: u16 = 256;
const PIXELS_PER_STEP: i32 = 40;
const MAX_STEPS: i32 = 8;
const VALIDATE_INTERVAL: Duration = Duration::from_millis(500);
const CONFIRM_WAIT_US: u64 = 80_000;
const CLEANUP_CONFIRM_WAIT_US: u64 = 150_000;
const CONFIRM_POLL_SLEEP: Duration = Duration::from_millis(2);
fn group_parts() -> xkb::StatePart {
    xkb::StatePart::GROUP_STATE
        | xkb::StatePart::GROUP_BASE
        | xkb::StatePart::GROUP_LATCH
        | xkb::StatePart::GROUP_LOCK
}
fn unavailable<E>(_: E) -> InputError {
    InputError::Unavailable
}
fn unknown<E>(_: E) -> InputError {
    InputError::OutcomeUnknown
}

pub(crate) struct Native {
    connection: RustConnection<DeadlineStream>,
    screen: usize,
    observation: Observation,
    keys: BTreeMap<u16, u8>,
    pointer_map: Vec<u8>,
    pointer: u16,
    group: xkb::Group,
    held_keys: BTreeMap<u16, u8>,
    held_buttons: BTreeMap<u8, u8>,
    remainder: [i32; 2],
    cleanup_failed: bool,
    cleanup_deadline: Option<u64>,
    last_validated: Cell<Instant>,
}
impl Native {
    pub fn open(display: &str, observation: Observation, revoke: i32) -> Result<Self, InputError> {
        let deadline = connection::now_us().map_err(unavailable)? + 2_000_000;
        let (connection, screen) =
            connection::connect(display, deadline, revoke).map_err(unavailable)?;
        if connection.stream().peer().map_err(unavailable)? != observation.server
            || screen as u32 != observation.screen
        {
            return Err(InputError::Invalidated);
        }
        if connection
            .query_extension(b"XWAYLAND")
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?
            .present
        {
            return Err(InputError::Unavailable);
        }
        let randr = connection
            .randr_query_version(1, 3)
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?;
        if (randr.major_version, randr.minor_version) < (1, 3) {
            return Err(InputError::Unavailable);
        }
        if !connection
            .xkb_use_extension(1, 0)
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?
            .supported
        {
            return Err(InputError::Unavailable);
        }
        let test = connection
            .xtest_get_version(2, 2)
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?;
        if (test.major_version, test.minor_version) < (2, 2) {
            return Err(InputError::Unavailable);
        }
        let xi = connection
            .xinput_xi_query_version(2, 0)
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?;
        if xi.major_version < 2 {
            return Err(InputError::Unavailable);
        }
        let devices = connection
            .xinput_xi_query_device(xinput::Device::ALL_MASTER)
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?;
        let mut pointers = devices
            .infos
            .iter()
            .filter(|d| d.type_ == xinput::DeviceType::MASTER_POINTER && d.enabled);
        let pointer = pointers.next().ok_or(InputError::Unavailable)?.deviceid;
        if pointers.next().is_some() {
            return Err(InputError::Unavailable);
        }
        connection
            .randr_select_input(
                observation.root,
                NotifyMask::SCREEN_CHANGE
                    | NotifyMask::CRTC_CHANGE
                    | NotifyMask::OUTPUT_CHANGE
                    | NotifyMask::OUTPUT_PROPERTY,
            )
            .map_err(unavailable)?
            .check()
            .map_err(unavailable)?;
        connection
            .change_window_attributes(
                observation.root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .map_err(unavailable)?
            .check()
            .map_err(unavailable)?;
        connection
            .xkb_select_events(
                KEYBOARD,
                xkb::EventType::default(),
                xkb::EventType::NEW_KEYBOARD_NOTIFY
                    | xkb::EventType::MAP_NOTIFY
                    | xkb::EventType::NAMES_NOTIFY,
                xkb::MapPart::from(255u16),
                xkb::MapPart::from(255u16),
                &xkb::SelectEventsAux::default().state_notify(xkb::SelectEventsAuxStateNotify {
                    affect_state: group_parts(),
                    state_details: group_parts(),
                }),
            )
            .map_err(unavailable)?
            .check()
            .map_err(unavailable)?;
        let names = connection
            .xkb_get_names(
                KEYBOARD,
                xkb::NameDetail::KEY_NAMES | xkb::NameDetail::KEY_ALIASES,
            )
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?;
        let keys = keyboard::resolve(&names);
        if keys.is_empty() {
            return Err(InputError::Unsupported);
        }
        let pointer_map = connection
            .get_pointer_mapping()
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?
            .map;
        for logical in 1..=7 {
            physical_button(&pointer_map, logical)?;
        }
        let group = connection
            .xkb_get_state(KEYBOARD)
            .map_err(unavailable)?
            .reply()
            .map_err(unavailable)?
            .group;
        let native = Self {
            connection,
            screen,
            observation,
            keys,
            pointer_map,
            pointer,
            group,
            held_keys: BTreeMap::new(),
            held_buttons: BTreeMap::new(),
            remainder: [0; 2],
            cleanup_failed: false,
            cleanup_deadline: None,
            last_validated: Cell::new(Instant::now()),
        };
        native.validate(deadline)?;
        native.button_down(7)?;
        Ok(native)
    }
    pub fn capabilities(&self) -> InputCapabilities {
        InputCapabilities {
            supported_usages: self.keys.keys().copied().collect(),
            host_repeat: true,
            pixels_per_step: PIXELS_PER_STEP as u16,
            max_steps_per_axis: MAX_STEPS as u8,
        }
    }
    fn keyboard_changed(&self) -> Result<bool, InputError> {
        let names = self
            .connection
            .xkb_get_names(
                KEYBOARD,
                xkb::NameDetail::KEY_NAMES | xkb::NameDetail::KEY_ALIASES,
            )
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?;
        if keyboard::resolve(&names) != self.keys {
            return Ok(true);
        }
        self.group_changed()
    }
    fn group_changed(&self) -> Result<bool, InputError> {
        let group = self
            .connection
            .xkb_get_state(KEYBOARD)
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?
            .group;
        Ok(group != self.group)
    }
    fn pointer_map_changed(&self) -> Result<bool, InputError> {
        let map = self
            .connection
            .get_pointer_mapping()
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?
            .map;
        Ok(map != self.pointer_map)
    }
    fn poll_events(&self, deadline: u64) -> Result<(), InputError> {
        self.connection.stream().begin(deadline, false);
        let mut check_keyboard = false;
        let mut check_group = false;
        let mut check_pointer = false;
        let mut drained = false;
        for _ in 0..256 {
            match self.connection.poll_for_event().map_err(unknown)? {
                None => {
                    drained = true;
                    break;
                }
                Some(
                    Event::RandrNotify(_)
                    | Event::RandrScreenChangeNotify(_)
                    | Event::ConfigureNotify(_),
                ) => return Err(InputError::Invalidated),
                Some(
                    Event::XkbNewKeyboardNotify(_)
                    | Event::XkbMapNotify(_)
                    | Event::XkbNamesNotify(_),
                ) => check_keyboard = true,
                Some(Event::MappingNotify(event)) => match event.request {
                    Mapping::POINTER => check_pointer = true,
                    _ => check_keyboard = true,
                },
                Some(Event::XkbStateNotify(event))
                    if u16::from(event.changed & group_parts()) != 0 =>
                {
                    check_group = true;
                }
                Some(Event::Error(_)) => return Err(InputError::OutcomeUnknown),
                Some(_) => {}
            }
        }
        if !drained {
            return Err(InputError::Invalidated);
        }
        if check_pointer && self.pointer_map_changed()? {
            return Err(InputError::Invalidated);
        }
        if check_keyboard && self.keyboard_changed()? {
            return Err(InputError::Invalidated);
        }
        if !check_keyboard && check_group && self.group_changed()? {
            return Err(InputError::Invalidated);
        }
        Ok(())
    }
    pub fn check_events(&self, deadline: u64) -> Result<(), InputError> {
        if self.last_validated.get().elapsed() >= VALIDATE_INTERVAL {
            return self.validate(deadline);
        }
        self.poll_events(deadline)
    }
    pub fn validate(&self, deadline: u64) -> Result<(), InputError> {
        self.poll_events(deadline)?;
        if server::snapshot(&self.connection, self.screen, self.observation.server)
            .map_err(unknown)?
            != self.observation
            || self.pointer_map_changed()?
            || self.group_changed()?
        {
            return Err(InputError::Invalidated);
        }
        self.poll_events(deadline)?;
        self.last_validated.set(Instant::now());
        Ok(())
    }
    pub fn renewed(&mut self) {
        self.cleanup_deadline = None;
    }
    fn key_down(&self, code: u8) -> Result<bool, InputError> {
        let keys = self
            .connection
            .query_keymap()
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?
            .keys;
        Ok(keys[usize::from(code) / 8] & (1 << (code % 8)) != 0)
    }
    fn button_down(&self, logical: u8) -> Result<bool, InputError> {
        let state = self
            .connection
            .xinput_xi_query_pointer(self.observation.root, self.pointer)
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?;
        if !state.same_screen || state.root != self.observation.root {
            return Err(InputError::Invalidated);
        }
        state
            .buttons
            .get(usize::from(logical) / 32)
            .map(|word| word & (1 << (logical % 32)) != 0)
            .ok_or(InputError::Unavailable)
    }
    fn confirm_state(
        &self,
        deadline: u64,
        wait_us: u64,
        mut check: impl FnMut() -> Result<bool, InputError>,
    ) -> Result<bool, InputError> {
        if check()? {
            return Ok(true);
        }
        let limit = connection::now_us()
            .map_err(unknown)?
            .saturating_add(wait_us)
            .min(deadline);
        loop {
            let now = connection::now_us().map_err(unknown)?;
            if now >= limit {
                return Ok(false);
            }
            let remaining = limit - now;
            thread::sleep(CONFIRM_POLL_SLEEP.min(Duration::from_micros(remaining)));
            if check()? {
                return Ok(true);
            }
        }
    }
    fn fake(&self, kind: u8, code: u8, x: i16, y: i16) -> Result<(), InputError> {
        flush_mutation(
            &self.connection,
            self.connection
                .xtest_fake_input(kind, code, 0, self.observation.root, x, y, 0),
            || self.connection.stream().retire(),
        )
    }
    fn move_to(&self, point: Point) -> Result<(), InputError> {
        let geometry = self.observation.geometry;
        let x = i32::from(geometry.x)
            + (u32::from(point.x) * u32::from(geometry.width - 1) / 65535) as i32;
        let y = i32::from(geometry.y)
            + (u32::from(point.y) * u32::from(geometry.height - 1) / 65535) as i32;
        flush_motion(
            &self.connection,
            self.connection.xtest_fake_input(
                6,
                0,
                0,
                self.observation.root,
                i16::try_from(x).map_err(|_| InputError::Unsupported)?,
                i16::try_from(y).map_err(|_| InputError::Unsupported)?,
                0,
            ),
            || self.connection.stream().retire(),
        )
    }
    /// Relative motion: the XTEST device's axes are relative, so a reader of XInput 2 raw
    /// motion sees exactly these counts, also past the screen's edge.
    fn move_by(&self, dx: i16, dy: i16) -> Result<(), InputError> {
        // Movements that cancel out in the desktop's queue arrive as (0, 0): nothing to do.
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        flush_motion(
            &self.connection,
            self.connection
                .xtest_fake_input(6, 1, 0, self.observation.root, dx, dy, 0),
            || self.connection.stream().retire(),
        )?;
        self.keep_on_output()
    }
    /// Puts the pointer back on the shared output when it is off it, at the nearest point.
    /// A warp makes no raw motion, so a raw-motion reader sees only the relative movement.
    fn keep_on_output(&self) -> Result<(), InputError> {
        let geometry = self.observation.geometry;
        if geometry.x == 0
            && geometry.y == 0
            && geometry.width == geometry.root_width
            && geometry.height == geometry.root_height
        {
            return Ok(());
        }
        let state = self
            .connection
            .xinput_xi_query_pointer(self.observation.root, self.pointer)
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?;
        if !state.same_screen || state.root != self.observation.root {
            return Err(InputError::Invalidated);
        }
        // Root coordinates are FP16.16; the shift floors them to whole pixels.
        let Some((x, y)) = nearest_on_output(geometry, state.root_x >> 16, state.root_y >> 16)
        else {
            return Ok(());
        };
        flush_motion(
            &self.connection,
            self.connection.warp_pointer(
                x11rb::NONE,
                self.observation.root,
                0,
                0,
                0,
                0,
                i16::try_from(x).map_err(|_| InputError::Unsupported)?,
                i16::try_from(y).map_err(|_| InputError::Unsupported)?,
            ),
            || self.connection.stream().retire(),
        )
    }
    /// Takes the held buttons to `wanted` where the pointer is: lifts first, then presses,
    /// and before the first press the pointer is kept on the shared output.
    fn hold(&mut self, wanted: ButtonSet, deadline: u64) -> Result<(), InputError> {
        let changes = button_changes(|logical| self.held_buttons.contains_key(&logical), wanted);
        let mut kept = false;
        for (logical, edge) in changes {
            if edge == Edge::Up {
                self.lift_button(logical, deadline, CONFIRM_WAIT_US)?;
                continue;
            }
            if !kept {
                self.keep_on_output()?;
                kept = true;
            }
            self.press_button(logical, deadline)?;
        }
        Ok(())
    }
    fn scroll(&mut self, horizontal: i16, vertical: i16, deadline: u64) -> Result<(), InputError> {
        for (axis, delta) in [horizontal, vertical].into_iter().enumerate() {
            let steps = scroll_steps(&mut self.remainder[axis], delta);
            let logical = match (axis, steps > 0) {
                (0, true) => 7,
                (0, false) => 6,
                (1, true) => 5,
                _ => 4,
            };
            for _ in 0..steps.abs() {
                self.press_button(logical, deadline)?;
                self.lift_button(logical, deadline, CONFIRM_WAIT_US)?;
            }
        }
        Ok(())
    }
    fn press_button(&mut self, logical: u8, deadline: u64) -> Result<(), InputError> {
        if self.held_buttons.contains_key(&logical) {
            return Ok(());
        }
        let physical = match physical_button(&self.pointer_map, logical) {
            Ok(physical) => physical,
            Err(InputError::Unsupported) if logical >= 8 => return Ok(()),
            Err(error) => return Err(error),
        };
        if !self.confirm_state(
            deadline,
            CONFIRM_WAIT_US,
            || Ok(!self.button_down(logical)?),
        )? {
            return Ok(());
        }
        self.held_buttons.insert(logical, physical);
        self.fake(4, physical, 0, 0)?;
        if !self.confirm_state(deadline, CONFIRM_WAIT_US, || self.button_down(logical))? {
            return Err(InputError::OutcomeUnknown);
        }
        Ok(())
    }
    fn lift_button(&mut self, logical: u8, deadline: u64, wait_us: u64) -> Result<(), InputError> {
        let Some(&physical) = self.held_buttons.get(&logical) else {
            return Ok(());
        };
        self.fake(5, physical, 0, 0)?;
        let cached = self
            .pointer_map
            .get(usize::from(physical) - 1)
            .copied()
            .filter(|code| *code != 0);
        if let Some(current) = cached {
            if self.confirm_state(deadline, wait_us, || Ok(!self.button_down(current)?))? {
                self.held_buttons.remove(&logical);
                return Ok(());
            }
        }
        // Fallback when the cached pointer map no longer matches (e.g. MappingNotify raced with
        // release_all): refresh the mapping once before declaring ReleaseUnconfirmed.
        let map = self
            .connection
            .get_pointer_mapping()
            .map_err(unknown)?
            .reply()
            .map_err(unknown)?
            .map;
        let current = map
            .get(usize::from(physical) - 1)
            .copied()
            .filter(|code| *code != 0)
            .ok_or(InputError::ReleaseUnconfirmed)?;
        if !self.confirm_state(deadline, wait_us, || Ok(!self.button_down(current)?))? {
            return Err(InputError::ReleaseUnconfirmed);
        }
        self.held_buttons.remove(&logical);
        Ok(())
    }
    fn lift_key(&mut self, usage: u16, deadline: u64, wait_us: u64) -> Result<(), InputError> {
        let Some(&code) = self.held_keys.get(&usage) else {
            return Ok(());
        };
        self.fake(3, code, 0, 0)?;
        if !self.confirm_state(deadline, wait_us, || Ok(!self.key_down(code)?))? {
            return Err(InputError::ReleaseUnconfirmed);
        }
        self.held_keys.remove(&usage);
        Ok(())
    }
    pub fn apply(&mut self, action: Action, deadline: u64) -> Result<(), InputError> {
        self.poll_events(deadline)?;
        match action {
            Action::Move(point) => self.move_to(point),
            Action::Key { key, transition } => match transition {
                KeyTransition::Down => {
                    let Some(&code) = self.keys.get(&key.usage()) else {
                        return Ok(());
                    };
                    if self.held_keys.contains_key(&key.usage()) {
                        return Ok(());
                    }
                    if !self
                        .confirm_state(deadline, CONFIRM_WAIT_US, || Ok(!self.key_down(code)?))?
                    {
                        return Ok(());
                    }
                    self.held_keys.insert(key.usage(), code);
                    self.fake(2, code, 0, 0)?;
                    if !self.confirm_state(deadline, CONFIRM_WAIT_US, || self.key_down(code))? {
                        return Err(InputError::OutcomeUnknown);
                    }
                    Ok(())
                }
                KeyTransition::Repeat => Ok(()),
                KeyTransition::Up => self.lift_key(key.usage(), deadline, CONFIRM_WAIT_US),
            },
            Action::Button {
                button,
                edge,
                point,
            } => {
                self.move_to(point)?;
                let logical = logical_button(button);
                if edge == Edge::Down {
                    self.press_button(logical, deadline)
                } else {
                    self.lift_button(logical, deadline, CONFIRM_WAIT_US)
                }
            }
            Action::Wheel {
                point,
                horizontal,
                vertical,
            } => {
                self.move_to(point)?;
                self.scroll(horizontal, vertical, deadline)
            }
        }
    }
    /// Applies `action` where the pointer is, never moving it to a point first. Errors mean
    /// what they mean for [`Self::apply`].
    pub fn apply_in_place(&mut self, action: InPlace, deadline: u64) -> Result<(), InputError> {
        self.poll_events(deadline)?;
        match action {
            InPlace::MoveBy { dx, dy } => self.move_by(dx, dy),
            InPlace::Buttons(wanted) => self.hold(wanted, deadline),
            InPlace::Wheel {
                horizontal,
                vertical,
            } => {
                // Wheel steps are presses, and no press lands on an output the guest cannot see.
                self.keep_on_output()?;
                self.scroll(horizontal, vertical, deadline)
            }
        }
    }
    fn begin_cleanup(&mut self, deadline: u64) -> u64 {
        let deadline = *self.cleanup_deadline.get_or_insert(deadline);
        self.connection.stream().begin(deadline, true);
        deadline
    }
    pub fn release(&mut self, action: Action, deadline: u64) -> Result<(), InputError> {
        let deadline = self.begin_cleanup(deadline);
        let result = match action {
            Action::Key {
                key,
                transition: KeyTransition::Up,
            } => self.lift_key(key.usage(), deadline, CLEANUP_CONFIRM_WAIT_US),
            Action::Button {
                button,
                edge: Edge::Up,
                ..
            } => self.lift_button(logical_button(button), deadline, CLEANUP_CONFIRM_WAIT_US),
            _ => Err(InputError::Protocol),
        };
        if result.is_err() {
            self.cleanup_failed = true;
        }
        result
    }
    pub fn release_all(&mut self, deadline: u64) -> Result<(), InputError> {
        let deadline = self.begin_cleanup(deadline);
        let keys: Vec<_> = self.held_keys.keys().copied().collect();
        for usage in keys
            .iter()
            .copied()
            .filter(|usage| !(0xe0..=0xe7).contains(usage))
        {
            if self
                .lift_key(usage, deadline, CLEANUP_CONFIRM_WAIT_US)
                .is_err()
            {
                self.cleanup_failed = true;
            }
        }
        let buttons: Vec<_> = self.held_buttons.keys().copied().collect();
        for logical in buttons {
            if self
                .lift_button(logical, deadline, CLEANUP_CONFIRM_WAIT_US)
                .is_err()
            {
                self.cleanup_failed = true;
            }
        }
        for usage in keys
            .into_iter()
            .filter(|usage| (0xe0..=0xe7).contains(usage))
        {
            if self
                .lift_key(usage, deadline, CLEANUP_CONFIRM_WAIT_US)
                .is_err()
            {
                self.cleanup_failed = true;
            }
        }
        self.remainder = [0; 2];
        if self.release_status() == ReleaseStatus::Confirmed {
            Ok(())
        } else {
            Err(InputError::ReleaseUnconfirmed)
        }
    }
    pub fn release_status(&self) -> ReleaseStatus {
        if self.cleanup_failed {
            ReleaseStatus::Unconfirmed
        } else if self.held_keys.is_empty() && self.held_buttons.is_empty() {
            ReleaseStatus::Confirmed
        } else {
            ReleaseStatus::Owned
        }
    }
}
// x11rb queues requests in userspace. Only a completed flush permits later
// cleanup to extend the read deadline without transmitting an expired mutation.
fn flush_mutation<C: Connection>(
    connection: &C,
    request: Result<x11rb::cookie::VoidCookie<'_, C>, x11rb::errors::ConnectionError>,
    retire: impl FnOnce(),
) -> Result<(), InputError> {
    match request {
        Ok(cookie) if connection.flush().is_ok() => cookie.check().map_err(unknown),
        _ => {
            retire();
            Err(InputError::OutcomeUnknown)
        }
    }
}
// Flushes pointer motion without a synchronous GetInputFocus check round-trip. Dropping the
// VoidCookie leaves any server error as an Event::Error caught on the next poll_events().
fn flush_motion<C: Connection>(
    connection: &C,
    request: Result<x11rb::cookie::VoidCookie<'_, C>, x11rb::errors::ConnectionError>,
    retire: impl FnOnce(),
) -> Result<(), InputError> {
    match request {
        Ok(_cookie) if connection.flush().is_ok() => Ok(()),
        _ => {
            retire();
            Err(InputError::OutcomeUnknown)
        }
    }
}
fn logical_button(button: Button) -> u8 {
    match button {
        Button::Primary => 1,
        Button::Middle => 2,
        Button::Secondary => 3,
        Button::Back => 8,
        Button::Forward => 9,
    }
}
/// The changes that take the held buttons to `wanted`, in the order they are made: every lift,
/// then every press, as (logical button, edge). Only the three RDXI buttons are considered.
fn button_changes(is_held: impl Fn(u8) -> bool, wanted: ButtonSet) -> Vec<(u8, Edge)> {
    let buttons = [
        Button::Primary,
        Button::Middle,
        Button::Secondary,
        Button::Back,
        Button::Forward,
    ]
    .map(|button| (logical_button(button), wanted.contains(button)));
    let lifts = buttons
        .iter()
        .filter(|(logical, wanted)| !wanted && is_held(*logical))
        .map(|(logical, _)| (*logical, Edge::Up));
    let presses = buttons
        .iter()
        .filter(|(logical, wanted)| *wanted && !is_held(*logical))
        .map(|(logical, _)| (*logical, Edge::Down));
    lifts.chain(presses).collect()
}
/// The point of the output nearest to (x, y) in root pixels, or None when (x, y) is on it.
fn nearest_on_output(geometry: Geometry, x: i32, y: i32) -> Option<(i32, i32)> {
    let (left, top) = (i32::from(geometry.x), i32::from(geometry.y));
    let right = left + i32::from(geometry.width.max(1)) - 1;
    let bottom = top + i32::from(geometry.height.max(1)) - 1;
    let nearest = (x.clamp(left, right), y.clamp(top, bottom));
    (nearest != (x, y)).then_some(nearest)
}
fn physical_button(map: &[u8], logical: u8) -> Result<u8, InputError> {
    let mut matches = map
        .iter()
        .enumerate()
        .filter(|(_, value)| **value == logical);
    let physical = matches
        .next()
        .and_then(|(index, _)| u8::try_from(index + 1).ok())
        .ok_or(InputError::Unsupported)?;
    if matches.next().is_some() {
        return Err(InputError::Unsupported);
    }
    Ok(physical)
}
fn scroll_steps(remainder: &mut i32, delta: i16) -> i32 {
    let total = *remainder + i32::from(delta);
    *remainder = total % PIXELS_PER_STEP;
    (total / PIXELS_PER_STEP).clamp(-MAX_STEPS, MAX_STEPS)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wheel_fraction_and_cap_never_queue_whole_steps() {
        let mut r = 0;
        assert_eq!(scroll_steps(&mut r, 39), 0);
        assert_eq!(scroll_steps(&mut r, 1), 1);
        assert_eq!(scroll_steps(&mut r, -39), 0);
        assert_eq!(scroll_steps(&mut r, -1), -1);
        assert_eq!(scroll_steps(&mut r, 4096), 8);
        assert_eq!(r, 16);
        assert_eq!(scroll_steps(&mut r, 0), 0);
        assert_eq!(scroll_steps(&mut r, -4096), -8);
        assert_eq!(r, 0);
    }
    #[test]
    fn pointer_map_is_inverted_and_ambiguous_or_disabled_refused() {
        assert_eq!(physical_button(&[3, 2, 1, 4, 5, 6, 7], 1), Ok(3));
        assert_eq!(physical_button(&[0, 2, 3], 1), Err(InputError::Unsupported));
        assert_eq!(physical_button(&[1, 1], 1), Err(InputError::Unsupported));
    }
    #[test]
    fn button_set_changes_lift_before_press_and_map_right_and_middle_to_themselves() {
        let held = |logical: &'static [u8]| move |button: u8| logical.contains(&button);
        let middle = ButtonSet::EMPTY.with(Button::Middle);
        assert_eq!(
            button_changes(held(&[1, 3]), middle),
            [(1, Edge::Up), (3, Edge::Up), (2, Edge::Down)]
        );
        assert_eq!(button_changes(held(&[2]), middle), []);
        assert_eq!(button_changes(held(&[]), ButtonSet::EMPTY), []);
        assert_eq!(
            button_changes(held(&[]), ButtonSet::EMPTY.with(Button::Secondary)),
            [(3, Edge::Down)]
        );
        assert_eq!(button_changes(held(&[]), middle), [(2, Edge::Down)]);
        assert_eq!(
            button_changes(held(&[1, 2, 3]), ButtonSet::EMPTY),
            [(1, Edge::Up), (2, Edge::Up), (3, Edge::Up)]
        );
        let side = ButtonSet::EMPTY.with(Button::Back).with(Button::Forward);
        assert_eq!(
            button_changes(held(&[]), side),
            [(8, Edge::Down), (9, Edge::Down)]
        );
        assert_eq!(
            button_changes(held(&[8, 9]), ButtonSet::EMPTY.with(Button::Back)),
            [(9, Edge::Up)]
        );
    }
    #[test]
    fn pointer_off_the_output_is_brought_to_its_nearest_point() {
        let geometry = Geometry {
            output: 1,
            crtc: 1,
            x: 100,
            y: 50,
            width: 800,
            height: 600,
            rotation: 1,
            root_width: 1920,
            root_height: 1080,
        };
        let (left, top, right, bottom) = (100, 50, 899, 649);
        for (x, y) in [(left, top), (right, bottom), (500, 300)] {
            assert_eq!(nearest_on_output(geometry, x, y), None);
        }
        for ((x, y), nearest) in [
            ((left - 1, 300), (left, 300)),
            ((right + 1, 300), (right, 300)),
            ((500, top - 1), (500, top)),
            ((500, bottom + 1), (500, bottom)),
            ((0, 0), (left, top)),
            ((1919, 0), (right, top)),
            ((0, 1079), (left, bottom)),
            ((1919, 1079), (right, bottom)),
        ] {
            assert_eq!(nearest_on_output(geometry, x, y), Some(nearest));
        }
    }
}

#[cfg(test)]
mod mutation_boundary_tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        io,
    };
    use x11rb::{
        rust_connection::{PollMode, Stream},
        utils::RawFdContainer,
    };

    struct FaultStream {
        polls: Cell<usize>,
        fail_poll: usize,
        limit: usize,
        bytes: RefCell<Vec<u8>>,
        retired: Cell<bool>,
    }
    impl Stream for FaultStream {
        fn poll(&self, _: PollMode) -> io::Result<()> {
            self.polls.set(self.polls.get() + 1);
            if self.retired.get() || self.polls.get() == self.fail_poll {
                Err(io::ErrorKind::TimedOut.into())
            } else {
                Ok(())
            }
        }
        fn read(&self, _: &mut [u8], _: &mut Vec<RawFdContainer>) -> io::Result<usize> {
            Err(io::ErrorKind::TimedOut.into())
        }
        fn write(&self, bytes: &[u8], _: &mut Vec<RawFdContainer>) -> io::Result<usize> {
            let mut written = self.bytes.borrow_mut();
            if self.retired.get() || written.len() >= self.limit {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let count = bytes.len().min(self.limit - written.len());
            written.extend_from_slice(&bytes[..count]);
            Ok(count)
        }
    }
    fn connection(fail_poll: usize, limit: usize) -> RustConnection<FaultStream> {
        RustConnection::for_connected_stream(
            FaultStream {
                polls: Cell::new(0),
                fail_poll,
                limit,
                bytes: RefCell::new(Vec::new()),
                retired: Cell::new(false),
            },
            x11rb::protocol::xproto::Setup {
                resource_id_base: 0x100000,
                resource_id_mask: 0xffff,
                maximum_request_length: u16::MAX,
                ..Default::default()
            },
        )
        .unwrap()
    }
    fn mutate(connection: &RustConnection<FaultStream>) -> Result<(), InputError> {
        flush_mutation(
            connection,
            connection.warp_pointer(0u32, 1u32, 0, 0, 0, 0, 12, 34),
            || connection.stream().retired.set(true),
        )
    }
    #[test]
    fn enqueue_or_partial_flush_failure_never_sends_more_on_cleanup() {
        for (fail_poll, limit, expected_bytes) in
            [(1, usize::MAX, 0), (2, usize::MAX, 0), (usize::MAX, 3, 3)]
        {
            let connection = connection(fail_poll, limit);
            assert_eq!(mutate(&connection), Err(InputError::OutcomeUnknown));
            assert!(connection.stream().retired.get());
            assert_eq!(connection.stream().bytes.borrow().len(), expected_bytes);
            assert!(mutate(&connection).is_err());
            let _ = connection.flush();
            assert_eq!(connection.stream().bytes.borrow().len(), expected_bytes);
        }
    }
    #[test]
    fn fully_flushed_mutation_with_read_timeout_retains_cleanup_transport() {
        let connection = connection(usize::MAX, usize::MAX);
        assert_eq!(mutate(&connection), Err(InputError::OutcomeUnknown));
        assert!(!connection.stream().retired.get());
        let submitted = connection.stream().bytes.borrow().len();
        assert!(submitted >= 24);
        assert!(mutate(&connection).is_err());
        assert!(!connection.stream().retired.get());
        assert!(connection.stream().bytes.borrow().len() > submitted);
    }
}
