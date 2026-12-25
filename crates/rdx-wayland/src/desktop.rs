//! A wlroots desktop for a Linux host's sessions, with the same contract as the X11 one
//! (`rdx_x11::Desktop`): one thread owns the compositor connection, the capture and the input
//! controller; a caller sees only a bounded input queue, the newest frame while it is fresh and
//! the current grant. A link opens when a viewer connects, at an epoch above every one it
//! granted, and retiring it drops what waits, releases every held key and button and lets the
//! virtual devices go before the next one opens.
//!
//! The link's state machine follows `rdx-x11/src/desktop.rs` rule for rule; the X11 one also
//! owns worker processes, which this one does not need (the compositor is spoken to from this
//! process, and its socket bounds every wait).

use crate::client::{Client, Frame};
use crate::dmabuf::DmabufExport;
use crate::keys;
use crate::portal::{resolve_backend, BackendSelection, PortalBackend};
use crate::{DamageRect, WaylandError};
use rdx_input::{
    Action, ControlError, Controller, Edge, InputSink, KeyTransition, SessionEpoch, LEASE_LIFETIME,
    MAX_PACKET_BYTES,
};
use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_QUEUED_PACKETS: usize = 32;
const MAX_PACKET_AGE: Duration = Duration::from_millis(500);
const MAX_FRAME_AGE: Duration = Duration::from_millis(250);
const MAX_POLL_WAIT: Duration = Duration::from_millis(50);
/// How long an immediate capture may stay unanswered before the desktop fails.
const CAPTURE_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopError {
    Capture,
    Input,
    Clock,
    Protocol,
    Backlog,
    StalePacket,
    Epoch,
    Cleanup,
    NotReady,
    Thread,
}

impl std::fmt::Display for DesktopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DesktopError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopPhase {
    Waiting,
    Opening(u64),
    Ready(u64),
    Retiring(u64),
    Failed,
}

/// One picture of the desktop: packed opaque BGRA (or empty when zero-copy `dmabuf` is active),
/// with when it was asked for on `CLOCK_MONOTONIC` (the media clock) in microseconds, optional
/// PRIME DMA-BUF handle, and compositor damage metadata.
#[derive(Debug)]
pub struct DesktopFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub bgra: Vec<u8>,
    pub dmabuf: Option<DmabufExport>,
    pub damage: Vec<DamageRect>,
    pub damaged: bool,
}

/// `CLOCK_BOOTTIME`: input deadlines and packet and frame ages, suspend included.
pub fn input_time() -> Result<Duration, DesktopError> {
    clock(libc::CLOCK_BOOTTIME)
}

fn clock(id: libc::clockid_t) -> Result<Duration, DesktopError> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(id, &mut time) } != 0
        || time.tv_sec < 0
        || !(0..1_000_000_000).contains(&time.tv_nsec)
    {
        return Err(DesktopError::Clock);
    }
    Ok(Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Generation(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    Waiting,
    Opening(Generation),
    Ready(Generation),
    Retiring {
        generation: Generation,
        reopen: bool,
        fault: Option<DesktopError>,
    },
    Failed(DesktopError),
}

struct QueuedPacket {
    generation: Generation,
    received: Duration,
    bytes: Box<[u8]>,
}

impl QueuedPacket {
    fn is_fresh(&self, now: Duration) -> bool {
        now.checked_sub(self.received)
            .is_some_and(|age| age <= MAX_PACKET_AGE)
    }
}

struct State {
    link: Link,
    next_generation: u64,
    last_published_epoch: u64,
    packets: VecDeque<QueuedPacket>,
    frame: Option<(Generation, DesktopFrame, Duration)>,
    grant: Option<(Generation, [u8; 24], Duration)>,
    stopped: bool,
    /// Whether captures draw the pointer in (the viewer asks for the remote cursor, or did not
    /// settle `cursor`).
    draws_cursor: bool,
    /// Whether DMA-BUF captures skip eager CPU readback and hand the PRIME handle directly to
    /// the encoder.
    prefer_dmabuf: bool,
    /// Optional event-driven wake callback invoked (outside this lock) when a frame, grant, or
    /// failure is published.
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl State {
    fn new() -> Self {
        Self {
            link: Link::Waiting,
            next_generation: 1,
            last_published_epoch: 0,
            packets: VecDeque::new(),
            frame: None,
            grant: None,
            stopped: false,
            draws_cursor: true,
            prefer_dmabuf: false,
            notify: None,
        }
    }

    fn phase(&self) -> DesktopPhase {
        match self.link {
            Link::Waiting => DesktopPhase::Waiting,
            Link::Opening(generation) => DesktopPhase::Opening(generation.0),
            Link::Ready(generation) => DesktopPhase::Ready(generation.0),
            Link::Retiring { generation, .. } => DesktopPhase::Retiring(generation.0),
            Link::Failed(_) => DesktopPhase::Failed,
        }
    }

    fn open(&mut self) {
        match self.next_generation.checked_add(1) {
            Some(next) => {
                let generation = Generation(self.next_generation);
                self.next_generation = next;
                self.link = Link::Opening(generation);
            }
            None => self.fail(DesktopError::Epoch),
        }
    }

    fn channel_changed(&mut self, connected: bool) {
        if self.stopped {
            return;
        }
        match (self.link, connected) {
            (Link::Waiting, true) => self.open(),
            (
                Link::Retiring {
                    generation,
                    fault: None,
                    ..
                },
                true,
            ) => {
                self.link = Link::Retiring {
                    generation,
                    reopen: true,
                    fault: None,
                };
            }
            (Link::Opening(generation) | Link::Ready(generation), false) => {
                self.retire(generation, None);
            }
            (
                Link::Retiring {
                    generation, fault, ..
                },
                false,
            ) => {
                self.link = Link::Retiring {
                    generation,
                    reopen: false,
                    fault,
                };
            }
            _ => (),
        }
    }

    fn retire(&mut self, generation: Generation, fault: Option<DesktopError>) {
        if !matches!(self.link, Link::Opening(current) | Link::Ready(current) if current == generation)
        {
            return;
        }
        self.packets.clear();
        self.grant = None;
        self.frame = None;
        self.link = Link::Retiring {
            generation,
            reopen: false,
            fault,
        };
    }

    fn finish_retirement(&mut self, generation: Generation, released: bool) {
        if let Link::Retiring {
            generation: current,
            reopen,
            fault,
        } = self.link
        {
            if current != generation {
                return;
            }
            if !released {
                self.fail(DesktopError::Cleanup);
            } else if let Some(fault) = fault {
                self.fail(fault);
            } else if reopen && !self.stopped {
                self.open();
            } else {
                self.link = Link::Waiting;
            }
        }
    }

    fn fail(&mut self, fault: DesktopError) {
        self.packets.clear();
        self.grant = None;
        self.frame = None;
        self.link = Link::Failed(fault);
    }

    fn enqueue(&mut self, bytes: &[u8], now: Duration) -> Result<(), DesktopError> {
        let Link::Ready(generation) = self.link else {
            return Err(DesktopError::NotReady);
        };
        if bytes.len() > MAX_PACKET_BYTES {
            self.retire(generation, Some(DesktopError::Protocol));
            return Err(DesktopError::Protocol);
        }
        if self
            .packets
            .front()
            .is_some_and(|packet| !packet.is_fresh(now))
        {
            self.retire(generation, Some(DesktopError::StalePacket));
            return Err(DesktopError::StalePacket);
        }
        if self.packets.len() == MAX_QUEUED_PACKETS {
            self.retire(generation, Some(DesktopError::Backlog));
            return Err(DesktopError::Backlog);
        }
        self.packets.push_back(QueuedPacket {
            generation,
            received: now,
            bytes: bytes.into(),
        });
        Ok(())
    }

    fn pop(&mut self, generation: Generation, now: Duration) -> Option<QueuedPacket> {
        if !matches!(self.link, Link::Ready(current) if current == generation) {
            return None;
        }
        let packet = self.packets.pop_front()?;
        if packet.generation != generation || !packet.is_fresh(now) {
            self.retire(generation, Some(DesktopError::StalePacket));
            return None;
        }
        Some(packet)
    }

    fn publish_grant(&mut self, generation: Generation, grant: rdx_input::Grant, issued: Duration) {
        if matches!(self.link, Link::Ready(current) if current == generation) {
            self.last_published_epoch = self.last_published_epoch.max(grant.epoch.get());
            self.grant = issued
                .checked_add(LEASE_LIFETIME)
                .map(|deadline| (generation, grant.encode(), deadline));
        }
    }

    fn next_epoch(&self, initial: SessionEpoch) -> Result<SessionEpoch, DesktopError> {
        if self.last_published_epoch == 0 {
            Ok(initial)
        } else {
            self.last_published_epoch
                .checked_add(1)
                .and_then(SessionEpoch::new)
                .ok_or(DesktopError::Epoch)
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn notify(state: &Mutex<State>) {
    let cb = lock(state).notify.clone();
    if let Some(cb) = cb {
        cb();
    }
}

fn fail_and_notify(state: &Mutex<State>, error: DesktopError) {
    let cb = {
        let mut shared = lock(state);
        shared.fail(error);
        shared.notify.clone()
    };
    if let Some(cb) = cb {
        cb();
    }
}

fn create_eventfd() -> Result<OwnedFd, WaylandError> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(WaylandError::Allocation);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn wake_eventfd(fd: &OwnedFd) {
    let value = 1_u64.to_ne_bytes();
    let _ = unsafe { libc::write(fd.as_raw_fd(), value.as_ptr().cast(), value.len()) };
}

fn drain_eventfd(fd: &OwnedFd) {
    let mut buf = [0_u8; 8];
    loop {
        let read = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if read <= 0 {
            break;
        }
    }
}

#[derive(Clone)]
pub struct DesktopHandle {
    state: Arc<Mutex<State>>,
    wake: Arc<OwnedFd>,
    capture_fps: Arc<AtomicU32>,
}

impl DesktopHandle {
    pub fn channel_changed(&self, connected: bool) {
        lock(&self.state).channel_changed(connected);
        wake_eventfd(&self.wake);
    }

    pub fn enqueue(&self, bytes: &[u8]) -> Result<(), DesktopError> {
        let result = match input_time() {
            Ok(now) => lock(&self.state).enqueue(bytes, now),
            Err(error) => {
                let mut state = lock(&self.state);
                if let Link::Ready(generation) = state.link {
                    state.retire(generation, Some(error));
                }
                Err(error)
            }
        };
        wake_eventfd(&self.wake);
        result
    }

    /// How many input packets wait for the desktop to apply them.
    pub fn queued_input(&self) -> usize {
        lock(&self.state).packets.len()
    }

    /// The output's capture rate in Hz (clamped from `wl_output::Mode::refresh` to 30..=120,
    /// defaulting to 60 Hz).
    pub fn capture_fps(&self) -> u32 {
        self.capture_fps.load(Ordering::Acquire)
    }

    pub fn take_grant(&self) -> Option<[u8; 24]> {
        let mut state = lock(&self.state);
        let (generation, grant, deadline) = state.grant.take()?;
        let now = input_time().ok()?;
        (matches!(state.link, Link::Ready(current) if current == generation) && now < deadline)
            .then_some(grant)
    }

    /// The newest frame, while it is fresh.
    pub fn take_frame(&self) -> Result<Option<DesktopFrame>, DesktopError> {
        let mut state = lock(&self.state);
        let Some((generation, frame, requested)) = state.frame.take() else {
            return Ok(None);
        };
        if !matches!(state.link, Link::Ready(current) if current == generation) {
            return Ok(None);
        }
        let now = input_time()?;
        Ok(now
            .checked_sub(requested)
            .filter(|age| *age <= MAX_FRAME_AGE)
            .map(|_| frame))
    }

    /// Whether the next captures draw the pointer in.
    pub fn set_draws_cursor(&self, draws: bool) {
        lock(&self.state).draws_cursor = draws;
        wake_eventfd(&self.wake);
    }

    /// Configures whether DMA-BUF captures skip eager CPU readback for zero-copy encoders.
    pub fn set_prefer_dmabuf(&self, prefer: bool) {
        lock(&self.state).prefer_dmabuf = prefer;
        wake_eventfd(&self.wake);
    }

    /// Registers (or clears) a callback woken whenever a new frame, grant, or fault is published.
    pub fn set_notify(&self, notify: Option<Arc<dyn Fn() + Send + Sync>>) {
        lock(&self.state).notify = notify;
    }

    pub fn phase(&self) -> DesktopPhase {
        lock(&self.state).phase()
    }

    pub fn failure(&self) -> Option<DesktopError> {
        match lock(&self.state).link {
            Link::Failed(error) => Some(error),
            Link::Retiring {
                fault: Some(error), ..
            } => Some(error),
            _ => None,
        }
    }

    pub fn stop(&self) {
        {
            let mut state = lock(&self.state);
            state.channel_changed(false);
            state.stopped = true;
        }
        wake_eventfd(&self.wake);
    }
}

/// How the desktop's thread ended.
#[derive(Debug)]
pub struct DesktopReport {
    /// Every link's input closed with its held keys and buttons released.
    pub inputs_released: bool,
    pub fault: Option<DesktopError>,
}

impl DesktopReport {
    pub fn cleanup_confirmed(&self) -> bool {
        self.inputs_released
    }

    pub fn is_clean(&self) -> bool {
        self.fault.is_none() && self.cleanup_confirmed()
    }
}

pub struct Desktop {
    handle: DesktopHandle,
    thread: Option<JoinHandle<DesktopReport>>,
}

/// Active Wayland capture and input backend: wlroots protocols first, with automatic fallback to
/// XDG ScreenCast + RemoteDesktop Portal + PipeWire on GNOME and KDE.
enum Backend {
    Wlroots(Box<Client>),
    Portal(Box<PortalBackend>),
}

impl Backend {
    fn output_refresh_hz(&self) -> u32 {
        match self {
            Self::Wlroots(client) => client.output_refresh_hz(),
            Self::Portal(portal) => portal.output_refresh_hz(),
        }
    }

    fn request_frame(&mut self, with_cursor: bool) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.request_frame(with_cursor),
            Self::Portal(portal) => portal.request_frame(with_cursor),
        }
    }

    fn is_capturing(&self) -> bool {
        match self {
            Self::Wlroots(client) => client.is_capturing(),
            Self::Portal(portal) => portal.is_capturing(),
        }
    }

    fn is_waiting_for_damage(&self) -> bool {
        match self {
            Self::Wlroots(client) => client.is_waiting_for_damage(),
            Self::Portal(portal) => portal.is_waiting_for_damage(),
        }
    }

    fn cancel_frame(&mut self) {
        match self {
            Self::Wlroots(client) => client.cancel_frame(),
            Self::Portal(portal) => portal.cancel_frame(),
        }
    }

    fn reset_damage(&mut self) {
        match self {
            Self::Wlroots(client) => client.reset_damage(),
            Self::Portal(portal) => portal.reset_damage(),
        }
    }

    fn set_prefer_dmabuf(&mut self, prefer: bool) {
        match self {
            Self::Wlroots(client) => client.set_prefer_dmabuf(prefer),
            Self::Portal(portal) => portal.set_prefer_dmabuf(prefer),
        }
    }

    fn dispatch_with_wake(
        &mut self,
        limit: Duration,
        wake_fd: Option<RawFd>,
    ) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.dispatch_with_wake(limit, wake_fd),
            Self::Portal(portal) => portal.dispatch_with_wake(limit, wake_fd),
        }
    }

    fn take_frame_with_origin(&mut self) -> Result<Option<(Frame, bool)>, WaylandError> {
        match self {
            Self::Wlroots(client) => client.take_frame_with_origin(),
            Self::Portal(portal) => portal.take_frame_with_origin(),
        }
    }

    fn open_input(&mut self) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.open_input(),
            Self::Portal(portal) => portal.open_input(),
        }
    }

    fn close_input(&mut self) {
        match self {
            Self::Wlroots(client) => client.close_input(),
            Self::Portal(portal) => portal.close_input(),
        }
    }

    fn move_to(&mut self, x: u16, y: u16) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.move_to(x, y),
            Self::Portal(portal) => portal.move_to(x, y),
        }
    }

    fn button(&mut self, code: u32, down: bool) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.button(code, down),
            Self::Portal(portal) => portal.button(code, down),
        }
    }

    fn wheel(&mut self, horizontal: i16, vertical: i16) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.wheel(horizontal, vertical),
            Self::Portal(portal) => portal.wheel(horizontal, vertical),
        }
    }

    fn key(&mut self, code: u32, down: bool) -> Result<(), WaylandError> {
        match self {
            Self::Wlroots(client) => client.key(code, down),
            Self::Portal(portal) => portal.key(code, down),
        }
    }
}

impl Desktop {
    /// Connects to this account's Wayland desktop on a thread of its own: tries wlroots
    /// (`wlr-screencopy` + virtual input) first, and falls back to XDG ScreenCast + RemoteDesktop
    /// Portal + PipeWire when the compositor lacks wlroots protocols (GNOME, KDE).
    pub fn start() -> Result<Self, WaylandError> {
        let state = Arc::new(Mutex::new(State::new()));
        let wake = Arc::new(create_eventfd()?);
        let capture_fps = Arc::new(AtomicU32::new(60));
        let handle = DesktopHandle {
            state: Arc::clone(&state),
            wake: Arc::clone(&wake),
            capture_fps: Arc::clone(&capture_fps),
        };
        let (startup, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("rdx-wayland-desktop".into())
            .spawn(move || {
                let wlroots = Client::connect().and_then(|mut client| {
                    let probe = client.probe();
                    if !probe.has_screencopy {
                        return Err(WaylandError::NoScreencopy);
                    }
                    if !probe.has_virtual_pointer || !probe.has_virtual_keyboard {
                        return Err(WaylandError::NoVirtualInput);
                    }
                    client.choose_output()?;
                    Ok(client)
                });
                let backend =
                    resolve_backend(wlroots, || PortalBackend::connect(Arc::clone(&wake))).map(
                        |selected| match selected {
                            BackendSelection::Wlroots(client) => Backend::Wlroots(Box::new(client)),
                            BackendSelection::Portal(portal) => Backend::Portal(Box::new(portal)),
                        },
                    );
                match backend {
                    Ok(backend) => {
                        capture_fps.store(backend.output_refresh_hz(), Ordering::Release);
                        let _ = startup.send(Ok(()));
                        run_owner(&state, &wake, &capture_fps, backend)
                    }
                    Err(error) => {
                        let _ = startup.send(Err(error));
                        DesktopReport {
                            inputs_released: true,
                            fault: Some(DesktopError::Capture),
                        }
                    }
                }
            })
            .map_err(|_| WaylandError::Protocol)?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                handle,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(WaylandError::Protocol)
            }
        }
    }

    pub fn handle(&self) -> DesktopHandle {
        self.handle.clone()
    }

    pub fn finish(mut self) -> Result<DesktopReport, DesktopError> {
        self.handle.stop();
        self.thread
            .take()
            .ok_or(DesktopError::Thread)?
            .join()
            .map_err(|_| DesktopError::Thread)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.handle.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The controller's sink: the virtual pointer and keyboard of the backend the desktop's thread
/// owns. It keeps what it pressed so a failed release is known.
struct WaylandSink {
    client: Rc<RefCell<Backend>>,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
}

impl WaylandSink {
    fn move_to(&self, point: rdx_input::Point) -> Result<(), WaylandError> {
        self.client.borrow_mut().move_to(point.x, point.y)
    }
}

impl InputSink for WaylandSink {
    type Error = WaylandError;

    fn emit(&mut self, action: Action) -> Result<(), WaylandError> {
        match action {
            Action::Move(point) => self.move_to(point),
            Action::Button {
                button,
                edge,
                point,
            } => {
                self.move_to(point)?;
                let code = keys::button_code(button);
                let down = edge == Edge::Down;
                if down == self.buttons.contains(&code) {
                    return Ok(());
                }
                self.client.borrow_mut().button(code, down)?;
                if down {
                    self.buttons.insert(code);
                } else {
                    self.buttons.remove(&code);
                }
                Ok(())
            }
            Action::Key { key, transition } => {
                let Some(code) = keys::key_code(key) else {
                    // An unmapped key was never pressed on the compositor; ignoring it on Down,
                    // Repeat, and Up ensures release_held() cleanup never poisons cleanup_uncertain.
                    return Ok(());
                };
                let down = match transition {
                    KeyTransition::Down => true,
                    KeyTransition::Up => false,
                    // The compositor repeats a held key itself.
                    KeyTransition::Repeat => return Ok(()),
                };
                if down == self.keys.contains(&code) {
                    return Ok(());
                }
                self.client.borrow_mut().key(code, down)?;
                if down {
                    self.keys.insert(code);
                } else {
                    self.keys.remove(&code);
                }
                Ok(())
            }
            Action::Wheel {
                point,
                horizontal,
                vertical,
            } => {
                self.move_to(point)?;
                self.client.borrow_mut().wheel(horizontal, vertical)
            }
        }
    }
}

struct Active {
    controller: Controller<WaylandSink>,
}

/// Closes a link's input: the controller releases what it holds, then the devices go, which
/// the compositor takes as letting go of anything still held.
fn close_active(active: Active) -> bool {
    let Active { mut controller } = active;
    let closed = controller.close().is_ok() && !controller.cleanup_uncertain();
    let released = controller
        .sink_mut()
        .is_none_or(|sink| sink.keys.is_empty() && sink.buttons.is_empty());
    if let Some(sink) = controller.sink_mut() {
        sink.client.borrow_mut().close_input();
    }
    closed && released
}

fn random_epoch() -> Result<SessionEpoch, DesktopError> {
    let mut bytes = [0_u8; 8];
    if unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) } != bytes.len() as isize
    {
        return Err(DesktopError::Epoch);
    }
    let value = u64::from_ne_bytes(bytes) & (u64::MAX >> 1) | 1;
    SessionEpoch::new(value).ok_or(DesktopError::Epoch)
}

fn control_error(_: ControlError<WaylandError>) -> DesktopError {
    DesktopError::Input
}

/// The capture in flight, and when it was asked for on both clocks.
struct InFlight {
    requested: Duration,
    requested_us: u64,
    started: Instant,
    was_waiting_for_damage: bool,
    renegotiated: bool,
}

impl InFlight {
    fn observe_damage_wait(&mut self, waiting_for_damage: bool) {
        if waiting_for_damage {
            self.was_waiting_for_damage = true;
        } else if self.was_waiting_for_damage && !self.renegotiated {
            // Stream temporarily paused/renegotiated after previously waiting for damage:
            // grant one fresh CAPTURE_LIMIT window instead of failing immediately on idle age.
            self.was_waiting_for_damage = false;
            self.renegotiated = true;
            self.started = Instant::now();
        }
    }
}

fn run_owner(
    state: &Mutex<State>,
    wake: &OwnedFd,
    capture_fps: &AtomicU32,
    client: Backend,
) -> DesktopReport {
    let client = Rc::new(RefCell::new(client));
    let initial_epoch = random_epoch();
    if let Err(error) = initial_epoch {
        fail_and_notify(state, error);
    }
    let mut released = true;
    let mut active: Option<Active> = None;
    let mut in_flight: Option<InFlight> = None;
    let mut next_capture = Instant::now();
    let mut last_phase = DesktopPhase::Waiting;
    let mut last_draws_cursor = true;
    let mut last_prefer_dmabuf = false;
    loop {
        drain_eventfd(wake);
        let (phase, stopped, draws_cursor, prefer_dmabuf, has_packets) = {
            let state = lock(state);
            (
                state.phase(),
                state.stopped,
                state.draws_cursor,
                state.prefer_dmabuf,
                !state.packets.is_empty(),
            )
        };
        if stopped || phase == DesktopPhase::Failed {
            break;
        }
        let fps = client.borrow().output_refresh_hz();
        capture_fps.store(fps, Ordering::Release);
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps));

        if prefer_dmabuf != last_prefer_dmabuf {
            client.borrow_mut().set_prefer_dmabuf(prefer_dmabuf);
            last_prefer_dmabuf = prefer_dmabuf;
        }

        if (matches!(phase, DesktopPhase::Opening(_)) && phase != last_phase)
            || draws_cursor != last_draws_cursor
        {
            client.borrow_mut().reset_damage();
            if !client.borrow().is_capturing() {
                in_flight = None;
            }
            next_capture = Instant::now();
        }
        last_phase = phase;
        last_draws_cursor = draws_cursor;

        if phase == DesktopPhase::Waiting && in_flight.is_some() {
            client.borrow_mut().cancel_frame();
            in_flight = None;
        }

        let capturing = matches!(phase, DesktopPhase::Opening(_) | DesktopPhase::Ready(_));
        // Capture: one picture in flight at a time, at the output's refresh rate, while a link
        // wants one.
        if capturing && in_flight.is_none() && Instant::now() >= next_capture {
            let times = input_time().and_then(|boot| {
                clock(libc::CLOCK_MONOTONIC).map(|mono| (boot, mono.as_micros() as u64))
            });
            match (times, client.borrow_mut().request_frame(draws_cursor)) {
                (Ok((requested, requested_us)), Ok(())) => {
                    in_flight = Some(InFlight {
                        requested,
                        requested_us,
                        started: Instant::now(),
                        was_waiting_for_damage: false,
                        renegotiated: false,
                    });
                    next_capture = Instant::now() + interval;
                }
                (Err(error), _) => {
                    fail_and_notify(state, error);
                    continue;
                }
                (_, Err(_)) => {
                    fail_and_notify(state, DesktopError::Capture);
                    continue;
                }
            }
        }

        let waiting_for_damage = client.borrow().is_waiting_for_damage();
        if let Some(flight) = in_flight.as_mut() {
            flight.observe_damage_wait(waiting_for_damage);
        }

        let poll_limit = if matches!(phase, DesktopPhase::Retiring(_))
            || (matches!(phase, DesktopPhase::Ready(_)) && has_packets)
        {
            Duration::ZERO
        } else {
            let mut limit = MAX_POLL_WAIT;
            if capturing && in_flight.is_none() {
                limit = limit.min(next_capture.saturating_duration_since(Instant::now()));
            } else if let Some(flight) = &in_flight {
                if !waiting_for_damage {
                    limit = limit.min(CAPTURE_LIMIT.saturating_sub(flight.started.elapsed()));
                }
            }
            limit
        };

        if client
            .borrow_mut()
            .dispatch_with_wake(poll_limit, Some(wake.as_raw_fd()))
            .is_err()
        {
            fail_and_notify(state, DesktopError::Capture);
            continue;
        }
        let taken = client.borrow_mut().take_frame_with_origin();
        let frame = match taken {
            Ok(Some((frame, used_damage))) => {
                next_capture = Instant::now() + interval;
                if let Some(mut flight) = in_flight.take() {
                    if used_damage {
                        // A damage-driven copy may park while the screen is idle; timestamp it
                        // when the compositor delivers the changed picture so MAX_FRAME_AGE and
                        // latency metrics reflect actual change time.
                        match input_time().and_then(|boot| {
                            clock(libc::CLOCK_MONOTONIC).map(|mono| (boot, mono.as_micros() as u64))
                        }) {
                            Ok((requested, requested_us)) => {
                                flight.requested = requested;
                                flight.requested_us = requested_us;
                            }
                            Err(error) => {
                                fail_and_notify(state, error);
                                continue;
                            }
                        }
                    }
                    Some((frame, flight))
                } else {
                    None
                }
            }
            Ok(None) => {
                let waiting_for_damage = client.borrow().is_waiting_for_damage();
                if let Some(flight) = in_flight.as_mut() {
                    flight.observe_damage_wait(waiting_for_damage);
                }
                if !waiting_for_damage
                    && in_flight
                        .as_ref()
                        .is_some_and(|flight| flight.started.elapsed() > CAPTURE_LIMIT)
                {
                    fail_and_notify(state, DesktopError::Capture);
                    continue;
                }
                None
            }
            Err(_) => {
                fail_and_notify(state, DesktopError::Capture);
                continue;
            }
        };
        let phase = lock(state).phase();
        match phase {
            DesktopPhase::Waiting => {
                in_flight = None;
            }
            DesktopPhase::Opening(number) => {
                let generation = Generation(number);
                let Some((frame, flight)) = frame else {
                    continue;
                };
                if client.borrow_mut().open_input().is_err() {
                    fail_and_notify(state, DesktopError::Input);
                    continue;
                }
                let epoch = initial_epoch.and_then(|initial| lock(state).next_epoch(initial));
                let Ok(epoch) = epoch else {
                    client.borrow_mut().close_input();
                    fail_and_notify(state, DesktopError::Epoch);
                    continue;
                };
                let sink = WaylandSink {
                    client: Rc::clone(&client),
                    keys: BTreeSet::new(),
                    buttons: BTreeSet::new(),
                };
                let mut controller = Controller::new(epoch, sink);
                let grant = input_time().and_then(|now| {
                    controller
                        .tick(now)
                        .map_err(control_error)
                        .and_then(|grant| {
                            grant.map(|grant| (grant, now)).ok_or(DesktopError::Input)
                        })
                });
                let new_active = Active { controller };
                let (grant, issued) = match grant {
                    Ok(value) => value,
                    Err(error) => {
                        released &= close_active(new_active);
                        fail_and_notify(state, error);
                        continue;
                    }
                };
                let mut shared = lock(state);
                if matches!(shared.link, Link::Opening(current) if current == generation) {
                    shared.link = Link::Ready(generation);
                    shared.frame =
                        Some((generation, desktop_frame(frame, &flight), flight.requested));
                    shared.publish_grant(generation, grant, issued);
                    active = Some(new_active);
                    let cb = shared.notify.clone();
                    drop(shared);
                    if let Some(cb) = cb {
                        cb();
                    }
                } else {
                    drop(shared);
                    let closed = close_active(new_active);
                    released &= closed;
                    if !closed {
                        fail_and_notify(state, DesktopError::Cleanup);
                    }
                }
            }
            DesktopPhase::Ready(number) => {
                let generation = Generation(number);
                let Some(input) = active.as_mut() else {
                    fail_and_notify(state, DesktopError::Input);
                    continue;
                };
                let mut should_notify = false;
                if let Some((frame, flight)) = frame {
                    let mut shared = lock(state);
                    if matches!(shared.link, Link::Ready(current) if current == generation) {
                        shared.frame =
                            Some((generation, desktop_frame(frame, &flight), flight.requested));
                        should_notify = true;
                    }
                }
                let Ok(now) = input_time() else {
                    lock(state).retire(generation, Some(DesktopError::Clock));
                    notify(state);
                    continue;
                };
                // Every waiting packet, so input is not held back behind the capture's pace.
                // The state's lock is let go before each packet is taken in: an error takes it
                // again to retire the session.
                loop {
                    let next = lock(state).pop(generation, now);
                    let Some(packet) = next else {
                        break;
                    };
                    if let Err(error) = input.controller.receive(&packet.bytes, now) {
                        lock(state).retire(generation, Some(control_error(error)));
                        should_notify = true;
                        break;
                    }
                }
                match input.controller.tick(now) {
                    Ok(Some(grant)) => {
                        lock(state).publish_grant(generation, grant, now);
                        should_notify = true;
                    }
                    Ok(None) => (),
                    Err(error) => {
                        lock(state).retire(generation, Some(control_error(error)));
                        should_notify = true;
                    }
                }
                if should_notify {
                    notify(state);
                }
            }
            DesktopPhase::Retiring(number) => {
                let generation = Generation(number);
                let closed = active.take().is_none_or(close_active);
                released &= closed;
                lock(state).finish_retirement(generation, closed);
                notify(state);
            }
            DesktopPhase::Failed => {}
        }
    }
    if let Some(input) = active.take() {
        let closed = close_active(input);
        released &= closed;
        if !closed {
            fail_and_notify(state, DesktopError::Cleanup);
        }
    }
    let fault = match lock(state).link {
        Link::Failed(error) => Some(error),
        _ => None,
    };
    DesktopReport {
        inputs_released: released,
        fault,
    }
}

fn desktop_frame(frame: Frame, flight: &InFlight) -> DesktopFrame {
    DesktopFrame {
        width: frame.width,
        height: frame.height,
        timestamp_us: flight.requested_us,
        bgra: frame.bgra,
        dmabuf: frame.dmabuf,
        damage: frame.damage,
        damaged: frame.damaged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> State {
        let mut state = State::new();
        state.open();
        let Link::Opening(generation) = state.link else {
            panic!("not opening");
        };
        state.link = Link::Ready(generation);
        state
    }

    /// A link opens on connect, retires on disconnect dropping what waits, reopens with a
    /// higher generation when a viewer comes back during retirement, and a retirement that
    /// could not release what it held fails the desktop.
    #[test]
    fn a_link_retires_and_reopens_as_the_x11_ones_does() {
        let mut state = ready();
        let now = Duration::from_secs(10);
        state.enqueue(&[0; 8], now).unwrap();
        state.channel_changed(false);
        assert!(matches!(state.phase(), DesktopPhase::Retiring(1)));
        assert!(state.packets.is_empty());
        assert_eq!(state.enqueue(&[0; 8], now), Err(DesktopError::NotReady));
        state.channel_changed(true);
        state.finish_retirement(Generation(1), true);
        assert_eq!(state.phase(), DesktopPhase::Opening(2));
        state.link = Link::Ready(Generation(2));
        state.channel_changed(false);
        state.finish_retirement(Generation(2), false);
        assert_eq!(state.phase(), DesktopPhase::Failed);
    }

    /// The queue refuses an oversized packet, a backlog and a stale head by retiring the link
    /// with that fault, and a packet that waited too long is never applied.
    #[test]
    fn input_that_is_too_large_too_much_or_too_old_retires_the_link() {
        let now = Duration::from_secs(10);
        let mut state = ready();
        assert_eq!(
            state.enqueue(&[0; MAX_PACKET_BYTES + 1], now),
            Err(DesktopError::Protocol)
        );
        let mut state = ready();
        for _ in 0..MAX_QUEUED_PACKETS {
            state.enqueue(&[0; 8], now).unwrap();
        }
        assert_eq!(state.enqueue(&[0; 8], now), Err(DesktopError::Backlog));
        let mut state = ready();
        state.enqueue(&[0; 8], now).unwrap();
        let later = now + MAX_PACKET_AGE + Duration::from_millis(1);
        assert!(state.pop(Generation(1), later).is_none());
        assert!(matches!(
            state.link,
            Link::Retiring {
                fault: Some(DesktopError::StalePacket),
                ..
            }
        ));
    }

    /// A new link's epoch is above every epoch a grant carried.
    #[test]
    fn the_next_epoch_is_above_every_published_one() {
        let mut state = State::new();
        let initial = SessionEpoch::new(5).unwrap();
        assert_eq!(state.next_epoch(initial).unwrap().get(), 5);
        state.last_published_epoch = 9;
        assert_eq!(state.next_epoch(initial).unwrap().get(), 10);
        state.last_published_epoch = u64::MAX;
        assert!(state.next_epoch(initial).is_err());
    }
}
