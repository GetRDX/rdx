pub mod app_window;
pub mod audio;
pub mod cursor;
pub mod displays;
pub mod input_tally;
pub mod mic;
pub mod quality;
pub mod viewer;
pub mod viewport;

use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);
pub const LEASE_LIFETIME: Duration = Duration::from_millis(1500);
pub const INACTIVITY_TIMEOUT: Duration = Duration::from_millis(1000);
pub const MAX_PACKET_BYTES: usize = 38;
const RDXI_PACKET_HEADER_LEN: usize = 30;
const RDXI_PROTOCOL_MAGIC: &[u8; 4] = b"RDXI";
const RDXI_PROTOCOL_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionEpoch(u64);

impl SessionEpoch {
    pub fn new(value: u64) -> Option<Self> {
        (value != 0).then_some(Self(value))
    }
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LeaseToken(u64);

impl LeaseToken {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PhysicalKey(u16);

impl PhysicalKey {
    pub fn new(usage: u16) -> Option<Self> {
        ((0x04..=0x73).contains(&usage) || (0xe0..=0xe7).contains(&usage)).then_some(Self(usage))
    }
    pub fn usage(self) -> u16 {
        self.0
    }
    pub fn is_modifier(self) -> bool {
        (0xe0..=0xe7).contains(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Button {
    Primary,
    Secondary,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyTransition {
    Up,
    Down,
    Repeat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Move(Point),
    Button {
        button: Button,
        edge: Edge,
        point: Point,
    },
    Key {
        key: PhysicalKey,
        transition: KeyTransition,
    },
    Wheel {
        point: Point,
        horizontal: i16,
        vertical: i16,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Message {
    Reset,
    Heartbeat,
    Release,
    Input(Action),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    Length,
    Header,
    Kind,
    Field,
}

pub struct Packet {
    epoch: SessionEpoch,
    token: LeaseToken,
    sequence: u64,
    message: Message,
}

impl Packet {
    pub fn decode(bytes: &[u8]) -> Result<Self, ParseError> {
        if !(RDXI_PACKET_HEADER_LEN..=MAX_PACKET_BYTES).contains(&bytes.len()) {
            return Err(ParseError::Length);
        }
        if &bytes[..4] != RDXI_PROTOCOL_MAGIC || bytes[4] != RDXI_PROTOCOL_VERSION {
            return Err(ParseError::Header);
        }
        let body = &bytes[RDXI_PACKET_HEADER_LEN..];
        let message_type = bytes[5];
        let expected_body_len = match message_type {
            1..=3 => 0,
            4 => 4,
            5 => 6,
            6 => 3,
            7 => 8,
            _ => return Err(ParseError::Kind),
        };
        if body.len() != expected_body_len {
            return Err(ParseError::Length);
        }
        let u16_at = |offset: usize| u16::from_be_bytes([body[offset], body[offset + 1]]);
        let point = |offset| Point {
            x: u16_at(offset),
            y: u16_at(offset + 2),
        };
        let message = match message_type {
            1 => Message::Reset,
            2 => Message::Heartbeat,
            3 => Message::Release,
            4 => Message::Input(Action::Move(point(0))),
            5 => Message::Input(Action::Button {
                button: match body[0] {
                    0 => Button::Primary,
                    1 => Button::Secondary,
                    2 => Button::Middle,
                    3 => Button::Back,
                    4 => Button::Forward,
                    _ => return Err(ParseError::Field),
                },
                edge: match body[1] {
                    0 => Edge::Up,
                    1 => Edge::Down,
                    _ => return Err(ParseError::Field),
                },
                point: point(2),
            }),
            6 => Message::Input(Action::Key {
                key: PhysicalKey::new(u16_at(0)).ok_or(ParseError::Field)?,
                transition: match body[2] {
                    0 => KeyTransition::Up,
                    1 => KeyTransition::Down,
                    2 => KeyTransition::Repeat,
                    _ => return Err(ParseError::Field),
                },
            }),
            7 => {
                let horizontal = i16::from_be_bytes([body[4], body[5]]);
                let vertical = i16::from_be_bytes([body[6], body[7]]);
                if !(-4096..=4096).contains(&horizontal) || !(-4096..=4096).contains(&vertical) {
                    return Err(ParseError::Field);
                }
                Message::Input(Action::Wheel {
                    point: point(0),
                    horizontal,
                    vertical,
                })
            }
            _ => unreachable!(),
        };
        let number =
            |offset: usize| u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let epoch = SessionEpoch::new(number(6)).ok_or(ParseError::Field)?;
        let token = number(14);
        let sequence = number(22);
        if token == 0 || sequence == 0 {
            return Err(ParseError::Field);
        }
        Ok(Self {
            epoch,
            token: LeaseToken(token),
            sequence,
            message,
        })
    }

    pub fn epoch(&self) -> SessionEpoch {
        self.epoch
    }
    pub fn token(&self) -> LeaseToken {
        self.token
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn message(&self) -> Message {
        self.message
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Grant {
    pub epoch: SessionEpoch,
    pub token: LeaseToken,
}

impl Grant {
    pub fn encode(self) -> [u8; 24] {
        let mut bytes = [0; 24];
        bytes[..6].copy_from_slice(b"RDXI\x01\x80");
        bytes[6..14].copy_from_slice(&self.epoch.0.to_be_bytes());
        bytes[14..22].copy_from_slice(&self.token.0.to_be_bytes());
        bytes[22..].copy_from_slice(&1500u16.to_be_bytes());
        bytes
    }
}

/// An accepted Controller transition in the same absolute time domain supplied
/// to `tick` and `receive`. Renewal can shorten an earlier deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Authority {
    Reset { deadline: Duration },
    Renew { deadline: Duration },
    Revoked,
}

pub trait InputSink {
    type Error;
    /// Applies input the viewer sent under a lease.
    fn emit(&mut self, action: Action) -> Result<(), Self::Error>;
    /// Applies an event the host releases when a lease ends: every held key and button.
    /// Nothing received it from the viewer, so a sink that counts input keeps it out of what
    /// it received. The default keeps a sink that draws no such distinction working.
    fn released(&mut self, action: Action) -> Result<(), Self::Error> {
        self.emit(action)
    }
    fn authority(&mut self, _authority: Authority) -> Result<(), Self::Error> {
        Ok(())
    }
    fn emit_before(&mut self, action: Action, _deadline: Duration) -> Result<(), Self::Error> {
        self.emit(action)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ControlError<E> {
    Protocol(ParseError),
    Sink(E),
    Closed,
    ClockReversed,
    Exhausted,
    HeldKeyLimit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveOutcome {
    Applied,
    Ignored,
}

enum Phase {
    AwaitingReset,
    Armed { deadline: Duration },
    Closed,
}

pub struct Controller<S: InputSink> {
    sink: S,
    epoch: SessionEpoch,
    next_token: u64,
    sequence: u64,
    phase: Phase,
    grants: VecDeque<(LeaseToken, Duration)>,
    next_grant: Duration,
    last_time: Duration,
    keys: BTreeSet<PhysicalKey>,
    buttons: BTreeSet<Button>,
    point: Point,
    cleanup_uncertain: bool,
}

impl<S: InputSink> Controller<S> {
    pub fn new(epoch: SessionEpoch, sink: S) -> Self {
        Self {
            sink,
            epoch,
            next_token: 1,
            sequence: 0,
            phase: Phase::AwaitingReset,
            grants: VecDeque::new(),
            next_grant: Duration::ZERO,
            last_time: Duration::ZERO,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            point: Point { x: 0, y: 0 },
            cleanup_uncertain: false,
        }
    }

    pub fn cleanup_uncertain(&self) -> bool {
        self.cleanup_uncertain
    }
    pub fn is_armed(&self) -> bool {
        matches!(self.phase, Phase::Armed { .. })
    }

    /// The sink, to change how it applies what this controller hands it: a host that points
    /// its capture at another display points the sink at that display's geometry too, after
    /// it revoked the lease (the display-switch design, section 5). None while a lease is
    /// armed, so the sink never changes under input the viewer holds. Nothing is emitted
    /// through it: an action that does not pass the controller is under no lease and is not
    /// released when the lease ends.
    pub fn sink_mut(&mut self) -> Option<&mut S> {
        (!self.is_armed()).then_some(&mut self.sink)
    }

    fn record_release_error(sink: &mut S, action: Action, first_error: &mut Option<S::Error>) {
        if let Err(value) = sink.released(action) {
            if first_error.is_none() {
                *first_error = Some(value);
            }
        }
    }

    fn release_held(&mut self) -> Result<(), S::Error> {
        let mut error = None;
        for key in self.keys.iter().filter(|key| !key.is_modifier()) {
            Self::record_release_error(
                &mut self.sink,
                Action::Key {
                    key: *key,
                    transition: KeyTransition::Up,
                },
                &mut error,
            );
        }
        for button in &self.buttons {
            Self::record_release_error(
                &mut self.sink,
                Action::Button {
                    button: *button,
                    edge: Edge::Up,
                    point: self.point,
                },
                &mut error,
            );
        }
        for key in self.keys.iter().filter(|key| key.is_modifier()) {
            Self::record_release_error(
                &mut self.sink,
                Action::Key {
                    key: *key,
                    transition: KeyTransition::Up,
                },
                &mut error,
            );
        }
        self.keys.clear();
        self.buttons.clear();
        if let Err(value) = self.sink.authority(Authority::Revoked) {
            if error.is_none() {
                error = Some(value);
            }
        }
        if let Some(error) = error {
            self.cleanup_uncertain = true;
            Err(error)
        } else {
            Ok(())
        }
    }

    pub fn close(&mut self) -> Result<(), ControlError<S::Error>> {
        self.phase = Phase::Closed;
        self.grants.clear();
        self.release_held().map_err(ControlError::Sink)
    }

    fn fail<T>(&mut self, error: ControlError<S::Error>) -> Result<T, ControlError<S::Error>> {
        let _ = self.close();
        Err(error)
    }

    fn revoke(&mut self, now: Duration) -> Result<(), ControlError<S::Error>> {
        self.phase = Phase::AwaitingReset;
        self.grants.clear();
        self.sequence = 0;
        self.next_grant = now;
        if let Err(error) = self.release_held() {
            return self.fail(ControlError::Sink(error));
        }
        match self.epoch.0.checked_add(1) {
            Some(epoch) => {
                self.epoch = SessionEpoch(epoch);
                Ok(())
            }
            None => self.fail(ControlError::Exhausted),
        }
    }

    /// Ends the lease from the host's side, with no Release from the viewer: the path it was
    /// granted over is gone, as when a Direct attempt ends (the standalone Direct session
    /// design, "GRANT packet"). Every held key and button is released, the outstanding grants
    /// are forgotten and a new epoch starts, so nothing stamped under the old one applies any
    /// more, whenever it arrives. The next [`Self::tick`] at or after `now` grants under the new
    /// epoch at once.
    ///
    /// A release the sink refuses closes the controller, as it does at any other revocation.
    pub fn revoke_lease(&mut self, now: Duration) -> Result<(), ControlError<S::Error>> {
        let epoch = self.epoch;
        self.observe(now)?;
        // A lease that had run out by `now` was revoked just above: one end, one new epoch.
        if self.epoch == epoch {
            self.revoke(now)?;
        }
        Ok(())
    }

    fn observe(&mut self, now: Duration) -> Result<(), ControlError<S::Error>> {
        if matches!(self.phase, Phase::Closed) {
            return Err(ControlError::Closed);
        }
        if now < self.last_time {
            return self.fail(ControlError::ClockReversed);
        }
        self.last_time = now;
        if matches!(self.phase, Phase::Armed { deadline } if now >= deadline) {
            self.revoke(now)?;
        }
        while self
            .grants
            .front()
            .is_some_and(|(_, deadline)| now >= *deadline)
        {
            self.grants.pop_front();
        }
        Ok(())
    }

    pub fn tick(&mut self, now: Duration) -> Result<Option<Grant>, ControlError<S::Error>> {
        self.observe(now)?;
        if now < self.next_grant {
            return Ok(None);
        }
        let token = LeaseToken(self.next_token);
        let Some(next_token) = self.next_token.checked_add(1) else {
            return self.fail(ControlError::Exhausted);
        };
        let Some(deadline) = now.checked_add(LEASE_LIFETIME) else {
            return self.fail(ControlError::Exhausted);
        };
        let Some(next_grant) = now.checked_add(HEARTBEAT_INTERVAL) else {
            return self.fail(ControlError::Exhausted);
        };
        self.next_token = next_token;
        self.next_grant = next_grant;
        self.grants.push_back((token, deadline));
        Ok(Some(Grant {
            epoch: self.epoch,
            token,
        }))
    }

    pub fn receive(
        &mut self,
        bytes: &[u8],
        now: Duration,
    ) -> Result<ReceiveOutcome, ControlError<S::Error>> {
        self.observe(now)?;
        let packet = match Packet::decode(bytes) {
            Ok(packet) => packet,
            Err(error) => return self.fail(ControlError::Protocol(error)),
        };
        let deadline = self
            .grants
            .iter()
            .find_map(|(token, deadline)| (*token == packet.token).then_some(*deadline));
        let Some(lease_deadline) = deadline else {
            return Ok(ReceiveOutcome::Ignored);
        };
        if packet.epoch != self.epoch || packet.sequence <= self.sequence {
            return Ok(ReceiveOutcome::Ignored);
        }
        match packet.message {
            Message::Reset if matches!(self.phase, Phase::AwaitingReset) => (),
            Message::Reset => return Ok(ReceiveOutcome::Ignored),
            Message::Release => {
                self.revoke(now)?;
                return Ok(ReceiveOutcome::Applied);
            }
            _ if !self.is_armed() => return Ok(ReceiveOutcome::Ignored),
            Message::Input(_) | Message::Heartbeat => (),
        }
        let Some(inactivity_deadline) = now.checked_add(INACTIVITY_TIMEOUT) else {
            return self.fail(ControlError::Exhausted);
        };
        let deadline = lease_deadline.min(inactivity_deadline);
        let authority_change = if matches!(packet.message, Message::Reset) {
            Authority::Reset { deadline }
        } else {
            Authority::Renew { deadline }
        };
        if let Err(error) = self.sink.authority(authority_change) {
            return self.fail(ControlError::Sink(error));
        }
        if let Message::Input(action) = packet.message {
            self.apply(action, deadline)?;
        }
        self.sequence = packet.sequence;
        self.phase = Phase::Armed { deadline };
        Ok(ReceiveOutcome::Applied)
    }

    fn apply(&mut self, action: Action, deadline: Duration) -> Result<(), ControlError<S::Error>> {
        match action {
            Action::Key {
                key,
                transition: KeyTransition::Down,
            } => {
                if self.keys.contains(&key) {
                    return Ok(());
                }
                if self.keys.len() == 64 {
                    return self.fail(ControlError::HeldKeyLimit);
                }
                self.keys.insert(key);
            }
            Action::Key {
                key,
                transition: KeyTransition::Up,
            } if !self.keys.contains(&key) => return Ok(()),
            Action::Key {
                key,
                transition: KeyTransition::Repeat,
            } if key.is_modifier() || !self.keys.contains(&key) => return Ok(()),
            Action::Button {
                button,
                edge: Edge::Down,
                point,
            } => {
                if !self.buttons.insert(button) {
                    return Ok(());
                }
                self.point = point;
            }
            Action::Button {
                button,
                edge: Edge::Up,
                ..
            } if !self.buttons.contains(&button) => return Ok(()),
            Action::Move(point) | Action::Button { point, .. } | Action::Wheel { point, .. } => {
                self.point = point
            }
            Action::Key { .. } => (),
        }
        if let Err(error) = self.sink.emit_before(action, deadline) {
            return self.fail(ControlError::Sink(error));
        }
        match action {
            Action::Key {
                key,
                transition: KeyTransition::Up,
            } => {
                self.keys.remove(&key);
            }
            Action::Button {
                button,
                edge: Edge::Up,
                ..
            } => {
                self.buttons.remove(&button);
            }
            _ => (),
        }
        Ok(())
    }
}

impl<S: InputSink> Drop for Controller<S> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests;
