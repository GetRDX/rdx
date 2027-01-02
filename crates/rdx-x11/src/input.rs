use crate::{
    connection::{now_us, wait_fd},
    server::Observation,
    CaptureBinding,
};
use rdx_input::{Action, Authority, Button, Edge, InputSink, KeyTransition, PhysicalKey, Point};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    env,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, ExitCode, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

const WORKER: &str = "__rdx-x11-input-worker-v1";
const MAX_MESSAGE: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputError {
    Unavailable,
    Invalidated,
    Expired,
    NotReady,
    Unsupported,
    AlreadyDown,
    OutcomeUnknown,
    ReleaseUnconfirmed,
    WorkerExited,
    Protocol,
    Io,
}
impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "local X11 input is unavailable",
            Self::Invalidated => "capture or input configuration changed",
            Self::Expired => "input authority expired; create a new input owner",
            Self::NotReady => "input worker is not ready for this action",
            Self::Unsupported => "this physical input is unsupported",
            Self::AlreadyDown => "native input was already held by another source",
            Self::OutcomeUnknown => "native input outcome could not be confirmed",
            Self::ReleaseUnconfirmed => "native input release could not be confirmed",
            Self::WorkerExited => "input worker exited",
            Self::Protocol => "invalid private input message",
            Self::Io => "input worker communication failed",
        })
    }
}
impl std::error::Error for InputError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStatus {
    Confirmed,
    Owned,
    Unconfirmed,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct InputCleanup {
    pub releases: ReleaseStatus,
    pub reaped: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputCapabilities {
    pub supported_usages: Vec<u16>,
    pub host_repeat: bool,
    pub pixels_per_step: u16,
    pub max_steps_per_axis: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputPhase {
    Starting,
    AwaitingReset,
    Active,
    Closed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WireAction {
    Move {
        x: u16,
        y: u16,
    },
    Key {
        usage: u16,
        transition: u8,
    },
    Button {
        button: u8,
        down: bool,
        x: u16,
        y: u16,
    },
    Wheel {
        x: u16,
        y: u16,
        horizontal: i16,
        vertical: i16,
    },
}
impl From<Action> for WireAction {
    fn from(action: Action) -> Self {
        match action {
            Action::Move(Point { x, y }) => Self::Move { x, y },
            Action::Key { key, transition } => Self::Key {
                usage: key.usage(),
                transition: match transition {
                    KeyTransition::Up => 0,
                    KeyTransition::Down => 1,
                    KeyTransition::Repeat => 2,
                },
            },
            Action::Button {
                button,
                edge,
                point: Point { x, y },
            } => Self::Button {
                button: match button {
                    Button::Primary => 0,
                    Button::Secondary => 1,
                    Button::Middle => 2,
                    Button::Back => 3,
                    Button::Forward => 4,
                },
                down: edge == Edge::Down,
                x,
                y,
            },
            Action::Wheel {
                point: Point { x, y },
                horizontal,
                vertical,
            } => Self::Wheel {
                x,
                y,
                horizontal,
                vertical,
            },
        }
    }
}
impl WireAction {
    fn action(self) -> Result<Action, InputError> {
        Ok(match self {
            Self::Move { x, y } => Action::Move(Point { x, y }),
            Self::Key { usage, transition } => Action::Key {
                key: PhysicalKey::new(usage).ok_or(InputError::Protocol)?,
                transition: match transition {
                    0 => KeyTransition::Up,
                    1 => KeyTransition::Down,
                    2 => KeyTransition::Repeat,
                    _ => return Err(InputError::Protocol),
                },
            },
            Self::Button { button, down, x, y } => Action::Button {
                button: match button {
                    0 => Button::Primary,
                    1 => Button::Secondary,
                    2 => Button::Middle,
                    3 => Button::Back,
                    4 => Button::Forward,
                    _ => return Err(InputError::Protocol),
                },
                edge: if down { Edge::Down } else { Edge::Up },
                point: Point { x, y },
            },
            Self::Wheel {
                x,
                y,
                horizontal,
                vertical,
            } if is_wheel_within_bounds(horizontal, vertical) => Action::Wheel {
                point: Point { x, y },
                horizontal,
                vertical,
            },
            _ => return Err(InputError::Protocol),
        })
    }
}
/// The largest wheel step, in pixels on one axis, that RDXI's wheel and in-place input carry.
const MAX_WHEEL: i16 = 4096;

/// The buttons a pointer holds, of RDXI's three. Bit 0 primary, 1 secondary, 2 middle (the
/// guest wire's order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ButtonSet(u8);
impl ButtonSet {
    pub const EMPTY: Self = Self(0);
    const ALL: u8 = 0b1_1111;

    pub fn with(self, button: Button) -> Self {
        Self(self.0 | Self::bit(button))
    }
    pub fn contains(self, button: Button) -> bool {
        self.0 & Self::bit(button) != 0
    }
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
    fn bit(button: Button) -> u8 {
        match button {
            Button::Primary => 1,
            Button::Secondary => 2,
            Button::Middle => 4,
            Button::Back => 8,
            Button::Forward => 16,
        }
    }
    /// The set of these bits, or None when a bit names no button.
    fn from_bits(bits: u8) -> Option<Self> {
        (bits & !Self::ALL == 0).then_some(Self(bits))
    }
}

/// Pointer input applied where the X pointer is now: never moved to a point first.
///
/// It does not travel as RDXI, which is the wire between viewers and hosts: every RDXI button
/// and wheel carries a point and is applied there, and an absolute motion reads as a jump to a
/// reader of raw motion (a game). Movement holds nothing to let go of when a lease ends, and
/// buttons pressed this way are let go with everything else the worker holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InPlace {
    /// Relative movement in the guest's counts: an XTest relative motion, which raw-motion
    /// readers see as exactly these counts. The pointer is then kept on the shared output.
    MoveBy { dx: i16, dy: i16 },
    /// The buttons held after this: each held one not in the set comes up, then each one in
    /// the set that is not held goes down, at the current pointer.
    Buttons(ButtonSet),
    /// Wheel steps in pixels at the current pointer, each axis within ±4096 as RDXI's wheel.
    Wheel { horizontal: i16, vertical: i16 },
}
impl InPlace {
    /// Whether the action is within what the worker applies: a wheel within ±4096 on each axis.
    pub(crate) fn is_within_bounds(self) -> bool {
        match self {
            Self::Wheel {
                horizontal,
                vertical,
            } => is_wheel_within_bounds(horizontal, vertical),
            Self::MoveBy { .. } | Self::Buttons(_) => true,
        }
    }
}
fn is_wheel_within_bounds(horizontal: i16, vertical: i16) -> bool {
    (-MAX_WHEEL..=MAX_WHEEL).contains(&horizontal) && (-MAX_WHEEL..=MAX_WHEEL).contains(&vertical)
}

/// The private worker's form of [`InPlace`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireInPlace {
    MoveBy { dx: i16, dy: i16 },
    Buttons { held: u8 },
    Wheel { horizontal: i16, vertical: i16 },
}
impl From<InPlace> for WireInPlace {
    fn from(action: InPlace) -> Self {
        match action {
            InPlace::MoveBy { dx, dy } => Self::MoveBy { dx, dy },
            InPlace::Buttons(set) => Self::Buttons { held: set.0 },
            InPlace::Wheel {
                horizontal,
                vertical,
            } => Self::Wheel {
                horizontal,
                vertical,
            },
        }
    }
}
impl WireInPlace {
    fn in_place(self) -> Result<InPlace, InputError> {
        let action = match self {
            Self::MoveBy { dx, dy } => InPlace::MoveBy { dx, dy },
            Self::Buttons { held } => {
                InPlace::Buttons(ButtonSet::from_bits(held).ok_or(InputError::Protocol)?)
            }
            Self::Wheel {
                horizontal,
                vertical,
            } => InPlace::Wheel {
                horizontal,
                vertical,
            },
        };
        if !action.is_within_bounds() {
            return Err(InputError::Protocol);
        }
        Ok(action)
    }
}

fn is_release(action: Action) -> bool {
    matches!(
        action,
        Action::Key {
            transition: KeyTransition::Up,
            ..
        } | Action::Button { edge: Edge::Up, .. }
    )
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireAuthority {
    Reset { deadline_us: u64 },
    Renew { deadline_us: u64 },
    Revoked,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Start {
        observation: Observation,
        generation: u64,
    },
    Authority {
        authority: WireAuthority,
    },
    Input {
        action: WireAction,
        deadline_us: u64,
    },
    Release {
        action: WireAction,
    },
    /// In-place pointer input under the armed lease whose deadline it names, as `Input`. The
    /// worker channel joins two copies of one executable, so this adds no version to it.
    InPlace {
        action: WireInPlace,
        deadline_us: u64,
    },
    Check,
    Close,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: u64,
    operation: Operation,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    id: u64,
    result: Result<(), InputError>,
    phase: InputPhase,
    releases: ReleaseStatus,
    deadline_us: Option<u64>,
    capabilities: Option<InputCapabilities>,
}

fn transfer(
    stream: &mut UnixStream,
    bytes: &mut [u8],
    write: bool,
    deadline: u64,
    revoke: Option<i32>,
) -> Result<(), InputError> {
    let mut offset = 0;
    while offset < bytes.len() {
        if now_us().map_err(|_| InputError::Io)? >= deadline {
            return Err(InputError::OutcomeUnknown);
        }
        let result = if write {
            stream.write(&bytes[offset..])
        } else {
            stream.read(&mut bytes[offset..])
        };
        match result {
            Ok(0) => return Err(InputError::WorkerExited),
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait_fd(
                stream.as_raw_fd(),
                if write { libc::POLLOUT } else { libc::POLLIN },
                deadline,
                revoke,
            )
            .map_err(|_| InputError::OutcomeUnknown)?,
            Err(_) => return Err(InputError::Io),
        }
    }
    Ok(())
}
fn send<T: Serialize>(
    stream: &mut UnixStream,
    value: &T,
    deadline: u64,
    revoke: Option<i32>,
) -> Result<(), InputError> {
    let bytes = serde_json::to_vec(value).map_err(|_| InputError::Protocol)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(InputError::Protocol);
    }
    let mut framed = (bytes.len() as u32).to_be_bytes().to_vec();
    framed.extend(bytes);
    transfer(stream, &mut framed, true, deadline, revoke)
}
fn receive<T: for<'a> Deserialize<'a>>(
    stream: &mut UnixStream,
    deadline: u64,
    revoke: Option<i32>,
) -> Result<T, InputError> {
    let mut header = [0; 4];
    transfer(stream, &mut header, false, deadline, revoke)?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > MAX_MESSAGE {
        return Err(InputError::Protocol);
    }
    let mut bytes = vec![0; length];
    transfer(stream, &mut bytes, false, deadline, revoke)?;
    serde_json::from_slice(&bytes).map_err(|_| InputError::Protocol)
}
fn deadline_after(microseconds: u64) -> Result<u64, InputError> {
    now_us()
        .map_err(|_| InputError::Io)?
        .checked_add(microseconds)
        .ok_or(InputError::Protocol)
}
fn valid_deadline(deadline: u64) -> Result<(), InputError> {
    let now = now_us().map_err(|_| InputError::Io)?;
    if deadline <= now {
        return Err(InputError::Expired);
    }
    if deadline - now > 1_000_000 {
        return Err(InputError::Protocol);
    }
    Ok(())
}

struct InputOwner {
    child: Child,
    channel: Option<UnixStream>,
    binding: CaptureBinding,
    next_id: u64,
    phase: InputPhase,
    releases: ReleaseStatus,
    deadline_us: Option<u64>,
    capabilities: Option<InputCapabilities>,
    reaped: bool,
    poisoned: bool,
    cleanup_deadline: Option<u64>,
}
/// A local X11 injector tied to a verified capture owner. This component does not
/// establish a remote session or authenticate a peer.
pub struct X11Input;
pub struct X11Sink {
    owner: Rc<RefCell<InputOwner>>,
}
/// Explicitly finish before dropping the last sink/guard. Drop synchronously reaps
/// the exact worker; Linux cannot bound reaping an uninterruptible kernel task.
/// A lease-expired worker is terminal and requires a new owner and Controller.
pub struct X11Guard {
    owner: Rc<RefCell<InputOwner>>,
}

impl X11Input {
    pub fn start(binding: CaptureBinding) -> Result<(X11Sink, X11Guard), InputError> {
        if !binding.is_live() {
            return Err(InputError::Invalidated);
        }
        crate::owner::environment().map_err(|_| InputError::Unavailable)?;
        let (mut channel, worker) = UnixStream::pair().map_err(|_| InputError::Io)?;
        channel.set_nonblocking(true).map_err(|_| InputError::Io)?;
        let output = worker.try_clone().map_err(|_| InputError::Io)?;
        let revocation = binding.revocation.try_clone().map_err(|_| InputError::Io)?;
        let mut command = Command::new(env::current_exe().map_err(|_| InputError::Io)?);
        command
            .arg(WORKER)
            .env_clear()
            .env("DISPLAY", &binding.display)
            .stdin(Stdio::from(OwnedFd::from(worker)))
            .stdout(Stdio::from(OwnedFd::from(output)))
            .stderr(Stdio::from(OwnedFd::from(revocation)));
        if let Some(authority) = &binding.authority {
            command.env("XAUTHORITY", authority);
        }
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Mark inherited descriptors CLOEXEC before lowering RLIMIT_NOFILE so the
                // `/proc/self/fd` fallback does not hit EMFILE when the parent holds >= 64 fds.
                crate::owner::mark_inherited_descriptors()?;
                crate::owner::apply_worker_rlimits()
            });
        }
        let child = command.spawn().map_err(|_| InputError::Io)?;
        let mut owner = InputOwner {
            child,
            channel: None,
            binding,
            next_id: 1,
            phase: InputPhase::Starting,
            releases: ReleaseStatus::Confirmed,
            deadline_us: None,
            capabilities: None,
            reaped: false,
            poisoned: false,
            cleanup_deadline: None,
        };
        let result = send(
            &mut channel,
            &Request {
                id: 0,
                operation: Operation::Start {
                    observation: owner.binding.observation,
                    generation: owner.binding.generation,
                },
            },
            deadline_after(200_000)?,
            None,
        );
        owner.channel = Some(channel);
        if let Err(error) = result {
            owner.finish();
            return Err(error);
        }
        let owner = Rc::new(RefCell::new(owner));
        Ok((
            X11Sink {
                owner: Rc::clone(&owner),
            },
            X11Guard { owner },
        ))
    }
}
impl InputOwner {
    fn retire(&mut self) {
        self.channel.take();
        self.poisoned = true;
        if self.phase != InputPhase::Starting {
            self.releases = ReleaseStatus::Unconfirmed;
        }
    }
    fn cleanup_timeout(&mut self) -> Result<u64, InputError> {
        let now = now_us().map_err(|_| InputError::Io)?;
        let deadline = *self.cleanup_deadline.get_or_insert(now + 1_200_000);
        deadline
            .checked_sub(now)
            .filter(|remaining| *remaining > 0)
            .ok_or(InputError::ReleaseUnconfirmed)
    }
    fn accept(&mut self, reply: &Reply) {
        self.phase = reply.phase;
        self.deadline_us = reply.deadline_us;
        if self.releases != ReleaseStatus::Unconfirmed {
            self.releases = reply.releases;
        }
        if let Some(capabilities) = &reply.capabilities {
            self.capabilities = Some(capabilities.clone());
        }
    }
    fn request(&mut self, operation: Operation, timeout: u64) -> Result<(), InputError> {
        if self.poisoned {
            return Err(InputError::OutcomeUnknown);
        }
        if self.phase == InputPhase::Starting {
            return Err(InputError::NotReady);
        }
        if self.phase == InputPhase::Closed {
            return Err(InputError::WorkerExited);
        }
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or(InputError::Protocol)?;
        let deadline = deadline_after(timeout)?;
        let channel = self.channel.as_mut().ok_or(InputError::WorkerExited)?;
        let result = (|| {
            let mut pending = libc::pollfd {
                fd: channel.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pending, 1, 0) } > 0 && pending.revents != 0 {
                let reply: Reply = receive(channel, deadline, None)?;
                if reply.id != 0 || reply.phase != InputPhase::Closed {
                    return Err(InputError::Protocol);
                }
                return Ok(reply);
            }
            send(channel, &Request { id, operation }, deadline, None)?;
            let reply: Reply = receive(channel, deadline, None)?;
            Ok(reply)
        })();
        match result {
            Ok(reply) => {
                let valid = reply.id == id || reply.id == 0 && reply.phase == InputPhase::Closed;
                if !valid {
                    self.retire();
                    return Err(InputError::Protocol);
                }
                self.accept(&reply);
                reply.result
            }
            Err(error) => {
                self.retire();
                Err(error)
            }
        }
    }
    fn finish(&mut self) -> InputCleanup {
        if !self.reaped {
            if self.phase == InputPhase::Starting {
                self.channel.take();
                let _ = self.child.kill();
            } else if self.phase != InputPhase::Closed && self.channel.is_some() {
                if self.request(Operation::Close, 1_300_000).is_err()
                    && !(self.phase == InputPhase::Closed
                        && self.releases == ReleaseStatus::Confirmed)
                {
                    self.releases = ReleaseStatus::Unconfirmed;
                }
                self.channel.take();
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(1500) {
                if let Ok(Some(status)) = self.child.try_wait() {
                    self.reaped = true;
                    if !status.success() && self.releases == ReleaseStatus::Owned {
                        self.releases = ReleaseStatus::Unconfirmed;
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if !self.reaped {
                self.releases = ReleaseStatus::Unconfirmed;
                let _ = self.child.kill();
            }
        }
        self.phase = InputPhase::Closed;
        InputCleanup {
            releases: self.releases,
            reaped: self.reaped,
        }
    }
}
impl Drop for InputOwner {
    fn drop(&mut self) {
        self.finish();
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
impl X11Guard {
    pub fn child_id(&self) -> u32 {
        self.owner.borrow().child.id()
    }
    pub fn initialize(&mut self) -> Result<InputCapabilities, InputError> {
        let mut owner = self.owner.borrow_mut();
        if owner.phase != InputPhase::Starting {
            return owner.capabilities.clone().ok_or(InputError::NotReady);
        }
        if owner.poisoned {
            return Err(InputError::OutcomeUnknown);
        }
        let result: Result<Reply, InputError> = (|| {
            receive(
                owner.channel.as_mut().ok_or(InputError::WorkerExited)?,
                deadline_after(2_500_000)?,
                None,
            )
        })();
        let reply = match result {
            Ok(reply)
                if reply.id == 0
                    && (reply.phase == InputPhase::AwaitingReset
                        && reply.capabilities.is_some()
                        || reply.phase == InputPhase::Closed && reply.result.is_err()) =>
            {
                reply
            }
            Ok(_) => {
                owner.retire();
                owner.finish();
                return Err(InputError::Protocol);
            }
            Err(error) => {
                owner.retire();
                owner.finish();
                return Err(error);
            }
        };
        owner.accept(&reply);
        reply.result?;
        owner.capabilities.clone().ok_or(InputError::Protocol)
    }
    pub fn check(&mut self) -> Result<InputPhase, InputError> {
        let mut owner = self.owner.borrow_mut();
        if !owner.binding.is_live() {
            owner.finish();
            return Err(InputError::Invalidated);
        }
        owner.request(Operation::Check, 300_000)?;
        Ok(owner.phase)
    }
    /// Applies pointer input where the X pointer is now (see [`InPlace`]), under the lease the
    /// Controller armed through this guard's [`X11Sink`]: it carries that lease's accepted
    /// deadline, and the worker refuses it when no lease is armed or the deadline is not the
    /// one it holds. A refusal by the worker is fatal to the worker, as for an RDXI action: it
    /// lets go of everything it holds and closes. It does not renew the lease. One client uses
    /// either RDXI buttons or
    /// [`InPlace::Buttons`] on one lease, never both: the Controller lets go of the buttons it
    /// saw pressed, and the worker of every button it holds, when the lease ends.
    pub fn apply_in_place(&mut self, action: InPlace) -> Result<(), InputError> {
        let mut owner = self.owner.borrow_mut();
        if owner.poisoned || !owner.binding.is_live() {
            return Err(InputError::Invalidated);
        }
        let deadline_us = owner.deadline_us.ok_or(InputError::Expired)?;
        valid_deadline(deadline_us)?;
        owner.request(
            Operation::InPlace {
                action: action.into(),
                deadline_us,
            },
            300_000,
        )
    }
    pub fn accepted_deadline_us(&self) -> Option<u64> {
        self.owner.borrow().deadline_us
    }
    pub fn finish(&mut self) -> InputCleanup {
        self.owner.borrow_mut().finish()
    }
    pub fn status(&self) -> InputCleanup {
        let owner = self.owner.borrow();
        InputCleanup {
            releases: owner.releases,
            reaped: owner.reaped,
        }
    }
}
impl InputSink for X11Sink {
    type Error = InputError;
    fn emit(&mut self, action: Action) -> Result<(), InputError> {
        if !is_release(action) {
            return Err(InputError::Protocol);
        }
        let mut owner = self.owner.borrow_mut();
        if owner.phase == InputPhase::Closed && owner.releases == ReleaseStatus::Confirmed {
            return Ok(());
        }
        let timeout = owner.cleanup_timeout()?;
        let result = owner.request(
            Operation::Release {
                action: action.into(),
            },
            timeout,
        );
        if owner.phase == InputPhase::Closed && owner.releases == ReleaseStatus::Confirmed {
            return Ok(());
        }
        if result.is_err() {
            owner.releases = ReleaseStatus::Unconfirmed;
        }
        result
    }
    fn authority(&mut self, authority: Authority) -> Result<(), InputError> {
        let mut owner = self.owner.borrow_mut();
        if matches!(authority, Authority::Revoked) {
            if owner.phase == InputPhase::Closed && owner.releases == ReleaseStatus::Confirmed {
                return Ok(());
            }
            let timeout = owner.cleanup_timeout()?;
            let result = owner.request(
                Operation::Authority {
                    authority: WireAuthority::Revoked,
                },
                timeout,
            );
            if owner.phase == InputPhase::Closed && owner.releases == ReleaseStatus::Confirmed {
                return Ok(());
            }
            if result.is_err() {
                owner.releases = ReleaseStatus::Unconfirmed;
            }
            return result;
        }
        if owner.poisoned || !owner.binding.is_live() {
            return Err(InputError::Invalidated);
        }
        let authority = match authority {
            Authority::Reset { deadline } => WireAuthority::Reset {
                deadline_us: u64::try_from(deadline.as_micros())
                    .map_err(|_| InputError::Protocol)?,
            },
            Authority::Renew { deadline } => WireAuthority::Renew {
                deadline_us: u64::try_from(deadline.as_micros())
                    .map_err(|_| InputError::Protocol)?,
            },
            Authority::Revoked => unreachable!(),
        };
        let result = owner.request(Operation::Authority { authority }, 300_000);
        if result.is_ok() {
            owner.cleanup_deadline = None;
        }
        result
    }
    fn emit_before(&mut self, action: Action, deadline: Duration) -> Result<(), InputError> {
        let mut owner = self.owner.borrow_mut();
        if owner.poisoned || !owner.binding.is_live() {
            return Err(InputError::Invalidated);
        }
        let deadline_us = u64::try_from(deadline.as_micros()).map_err(|_| InputError::Protocol)?;
        if owner.deadline_us != Some(deadline_us) {
            return Err(InputError::Expired);
        }
        valid_deadline(deadline_us)?;
        owner.request(
            Operation::Input {
                action: action.into(),
                deadline_us,
            },
            300_000,
        )
    }
}

pub(crate) fn dispatch(args: &[std::ffi::OsString]) -> Option<ExitCode> {
    if args.first().is_none_or(|arg| arg != WORKER) {
        return None;
    }
    if args.len() != 1 {
        return Some(ExitCode::from(2));
    }
    let valid = unsafe {
        let mut input: libc::stat = std::mem::zeroed();
        let mut output: libc::stat = std::mem::zeroed();
        let mut revoke: libc::stat = std::mem::zeroed();
        libc::fstat(0, &mut input) == 0
            && libc::fstat(1, &mut output) == 0
            && libc::fstat(2, &mut revoke) == 0
            && input.st_mode & libc::S_IFMT == libc::S_IFSOCK
            && revoke.st_mode & libc::S_IFMT == libc::S_IFSOCK
            && input.st_ino == output.st_ino
            && input.st_dev == output.st_dev
            && input.st_ino != revoke.st_ino
    };
    if !valid {
        return Some(ExitCode::from(2));
    }
    unsafe {
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGALRM);
        if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) != 0 {
            return Some(ExitCode::FAILURE);
        }
        libc::alarm(3);
    }
    let mut channel = unsafe { UnixStream::from_raw_fd(0) };
    if channel.set_nonblocking(true).is_err() {
        return Some(ExitCode::FAILURE);
    }
    let result = run_worker(&mut channel);
    Some(if result {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn run_worker(channel: &mut UnixStream) -> bool {
    let startup = (|| {
        let request: Request = receive(channel, deadline_after(2_000_000)?, Some(2))?;
        let Operation::Start {
            observation,
            generation,
        } = request.operation
        else {
            return Err(InputError::Protocol);
        };
        if request.id != 0 || generation == 0 {
            return Err(InputError::Protocol);
        }
        let (display, _) = crate::owner::environment().map_err(|_| InputError::Unavailable)?;
        crate::native_input::Native::open(&display, observation, 2)
    })();
    unsafe {
        libc::alarm(0);
    }
    let mut native = match startup {
        Ok(native) => native,
        Err(error) => {
            let _ = send(
                channel,
                &Reply {
                    id: 0,
                    result: Err(error),
                    phase: InputPhase::Closed,
                    releases: ReleaseStatus::Confirmed,
                    deadline_us: None,
                    capabilities: None,
                },
                deadline_after(100_000).unwrap_or(0),
                None,
            );
            return false;
        }
    };
    if send(
        channel,
        &Reply {
            id: 0,
            result: Ok(()),
            phase: InputPhase::AwaitingReset,
            releases: ReleaseStatus::Confirmed,
            deadline_us: None,
            capabilities: Some(native.capabilities()),
        },
        deadline_after(100_000).unwrap_or(0),
        None,
    )
    .is_err()
    {
        return true;
    }
    let mut authority = None;
    let mut last_id = 0;
    let mut terminal = None;
    loop {
        let now = match now_us() {
            Ok(now) => now,
            Err(_) => {
                terminal = Some(InputError::Io);
                break;
            }
        };
        if authority.is_some_and(|deadline| now >= deadline) {
            terminal = Some(InputError::Expired);
            break;
        }
        if let Err(error) = native.check_events(authority.unwrap_or(u64::MAX).min(now + 100_000)) {
            terminal = Some(error);
            break;
        }
        match wait_fd(
            channel.as_raw_fd(),
            libc::POLLIN,
            authority.unwrap_or(u64::MAX).min(now + 10_000),
            Some(2),
        ) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => continue,
            Err(_) => {
                terminal = Some(InputError::Invalidated);
                break;
            }
            Ok(()) => {}
        }
        let request: Request = match receive(
            channel,
            authority.unwrap_or(u64::MAX).min(now + 200_000),
            Some(2),
        ) {
            Ok(request) => request,
            Err(_) => break,
        };
        if authority.is_some_and(|deadline| now_us().map_or(true, |now| now >= deadline)) {
            terminal = Some(InputError::Expired);
            break;
        }
        if request.id <= last_id {
            terminal = Some(InputError::Protocol);
            break;
        }
        last_id = request.id;
        let mut closing = false;
        let result = match request.operation {
            Operation::Start { .. } => Err(InputError::Protocol),
            Operation::Authority {
                authority: WireAuthority::Revoked,
            } => {
                authority = None;
                native.release_all(deadline_after(1_000_000).unwrap_or(0))
            }
            Operation::Authority { authority: new } => {
                let (deadline, reset) = match new {
                    WireAuthority::Reset { deadline_us } => (deadline_us, true),
                    WireAuthority::Renew { deadline_us } => (deadline_us, false),
                    WireAuthority::Revoked => unreachable!(),
                };
                if reset != authority.is_none() {
                    Err(InputError::Expired)
                } else {
                    valid_deadline(deadline)
                        .and_then(|()| {
                            let limit = deadline.min(deadline_after(100_000)?);
                            if reset {
                                native.validate(limit)
                            } else {
                                native.check_events(limit)
                            }
                        })
                        .map(|()| {
                            authority = Some(deadline);
                            native.renewed();
                        })
                }
            }
            Operation::Input {
                action,
                deadline_us,
            } => {
                if authority != Some(deadline_us) {
                    Err(InputError::Expired)
                } else {
                    valid_deadline(deadline_us)
                        .and_then(|()| action.action())
                        .and_then(|action| {
                            native.apply(action, deadline_us.min(deadline_after(200_000)?))
                        })
                }
            }
            Operation::InPlace {
                action,
                deadline_us,
            } => {
                if authority != Some(deadline_us) {
                    Err(InputError::Expired)
                } else {
                    valid_deadline(deadline_us)
                        .and_then(|()| action.in_place())
                        .and_then(|action| {
                            native.apply_in_place(action, deadline_us.min(deadline_after(200_000)?))
                        })
                }
            }
            Operation::Release { action } => action.action().and_then(|action| {
                if is_release(action) {
                    native.release(action, deadline_after(1_000_000)?)
                } else {
                    Err(InputError::Protocol)
                }
            }),
            Operation::Check => Ok(()),
            Operation::Close => {
                closing = true;
                authority = None;
                native.release_all(deadline_after(1_000_000).unwrap_or(0))
            }
        };
        let fatal = result.is_err();
        if fatal {
            let _ = native.release_all(deadline_after(1_000_000).unwrap_or(0));
        }
        let reply = Reply {
            id: request.id,
            result,
            phase: if closing || fatal {
                InputPhase::Closed
            } else if authority.is_some() {
                InputPhase::Active
            } else {
                InputPhase::AwaitingReset
            },
            releases: native.release_status(),
            deadline_us: authority,
            capabilities: None,
        };
        if send(channel, &reply, deadline_after(100_000).unwrap_or(0), None).is_err() {
            break;
        }
        if closing || fatal {
            return native.release_status() == ReleaseStatus::Confirmed;
        }
    }
    let released = native.release_all(deadline_after(1_000_000).unwrap_or(0));
    let reply = Reply {
        id: 0,
        result: Err(terminal.unwrap_or(InputError::WorkerExited)),
        phase: InputPhase::Closed,
        releases: native.release_status(),
        deadline_us: None,
        capabilities: None,
    };
    let _ = send(channel, &reply, deadline_after(100_000).unwrap_or(0), None);
    released.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_or_impossibly_future_native_authority_is_rejected() {
        let now = now_us().unwrap();
        assert_eq!(
            valid_deadline(now.saturating_sub(1)),
            Err(InputError::Expired)
        );
        assert_eq!(valid_deadline(now + 2_000_000), Err(InputError::Protocol));
        assert_eq!(valid_deadline(now + 500_000), Ok(()));
    }
    #[test]
    fn private_frame_bound_and_partial_frame_deadline_are_enforced() {
        let (mut receiver, mut sender) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        sender
            .write_all(&((MAX_MESSAGE + 1) as u32).to_be_bytes())
            .unwrap();
        assert!(matches!(
            receive::<Request>(&mut receiver, deadline_after(100_000).unwrap(), None),
            Err(InputError::Protocol)
        ));
        let (mut receiver, mut sender) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        sender.write_all(&[0, 0]).unwrap();
        let start = Instant::now();
        assert!(receive::<Request>(&mut receiver, deadline_after(20_000).unwrap(), None).is_err());
        assert!(start.elapsed() < Duration::from_millis(500));
    }
    #[test]
    fn in_place_message_refuses_unknown_buttons_and_wheels_past_rdxi_bound() {
        for held in [0b10_0000, 0x80, 0xff] {
            assert_eq!(
                WireInPlace::Buttons { held }.in_place(),
                Err(InputError::Protocol)
            );
        }
        let all = ButtonSet::EMPTY
            .with(Button::Primary)
            .with(Button::Secondary)
            .with(Button::Middle)
            .with(Button::Back)
            .with(Button::Forward);
        assert_eq!(
            WireInPlace::from(InPlace::Buttons(all)).in_place(),
            Ok(InPlace::Buttons(all))
        );
        for (horizontal, vertical) in [(4097, 0), (-4097, 0), (0, 4097), (0, -4097)] {
            assert_eq!(
                WireInPlace::Wheel {
                    horizontal,
                    vertical
                }
                .in_place(),
                Err(InputError::Protocol)
            );
        }
        for (horizontal, vertical) in [(4096, -4096), (-4096, 4096)] {
            let wheel = InPlace::Wheel {
                horizontal,
                vertical,
            };
            assert_eq!(WireInPlace::from(wheel).in_place(), Ok(wheel));
        }
    }
}
