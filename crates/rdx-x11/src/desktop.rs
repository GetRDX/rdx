use crate::{
    input_time, BgraFrame, CaptureEvent, CaptureOptions, CaptureOutcome, InPlace, InputError,
    X11Capture, X11Guard, X11Input, X11Sink,
};
use rdx_input::{ControlError, Controller, SessionEpoch, LEASE_LIFETIME, MAX_PACKET_BYTES};
use std::{
    collections::VecDeque,
    fmt,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_QUEUED_PACKETS: usize = 32;
const MAX_PACKET_AGE: Duration = Duration::from_millis(500);
const MAX_FRAME_AGE: Duration = Duration::from_micros(250_000);
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const MAX_POLL_WAIT: Duration = Duration::from_millis(50);
const INPUT_RESTART_WINDOW: Duration = Duration::from_secs(60);
const MAX_INPUT_RESTARTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopError {
    Capture,
    Input,
    InputInvalidated,
    Clock,
    Protocol,
    Backlog,
    StalePacket,
    Epoch,
    Cleanup,
    NotReady,
    Thread,
}

impl fmt::Display for DesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DesktopError {}

fn is_recoverable_input_error(error: InputError) -> bool {
    matches!(
        error,
        InputError::Invalidated
            | InputError::Expired
            | InputError::AlreadyDown
            | InputError::OutcomeUnknown
            | InputError::ReleaseUnconfirmed
            | InputError::Unsupported
            | InputError::NotReady
            | InputError::WorkerExited
    )
}

fn control_error(error: ControlError<InputError>) -> DesktopError {
    match error {
        ControlError::Sink(InputError::Invalidated) => DesktopError::InputInvalidated,
        _ => DesktopError::Input,
    }
}

fn is_recoverable_control_error(error: &ControlError<InputError>) -> bool {
    matches!(error, ControlError::Sink(sink) if is_recoverable_input_error(*sink))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopPhase {
    Waiting,
    Opening(u64),
    Ready(u64),
    Retiring(u64),
    Failed,
}

#[derive(Debug)]
pub struct InputReport {
    pub generation: u64,
    pub worker_pid: u32,
    pub controller_closed: bool,
    pub cleanup: crate::InputCleanup,
}

impl InputReport {
    pub fn is_clean(&self) -> bool {
        self.controller_closed
            && self.cleanup.releases == crate::ReleaseStatus::Confirmed
            && self.cleanup.reaped
    }
}

#[derive(Debug)]
pub struct DesktopReport {
    pub capture_pid: u32,
    pub capture_outcome: CaptureOutcome,
    pub capture_reaped: bool,
    pub inputs: Vec<InputReport>,
    pub fault: Option<DesktopError>,
}

impl DesktopReport {
    pub fn cleanup_confirmed(&self) -> bool {
        self.capture_outcome != CaptureOutcome::CleanupUncertain
            && self.capture_reaped
            && self.inputs.iter().all(InputReport::is_clean)
    }

    pub fn is_clean(&self) -> bool {
        self.fault.is_none()
            && self.capture_outcome == CaptureOutcome::Stopped
            && self.cleanup_confirmed()
    }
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

/// One input in the queue: an RDXI packet for the Controller, or an in-place action for the
/// input worker. Both wait in one order, so a movement lands before a later button change.
struct Queued {
    generation: Generation,
    received: Duration,
    item: Item,
}

enum Item {
    Packet(Box<[u8]>),
    InPlace(InPlace),
}

impl Queued {
    fn is_fresh(&self, now: Duration) -> bool {
        now.checked_sub(self.received)
            .is_some_and(|age| age <= MAX_PACKET_AGE)
    }
}

struct State {
    link: Link,
    next_generation: u64,
    last_published_epoch: u64,
    queue: VecDeque<Queued>,
    frame: Option<(Generation, BgraFrame, Duration)>,
    grant: Option<(Generation, [u8; 24], Duration)>,
    input_restarts: VecDeque<Instant>,
    fault_detail: Option<String>,
    last_input_fault: Option<String>,
    stopped: bool,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl State {
    fn new() -> Self {
        Self {
            link: Link::Waiting,
            next_generation: 1,
            last_published_epoch: 0,
            queue: VecDeque::new(),
            frame: None,
            grant: None,
            input_restarts: VecDeque::new(),
            fault_detail: None,
            last_input_fault: None,
            stopped: false,
            notify: None,
        }
    }

    fn record_fault_detail(&mut self, detail: impl Into<String>) {
        if self.fault_detail.is_none() {
            self.fault_detail = Some(detail.into());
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
        self.queue.clear();
        self.grant = None;
        self.frame = None;
        self.link = Link::Retiring {
            generation,
            reopen: false,
            fault,
        };
    }

    fn retire_with_detail(&mut self, generation: Generation, fault: DesktopError, detail: String) {
        self.record_fault_detail(detail);
        self.retire(generation, Some(fault));
    }

    fn restart_input(&mut self, generation: Generation, now: Instant) {
        if !matches!(self.link, Link::Ready(current) if current == generation) {
            return;
        }
        self.input_restarts
            .retain(|started| now.duration_since(*started) < INPUT_RESTART_WINDOW);
        if self.input_restarts.len() == MAX_INPUT_RESTARTS {
            if let Some(last) = self.last_input_fault.clone() {
                self.record_fault_detail(format!("input restart limit exceeded (last: {last})"));
            } else {
                self.record_fault_detail("input restart limit exceeded");
            }
            self.retire(generation, Some(DesktopError::Input));
            return;
        }
        self.input_restarts.push_back(now);
        self.retire(generation, None);
        self.channel_changed(true);
    }

    fn restart_input_for(&mut self, generation: Generation, now: Instant, detail: String) {
        self.last_input_fault = Some(detail);
        self.restart_input(generation, now);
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
                self.record_fault_detail("input cleanup unconfirmed");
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
        self.queue.clear();
        self.grant = None;
        self.frame = None;
        self.link = Link::Failed(fault);
    }

    fn enqueue(&mut self, bytes: &[u8], now: Duration) -> Result<(), DesktopError> {
        self.admit(bytes.len() <= MAX_PACKET_BYTES, now)
            .and_then(|generation| self.push(generation, Item::Packet(bytes.into()), now))
    }

    fn enqueue_in_place(&mut self, action: InPlace, now: Duration) -> Result<(), DesktopError> {
        let generation = self.admit(action.is_within_bounds(), now)?;
        if let InPlace::MoveBy { dx, dy } = action {
            if self.add_movement(generation, dx, dy, now) {
                return Ok(());
            }
        }
        self.push(generation, Item::InPlace(action), now)
    }

    /// Adds a movement into a movement of this generation, still fresh, waiting at the
    /// queue's tail, when the sums stay within i16. The entry keeps its first arrival time.
    fn add_movement(&mut self, generation: Generation, dx: i16, dy: i16, now: Duration) -> bool {
        let Some(tail) = self.queue.back_mut() else {
            return false;
        };
        if tail.generation != generation || !tail.is_fresh(now) {
            return false;
        }
        let Item::InPlace(InPlace::MoveBy {
            dx: waiting_dx,
            dy: waiting_dy,
        }) = &mut tail.item
        else {
            return false;
        };
        let (Some(sum_dx), Some(sum_dy)) = (waiting_dx.checked_add(dx), waiting_dy.checked_add(dy))
        else {
            return false;
        };
        (*waiting_dx, *waiting_dy) = (sum_dx, sum_dy);
        true
    }

    /// The generation an input joins, once the link is ready, the input is valid and the
    /// oldest waiting input is still fresh. An invalid or stale input retires the link.
    fn admit(&mut self, is_valid: bool, now: Duration) -> Result<Generation, DesktopError> {
        let Link::Ready(generation) = self.link else {
            return Err(DesktopError::NotReady);
        };
        if !is_valid {
            self.retire_with_detail(
                generation,
                DesktopError::Protocol,
                "invalid input packet".into(),
            );
            return Err(DesktopError::Protocol);
        }
        if self
            .queue
            .front()
            .is_some_and(|queued| !queued.is_fresh(now))
        {
            self.restart_input_for(generation, Instant::now(), "stale input packet".into());
            return Err(DesktopError::StalePacket);
        }
        Ok(generation)
    }

    fn push(
        &mut self,
        generation: Generation,
        item: Item,
        now: Duration,
    ) -> Result<(), DesktopError> {
        if self.queue.len() == MAX_QUEUED_PACKETS {
            self.restart_input_for(generation, Instant::now(), "input queue backlog".into());
            return Err(DesktopError::Backlog);
        }
        self.queue.push_back(Queued {
            generation,
            received: now,
            item,
        });
        Ok(())
    }

    fn pop(&mut self, generation: Generation, now: Duration) -> Option<Queued> {
        if !matches!(self.link, Link::Ready(current) if current == generation) {
            return None;
        }
        let queued = self.queue.pop_front()?;
        if queued.generation != generation || !queued.is_fresh(now) {
            self.restart_input_for(generation, Instant::now(), "stale input packet".into());
            return None;
        }
        Some(queued)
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

fn fail_with_detail_and_notify(state: &Mutex<State>, error: DesktopError, detail: String) {
    let cb = {
        let mut shared = lock(state);
        shared.record_fault_detail(detail);
        shared.fail(error);
        shared.notify.clone()
    };
    if let Some(cb) = cb {
        cb();
    }
}

fn dispatch_ready<T>(
    state: &Mutex<State>,
    gate: &Mutex<()>,
    generation: Generation,
    deliver: impl FnOnce() -> T,
) -> Option<T> {
    let _dispatch = gate.lock().unwrap_or_else(|poison| poison.into_inner());
    let ready = matches!(lock(state).link, Link::Ready(current) if current == generation);
    ready.then(deliver)
}

fn create_eventfd() -> Result<OwnedFd, DesktopError> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(DesktopError::Thread);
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

fn wait_owner(capture_fd: Option<RawFd>, wake_fd: RawFd, timeout: Duration) {
    if timeout.is_zero() {
        return;
    }
    let millis = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    let mut fds = [
        libc::pollfd {
            fd: capture_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let _ = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
}

#[derive(Clone)]
pub struct DesktopHandle {
    state: Arc<Mutex<State>>,
    dispatch_gate: Arc<Mutex<()>>,
    wake: Arc<OwnedFd>,
    capture_fps: Arc<AtomicU32>,
}

impl DesktopHandle {
    pub fn channel_changed(&self, connected: bool) {
        lock(&self.state).channel_changed(connected);
        wake_eventfd(&self.wake);
        if !connected {
            drop(
                self.dispatch_gate
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()),
            );
        }
    }

    pub fn enqueue(&self, bytes: &[u8]) -> Result<(), DesktopError> {
        self.admit(|state, now| state.enqueue(bytes, now))
    }

    /// Queues pointer input that the input worker applies where the X pointer is now, never
    /// moving it to a point first (see [`InPlace`]). It waits in one order with the RDXI
    /// packets of [`Self::enqueue`], under the same bound and freshness, and is applied only
    /// while the lease the client armed with RDXI (a Reset, then packets or heartbeats within
    /// each second) is alive; without one it is dropped, as an RDXI packet is ignored. It does
    /// not renew that lease. A movement adds into a movement waiting at the queue's tail, so
    /// movement alone never fills the queue. A wheel beyond ±4096 on an axis retires the link,
    /// as an oversized RDXI packet does, so a caller keeps a wheel within it.
    pub fn enqueue_in_place(&self, action: InPlace) -> Result<(), DesktopError> {
        self.admit(|state, now| state.enqueue_in_place(action, now))
    }

    fn admit(
        &self,
        enqueue: impl FnOnce(&mut State, Duration) -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        let result = match input_time() {
            Ok(now) => enqueue(&mut lock(&self.state), now),
            Err(_) => {
                let mut state = lock(&self.state);
                if let Link::Ready(generation) = state.link {
                    state.retire(generation, Some(DesktopError::Clock));
                }
                Err(DesktopError::Clock)
            }
        };
        wake_eventfd(&self.wake);
        if matches!(
            result,
            Err(DesktopError::Protocol
                | DesktopError::Backlog
                | DesktopError::StalePacket
                | DesktopError::Clock)
        ) {
            drop(
                self.dispatch_gate
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()),
            );
        }
        result
    }

    /// How many inputs (RDXI packets and in-place actions) wait for the desktop to apply
    /// them. A caller that feeds the desktop from a queue of its own keeps this under the
    /// desktop's limit, at which the desktop fails.
    pub fn queued_input(&self) -> usize {
        lock(&self.state).queue.len()
    }

    /// The effective capture rate in Hz (from RandR mode refresh rate, falling back to 60 Hz).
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

    pub fn take_frame(&self) -> Result<Option<BgraFrame>, DesktopError> {
        self.take_frame_within(MAX_FRAME_AGE)
    }

    /// A frame whose capture finished inside `max_age`. The host video path uses
    /// [`Self::take_frame`], which keeps the short bound. A guest that sends the
    /// whole picture uses a longer bound, because a slow full-frame copy is still
    /// the screen.
    pub fn take_frame_within(&self, max_age: Duration) -> Result<Option<BgraFrame>, DesktopError> {
        let mut state = lock(&self.state);
        let Some((generation, frame, requested)) = state.frame.take() else {
            return Ok(None);
        };
        if !matches!(state.link, Link::Ready(current) if current == generation) {
            return Ok(None);
        }
        let now = input_time().map_err(|_| DesktopError::Clock)?;
        Ok(now
            .checked_sub(requested)
            .filter(|age| *age <= max_age)
            .map(|_| frame))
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

    pub fn failure_detail(&self) -> Option<String> {
        let state = lock(&self.state);
        match state.link {
            Link::Failed(error)
            | Link::Retiring {
                fault: Some(error), ..
            } => Some(
                state
                    .fault_detail
                    .clone()
                    .unwrap_or_else(|| error.to_string()),
            ),
            _ => None,
        }
    }

    pub fn take_input_fault(&self) -> Option<String> {
        lock(&self.state).last_input_fault.take()
    }

    pub fn stop(&self) {
        {
            let mut state = lock(&self.state);
            state.channel_changed(false);
            state.stopped = true;
        }
        wake_eventfd(&self.wake);
        drop(
            self.dispatch_gate
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
    }
}

pub struct Desktop {
    handle: DesktopHandle,
    thread: Option<JoinHandle<Result<DesktopReport, DesktopError>>>,
}

impl Desktop {
    pub fn start(options: CaptureOptions) -> Result<Self, DesktopError> {
        let state = Arc::new(Mutex::new(State::new()));
        let dispatch_gate = Arc::new(Mutex::new(()));
        let wake = Arc::new(create_eventfd()?);
        let capture_fps = Arc::new(AtomicU32::new(u32::from(
            options
                .frames_per_second()
                .min(crate::DEFAULT_FRAMES_PER_SECOND),
        )));
        let handle = DesktopHandle {
            state: Arc::clone(&state),
            dispatch_gate: Arc::clone(&dispatch_gate),
            wake: Arc::clone(&wake),
            capture_fps: Arc::clone(&capture_fps),
        };
        let (startup, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("rdx-x11-desktop".into())
            .spawn(move || {
                let capture = X11Capture::start(options).map_err(|_| DesktopError::Capture);
                let _ = startup.send(capture.as_ref().map(X11Capture::child_id).map_err(|e| *e));
                capture.map(|capture| run_owner(state, dispatch_gate, wake, capture_fps, capture))
            })
            .map_err(|_| DesktopError::Thread)?;
        match started.recv().map_err(|_| DesktopError::Thread)? {
            Ok(_) => Ok(Self {
                handle,
                thread: Some(thread),
            }),
            Err(error) => {
                let _ = thread.join();
                Err(error)
            }
        }
    }

    pub fn handle(&self) -> DesktopHandle {
        self.handle.clone()
    }

    /// Joins both native workers. Require `report.is_clean()` before reporting success.
    pub fn finish(mut self) -> Result<DesktopReport, DesktopError> {
        self.handle.stop();
        self.thread
            .take()
            .ok_or(DesktopError::Thread)?
            .join()
            .map_err(|_| DesktopError::Thread)?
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

struct ActiveInput {
    generation: Generation,
    controller: Controller<X11Sink>,
    guard: X11Guard,
    last_check: Instant,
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

fn finish_guard(
    generation: Generation,
    mut guard: X11Guard,
    controller_closed: bool,
) -> InputReport {
    let worker_pid = guard.child_id();
    let mut cleanup = guard.finish();
    while !cleanup.reaped {
        cleanup = guard.finish();
    }
    InputReport {
        generation: generation.0,
        worker_pid,
        controller_closed,
        cleanup,
    }
}

fn close_active(active: ActiveInput) -> InputReport {
    let ActiveInput {
        generation,
        mut controller,
        guard,
        ..
    } = active;
    let controller_closed = controller.close().is_ok() && !controller.cleanup_uncertain();
    drop(controller);
    finish_guard(generation, guard, controller_closed)
}

enum DispatchFault {
    Recoverable(String),
    Fatal(DesktopError, String),
}

/// Applies an in-place action under the lease the Controller armed. Without a lease it is
/// dropped: the action holds no authority of its own, and a revoke has already let go of
/// everything the worker held. A lease whose deadline has passed at `now` is no lease, even
/// before the Controller has noticed, so the action is dropped then too rather than sent to
/// a worker that would refuse it as expired.
fn apply_in_place(
    input: &mut ActiveInput,
    action: InPlace,
    now: Duration,
) -> Result<(), DispatchFault> {
    let is_lease_alive = input
        .guard
        .accepted_deadline_us()
        .is_some_and(|deadline_us| u128::from(deadline_us) > now.as_micros());
    if !input.controller.is_armed() || !is_lease_alive {
        return Ok(());
    }
    input.guard.apply_in_place(action).map_err(|error| {
        let detail = format!("input in_place: {error:?}");
        if is_recoverable_input_error(error) {
            DispatchFault::Recoverable(detail)
        } else {
            DispatchFault::Fatal(DesktopError::Input, detail)
        }
    })
}

fn run_owner(
    state: Arc<Mutex<State>>,
    dispatch_gate: Arc<Mutex<()>>,
    wake: Arc<OwnedFd>,
    capture_fps: Arc<AtomicU32>,
    mut capture: X11Capture,
) -> DesktopReport {
    let capture_pid = capture.child_id();
    let initial_epoch = random_epoch();
    if let Err(error) = initial_epoch {
        fail_with_detail_and_notify(&state, error, format!("initial epoch: {error}"));
    }
    let mut inputs = Vec::new();
    let mut active: Option<ActiveInput> = None;
    let mut last_phase = DesktopPhase::Waiting;
    loop {
        drain_eventfd(&wake);
        capture_fps.store(u32::from(capture.effective_fps()), Ordering::Release);
        let (phase, stopped) = {
            let state = lock(&state);
            (state.phase(), state.stopped)
        };
        if stopped || phase == DesktopPhase::Failed {
            break;
        }
        if matches!(phase, DesktopPhase::Opening(_)) && phase != last_phase {
            capture.request_refresh();
        }
        last_phase = phase;
        match phase {
            DesktopPhase::Waiting => {
                match capture.poll() {
                    CaptureEvent::Pending | CaptureEvent::Frame(_) => (),
                    event @ (CaptureEvent::Invalidated
                    | CaptureEvent::CleanupUncertain
                    | CaptureEvent::Finished(_)) => {
                        fail_with_detail_and_notify(
                            &state,
                            DesktopError::Capture,
                            format!("capture waiting: {event:?}"),
                        );
                        continue;
                    }
                }
                capture_fps.store(u32::from(capture.effective_fps()), Ordering::Release);
                let now = Instant::now();
                let deadline = capture
                    .next_deadline()
                    .map_or(now + MAX_POLL_WAIT, |d| d.min(now + MAX_POLL_WAIT));
                wait_owner(
                    capture.channel_fd(),
                    wake.as_raw_fd(),
                    deadline.saturating_duration_since(now),
                );
            }
            DesktopPhase::Opening(number) => {
                let generation = Generation(number);
                match capture.poll() {
                    CaptureEvent::Pending => {
                        capture_fps.store(u32::from(capture.effective_fps()), Ordering::Release);
                        let now = Instant::now();
                        let deadline = capture
                            .next_deadline()
                            .map_or(now + MAX_POLL_WAIT, |d| d.min(now + MAX_POLL_WAIT));
                        wait_owner(
                            capture.channel_fd(),
                            wake.as_raw_fd(),
                            deadline.saturating_duration_since(now),
                        );
                    }
                    CaptureEvent::Frame(frame) => {
                        if frame.pixels_omitted {
                            continue;
                        }
                        let Some(requested_at) = capture.frame_requested_at() else {
                            fail_with_detail_and_notify(
                                &state,
                                DesktopError::Capture,
                                "capture missing frame timestamp".into(),
                            );
                            continue;
                        };
                        if !matches!(lock(&state).link, Link::Opening(current) if current == generation)
                        {
                            continue;
                        }
                        let binding = match capture.input_binding(&frame) {
                            Ok(binding) => binding,
                            Err(error) => {
                                fail_with_detail_and_notify(
                                    &state,
                                    DesktopError::Capture,
                                    format!("capture input binding: {error:?}"),
                                );
                                continue;
                            }
                        };
                        let (sink, mut guard) = match X11Input::start(binding) {
                            Ok(value) => value,
                            Err(error) => {
                                fail_with_detail_and_notify(
                                    &state,
                                    DesktopError::Input,
                                    format!("input start: {error:?}"),
                                );
                                continue;
                            }
                        };
                        if let Err(error) = guard.initialize() {
                            drop(sink);
                            inputs.push(finish_guard(generation, guard, true));
                            fail_with_detail_and_notify(
                                &state,
                                DesktopError::Input,
                                format!("input initialize: {error:?}"),
                            );
                            continue;
                        }
                        let epoch =
                            initial_epoch.and_then(|initial| lock(&state).next_epoch(initial));
                        let Ok(epoch) = epoch else {
                            drop(sink);
                            inputs.push(finish_guard(generation, guard, true));
                            fail_with_detail_and_notify(
                                &state,
                                DesktopError::Epoch,
                                "input epoch exhausted".into(),
                            );
                            continue;
                        };
                        let mut controller = Controller::new(epoch, sink);
                        let grant = input_time()
                            .map_err(|_| (DesktopError::Clock, "input clock failed".to_owned()))
                            .and_then(|now| {
                                controller
                                    .tick(now)
                                    .map_err(|error| {
                                        (
                                            DesktopError::Input,
                                            format!("input initial tick: {error:?}"),
                                        )
                                    })
                                    .and_then(|grant| {
                                        grant.map(|grant| (grant, now)).ok_or_else(|| {
                                            (
                                                DesktopError::Input,
                                                "input initial tick returned no grant".to_owned(),
                                            )
                                        })
                                    })
                            });
                        let (grant, issued_at) = match grant {
                            Ok(value) => value,
                            Err((error, detail)) => {
                                inputs.push(close_active(ActiveInput {
                                    generation,
                                    controller,
                                    guard,
                                    last_check: Instant::now(),
                                }));
                                fail_with_detail_and_notify(&state, error, detail);
                                continue;
                            }
                        };
                        let new_active = ActiveInput {
                            generation,
                            controller,
                            guard,
                            last_check: Instant::now(),
                        };
                        let mut shared = lock(&state);
                        if matches!(shared.link, Link::Opening(current) if current == generation) {
                            shared.link = Link::Ready(generation);
                            shared.frame = Some((generation, frame, requested_at));
                            shared.publish_grant(generation, grant, issued_at);
                            active = Some(new_active);
                            let cb = shared.notify.clone();
                            drop(shared);
                            if let Some(cb) = cb {
                                cb();
                            }
                        } else {
                            drop(shared);
                            let report = close_active(new_active);
                            if !report.is_clean() {
                                fail_with_detail_and_notify(
                                    &state,
                                    DesktopError::Cleanup,
                                    "input cleanup unconfirmed".into(),
                                );
                            }
                            inputs.push(report);
                        }
                    }
                    event @ (CaptureEvent::Invalidated
                    | CaptureEvent::CleanupUncertain
                    | CaptureEvent::Finished(_)) => fail_with_detail_and_notify(
                        &state,
                        DesktopError::Capture,
                        format!("capture opening: {event:?}"),
                    ),
                }
            }
            DesktopPhase::Ready(number) => {
                let generation = Generation(number);
                let Some(input) = active.as_mut() else {
                    fail_with_detail_and_notify(
                        &state,
                        DesktopError::Input,
                        "missing active input worker".into(),
                    );
                    continue;
                };
                let mut should_notify = false;
                match capture.poll() {
                    CaptureEvent::Frame(mut frame) => {
                        let Some(requested_at) = capture.frame_requested_at() else {
                            lock(&state).retire_with_detail(
                                generation,
                                DesktopError::Capture,
                                "capture missing frame timestamp".into(),
                            );
                            notify(&state);
                            continue;
                        };
                        let mut shared = lock(&state);
                        if matches!(shared.link, Link::Ready(current) if current == generation) {
                            if frame.pixels_omitted {
                                if let Some((prev_gen, prev_frame, _)) = shared.frame.take() {
                                    if prev_gen == generation && !prev_frame.pixels_omitted {
                                        frame.pixels = prev_frame.pixels;
                                        frame.pixels_omitted = false;
                                        frame.pixels_damaged = prev_frame.pixels_damaged;
                                        frame.damage_rect = prev_frame.damage_rect;
                                    }
                                }
                            }
                            shared.frame = Some((generation, frame, requested_at));
                            should_notify = true;
                        }
                    }
                    CaptureEvent::Pending => (),
                    event @ (CaptureEvent::Invalidated
                    | CaptureEvent::CleanupUncertain
                    | CaptureEvent::Finished(_)) => {
                        fail_with_detail_and_notify(
                            &state,
                            DesktopError::Capture,
                            format!("capture ready: {event:?}"),
                        );
                        continue;
                    }
                }
                capture_fps.store(u32::from(capture.effective_fps()), Ordering::Release);
                let mut retired = false;
                loop {
                    let now = match input_time() {
                        Ok(now) => now,
                        Err(_) => {
                            lock(&state).retire_with_detail(
                                generation,
                                DesktopError::Clock,
                                "input clock failed".into(),
                            );
                            notify(&state);
                            retired = true;
                            break;
                        }
                    };
                    let Some(queued) = lock(&state).pop(generation, now) else {
                        break;
                    };
                    let result = dispatch_ready(&state, &dispatch_gate, generation, || {
                        input_time()
                            .map_err(|_| {
                                DispatchFault::Fatal(
                                    DesktopError::Clock,
                                    "input clock failed".into(),
                                )
                            })
                            .and_then(|now| {
                                if !queued.is_fresh(now) {
                                    return Err(DispatchFault::Recoverable(
                                        "stale input packet".into(),
                                    ));
                                }
                                match &queued.item {
                                    Item::Packet(bytes) => input
                                        .controller
                                        .receive(bytes, now)
                                        .map(drop)
                                        .map_err(|error| {
                                            let detail = format!("input control: {error:?}");
                                            if is_recoverable_control_error(&error) {
                                                DispatchFault::Recoverable(detail)
                                            } else {
                                                DispatchFault::Fatal(control_error(error), detail)
                                            }
                                        }),
                                    Item::InPlace(action) => apply_in_place(input, *action, now),
                                }
                            })
                    });
                    if let Some(Err(fault)) = result {
                        match fault {
                            DispatchFault::Recoverable(detail) => {
                                lock(&state).restart_input_for(generation, Instant::now(), detail);
                            }
                            DispatchFault::Fatal(error, detail) => {
                                lock(&state).retire_with_detail(generation, error, detail);
                            }
                        }
                        notify(&state);
                        retired = true;
                        break;
                    }
                }
                if retired {
                    continue;
                }
                if input.last_check.elapsed() >= HEALTH_CHECK_INTERVAL {
                    input.last_check = Instant::now();
                    match input.guard.check() {
                        Ok(crate::InputPhase::AwaitingReset | crate::InputPhase::Active) => (),
                        Err(error) if is_recoverable_input_error(error) => {
                            lock(&state).restart_input_for(
                                generation,
                                Instant::now(),
                                format!("input health check: {error:?}"),
                            );
                            notify(&state);
                            continue;
                        }
                        Err(error) => {
                            lock(&state).retire_with_detail(
                                generation,
                                DesktopError::Input,
                                format!("input health check: {error:?}"),
                            );
                            notify(&state);
                            continue;
                        }
                        Ok(other) => {
                            lock(&state).retire_with_detail(
                                generation,
                                DesktopError::Input,
                                format!("input health phase: {other:?}"),
                            );
                            notify(&state);
                            continue;
                        }
                    }
                }
                let result = input_time()
                    .map_err(|_| {
                        DispatchFault::Fatal(DesktopError::Clock, "input clock failed".into())
                    })
                    .and_then(|now| {
                        input
                            .controller
                            .tick(now)
                            .map(|grant| (now, grant))
                            .map_err(|error| {
                                let detail = format!("input tick: {error:?}");
                                if is_recoverable_control_error(&error) {
                                    DispatchFault::Recoverable(detail)
                                } else {
                                    DispatchFault::Fatal(control_error(error), detail)
                                }
                            })
                    });
                match result {
                    Ok((issued_at, Some(grant))) => {
                        lock(&state).publish_grant(generation, grant, issued_at);
                        should_notify = true;
                    }
                    Ok((_, None)) => (),
                    Err(DispatchFault::Recoverable(detail)) => {
                        lock(&state).restart_input_for(generation, Instant::now(), detail);
                        notify(&state);
                        continue;
                    }
                    Err(DispatchFault::Fatal(error, detail)) => {
                        lock(&state).retire_with_detail(generation, error, detail);
                        notify(&state);
                        continue;
                    }
                }
                if should_notify {
                    notify(&state);
                }
                let now = Instant::now();
                let mut deadline = now + MAX_POLL_WAIT;
                if let Some(capture_deadline) = capture.next_deadline() {
                    deadline = deadline.min(capture_deadline);
                }
                deadline = deadline.min(input.last_check + HEALTH_CHECK_INTERVAL);
                wait_owner(
                    capture.channel_fd(),
                    wake.as_raw_fd(),
                    deadline.saturating_duration_since(now),
                );
            }
            DesktopPhase::Retiring(number) => {
                let generation = Generation(number);
                let released = active
                    .take()
                    .map(|input| {
                        let report = close_active(input);
                        let clean = report.is_clean();
                        inputs.push(report);
                        clean
                    })
                    .unwrap_or(true);
                lock(&state).finish_retirement(generation, released);
                notify(&state);
            }
            DesktopPhase::Failed => unreachable!(),
        }
    }
    if let Some(input) = active {
        let report = close_active(input);
        if !report.is_clean() {
            fail_and_notify(&state, DesktopError::Cleanup);
        }
        inputs.push(report);
    }
    let mut capture_outcome = capture.close(Duration::from_millis(3500));
    while !capture.is_reaped() {
        capture_outcome = capture.close(Duration::from_millis(3500));
    }
    let fault = match lock(&state).link {
        Link::Failed(error) => Some(error),
        _ => None,
    };
    DesktopReport {
        capture_pid,
        capture_outcome,
        capture_reaped: capture.is_reaped(),
        inputs,
        fault,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ButtonSet;
    use rdx_input::Button;

    /// What waits in the queue, in order, as a test reads it.
    #[derive(Clone, Debug, PartialEq)]
    enum Seen {
        Packet(Vec<u8>),
        InPlace(InPlace),
    }

    fn put(state: &mut State, input: &Seen, now: Duration) -> Result<(), DesktopError> {
        match input {
            Seen::Packet(bytes) => state.enqueue(bytes, now),
            Seen::InPlace(action) => state.enqueue_in_place(*action, now),
        }
    }

    fn seen(state: &State) -> Vec<Seen> {
        state
            .queue
            .iter()
            .map(|queued| match &queued.item {
                Item::Packet(bytes) => Seen::Packet(bytes.to_vec()),
                Item::InPlace(action) => Seen::InPlace(*action),
            })
            .collect()
    }

    fn move_by(dx: i16, dy: i16) -> Seen {
        Seen::InPlace(InPlace::MoveBy { dx, dy })
    }

    fn press_secondary() -> Seen {
        Seen::InPlace(InPlace::Buttons(ButtonSet::EMPTY.with(Button::Secondary)))
    }

    fn wheel(horizontal: i16, vertical: i16) -> Seen {
        Seen::InPlace(InPlace::Wheel {
            horizontal,
            vertical,
        })
    }

    fn ready_state(generation: u64) -> State {
        let mut state = State::new();
        state.link = Link::Ready(Generation(generation));
        state
    }

    #[test]
    fn operation_failure_does_not_mask_confirmed_cleanup() {
        let mut report = DesktopReport {
            capture_pid: 1,
            capture_outcome: CaptureOutcome::Stopped,
            capture_reaped: true,
            inputs: vec![InputReport {
                generation: 1,
                worker_pid: 2,
                controller_closed: true,
                cleanup: crate::InputCleanup {
                    releases: crate::ReleaseStatus::Confirmed,
                    reaped: true,
                },
            }],
            fault: None,
        };
        assert!(report.cleanup_confirmed());
        assert!(report.is_clean());

        report.fault = Some(DesktopError::Input);
        assert!(!report.is_clean());

        report.capture_outcome = CaptureOutcome::Failed(crate::CaptureError::Protocol);
        report.fault = None;
        assert!(report.cleanup_confirmed());
        assert!(!report.is_clean());

        report.capture_outcome = CaptureOutcome::CleanupUncertain;
        assert!(!report.cleanup_confirmed());

        report.capture_outcome = CaptureOutcome::Stopped;
        report.fault = Some(DesktopError::Cleanup);
        report.inputs[0].cleanup.releases = crate::ReleaseStatus::Unconfirmed;
        assert!(!report.cleanup_confirmed());
        assert!(!report.is_clean());
    }

    fn ready_handle() -> DesktopHandle {
        let mut state = State::new();
        state.link = Link::Ready(Generation(1));
        DesktopHandle {
            state: Arc::new(Mutex::new(state)),
            dispatch_gate: Arc::new(Mutex::new(())),
            wake: Arc::new(create_eventfd().unwrap()),
            capture_fps: Arc::new(AtomicU32::new(u32::from(crate::DEFAULT_FRAMES_PER_SECOND))),
        }
    }

    fn frame() -> BgraFrame {
        BgraFrame {
            observation: crate::server::Observation {
                geometry: crate::Geometry {
                    output: 1,
                    crtc: 1,
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    rotation: 1,
                    root_width: 1,
                    root_height: 1,
                },
                root: 1,
                screen: 0,
                server: crate::server::ServerIdentity {
                    pid: 1,
                    uid: 1,
                    gid: 1,
                    started: 1,
                },
                config_timestamp: 1,
                resources_timestamp: 1,
                output_timestamp: 1,
                crtc_timestamp: 1,
                mode: 1,
                depth: 24,
            },
            generation: 1,
            timestamp_us: 1,
            pixels: vec![0; 4],
            cursor: None,
            damage_tracked: false,
            pixels_damaged: true,
            damage_rect: None,
            pixels_omitted: false,
        }
    }

    fn assert_dispatch_barrier(stop: bool) {
        let handle = ready_handle();
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let state = Arc::clone(&handle.state);
        let observed_state = Arc::clone(&state);
        let gate = Arc::clone(&handle.dispatch_gate);
        let delivery = thread::spawn(move || {
            dispatch_ready(&state, &gate, Generation(1), || {
                entered.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let (returned, returned_rx) = mpsc::channel();
        let disconnect = thread::spawn(move || {
            if stop {
                handle.stop();
            } else {
                handle.channel_changed(false);
            }
            returned.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !matches!(lock(&observed_state).link, Link::Retiring { .. }) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(matches!(
            returned_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release.send(()).unwrap();
        assert_eq!(delivery.join().unwrap(), Some(()));
        disconnect.join().unwrap();
        returned_rx.try_recv().unwrap();
    }

    #[test]
    fn disconnect_waits_for_in_flight_delivery_without_holding_state() {
        assert_dispatch_barrier(false);
    }

    #[test]
    fn stop_waits_for_in_flight_delivery() {
        assert_dispatch_barrier(true);
    }

    #[test]
    fn popped_packet_is_skipped_after_revocation_wins_dispatch_gate() {
        let handle = ready_handle();
        handle.enqueue(&[1]).unwrap();
        let packet = lock(&handle.state).pop(Generation(1), input_time().unwrap());
        assert!(packet.is_some());
        handle.channel_changed(false);
        let mut delivered = false;
        assert_eq!(
            dispatch_ready(&handle.state, &handle.dispatch_gate, Generation(1), || {
                delivered = true;
            }),
            None
        );
        assert!(!delivered);
    }

    #[test]
    fn normal_enqueue_does_not_wait_for_dispatch_gate() {
        let handle = ready_handle();
        let guard = handle.dispatch_gate.lock().unwrap();
        let (result, result_rx) = mpsc::channel();
        let enqueue_handle = handle.clone();
        let enqueue = thread::spawn(move || result.send(enqueue_handle.enqueue(&[1])).unwrap());
        assert_eq!(
            result_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Ok(())
        );
        drop(guard);
        enqueue.join().unwrap();
    }

    #[test]
    fn invalid_enqueue_waits_for_in_flight_delivery() {
        let handle = ready_handle();
        let gate = Arc::clone(&handle.dispatch_gate);
        let guard = gate.lock().unwrap();
        let state = Arc::clone(&handle.state);
        let (result, result_rx) = mpsc::channel();
        let enqueue = thread::spawn(move || {
            result
                .send(handle.enqueue(&[0; MAX_PACKET_BYTES + 1]))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !matches!(lock(&state).link, Link::Retiring { .. }) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(matches!(
            result_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        drop(guard);
        assert_eq!(
            result_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(DesktopError::Protocol)
        );
        enqueue.join().unwrap();
    }

    #[test]
    fn frame_freshness_uses_boot_time_request_start() {
        let handle = ready_handle();
        let now = input_time().unwrap();
        lock(&handle.state).frame = Some((
            Generation(1),
            frame(),
            now - MAX_FRAME_AGE - Duration::from_millis(1),
        ));
        assert!(handle.take_frame().unwrap().is_none());

        lock(&handle.state).frame = Some((Generation(1), frame(), input_time().unwrap()));
        assert!(handle.take_frame().unwrap().is_some());
    }

    #[test]
    fn take_grant_rejects_expired_boot_time_lease() {
        let handle = ready_handle();
        let now = input_time().unwrap();
        lock(&handle.state).grant = Some((Generation(1), [7; 24], now));
        assert!(handle.take_grant().is_none());

        lock(&handle.state).grant = Some((Generation(1), [7; 24], now + LEASE_LIFETIME));
        assert_eq!(handle.take_grant(), Some([7; 24]));
    }

    #[test]
    fn retirement_waits_for_release_and_reap() {
        let mut state = State::new();
        state.channel_changed(true);
        assert_eq!(state.phase(), DesktopPhase::Opening(1));
        state.link = Link::Ready(Generation(1));
        state.channel_changed(false);
        assert_eq!(state.phase(), DesktopPhase::Retiring(1));
        state.channel_changed(true);
        assert_eq!(state.phase(), DesktopPhase::Retiring(1));
        state.finish_retirement(Generation(1), true);
        assert_eq!(state.phase(), DesktopPhase::Opening(2));
        state.channel_changed(false);
        state.finish_retirement(Generation(2), false);
        assert_eq!(state.phase(), DesktopPhase::Failed);
    }

    #[test]
    fn invalidated_input_reopens_only_after_confirmed_cleanup() {
        let mut state = State::new();
        state.channel_changed(true);
        state.link = Link::Ready(Generation(1));
        state.grant = Some((Generation(1), [7; 24], input_time().unwrap()));
        state.enqueue(&[1], input_time().unwrap()).unwrap();

        state.restart_input(Generation(1), Instant::now());
        assert_eq!(state.phase(), DesktopPhase::Retiring(1));
        assert!(state.grant.is_none());
        assert!(state.queue.is_empty());
        state.finish_retirement(Generation(1), true);
        assert_eq!(state.phase(), DesktopPhase::Opening(2));

        state.link = Link::Ready(Generation(2));
        state.restart_input(Generation(2), Instant::now());
        state.finish_retirement(Generation(2), false);
        assert_eq!(state.phase(), DesktopPhase::Failed);
    }

    #[test]
    fn disconnect_cancels_input_restart() {
        let mut state = State::new();
        state.link = Link::Ready(Generation(1));
        state.restart_input(Generation(1), Instant::now());
        state.channel_changed(false);
        state.finish_retirement(Generation(1), true);
        assert_eq!(state.phase(), DesktopPhase::Waiting);
    }

    #[test]
    fn repeated_input_invalidation_is_bounded() {
        let mut state = State::new();
        state.channel_changed(true);
        let now = Instant::now();
        for generation in 1..=MAX_INPUT_RESTARTS as u64 {
            state.link = Link::Ready(Generation(generation));
            state.restart_input(Generation(generation), now);
            state.finish_retirement(Generation(generation), true);
            assert_eq!(state.phase(), DesktopPhase::Opening(generation + 1));
        }
        let generation = Generation(MAX_INPUT_RESTARTS as u64 + 1);
        state.link = Link::Ready(generation);
        state.restart_input(generation, now);
        state.finish_retirement(generation, true);
        assert_eq!(state.phase(), DesktopPhase::Failed);
    }

    #[test]
    fn input_restart_budget_expires() {
        let mut state = State::new();
        state.channel_changed(true);
        state.link = Link::Ready(Generation(1));
        let started = Instant::now();
        let expired_at = started + INPUT_RESTART_WINDOW;
        state.input_restarts.push_back(started);
        state.restart_input(Generation(1), expired_at);
        assert_eq!(state.input_restarts.front().copied(), Some(expired_at));
        assert_eq!(state.phase(), DesktopPhase::Retiring(1));
    }

    #[test]
    fn only_sink_invalidation_recovers() {
        assert_eq!(
            control_error(ControlError::Sink(InputError::Invalidated)),
            DesktopError::InputInvalidated
        );
        assert_eq!(control_error(ControlError::Closed), DesktopError::Input);
    }

    #[test]
    fn false_before_first_true_and_repeated_false_are_safe() {
        let mut state = State::new();
        state.channel_changed(false);
        state.channel_changed(false);
        assert_eq!(state.phase(), DesktopPhase::Waiting);
        state.channel_changed(true);
        state.channel_changed(true);
        assert_eq!(state.phase(), DesktopPhase::Opening(1));
        state.channel_changed(false);
        state.channel_changed(false);
        state.finish_retirement(Generation(1), true);
        assert_eq!(state.phase(), DesktopPhase::Waiting);
    }

    #[test]
    fn queue_is_bounded_and_stale_work_retires() {
        for input in [Seen::Packet(vec![1]), press_secondary()] {
            let now = input_time().unwrap();
            let mut state = State::new();
            assert_eq!(put(&mut state, &input, now), Err(DesktopError::NotReady));
            assert_eq!(state.phase(), DesktopPhase::Waiting);

            state.link = Link::Ready(Generation(1));
            for _ in 0..MAX_QUEUED_PACKETS {
                put(&mut state, &input, now).unwrap();
            }
            assert_eq!(put(&mut state, &input, now), Err(DesktopError::Backlog));
            assert!(state.queue.is_empty());
            assert_eq!(state.phase(), DesktopPhase::Retiring(1));

            state.link = Link::Ready(Generation(2));
            let old = now - MAX_PACKET_AGE - Duration::from_millis(1);
            put(&mut state, &input, old).unwrap();
            assert!(state.pop(Generation(2), now).is_none());
            assert_eq!(state.phase(), DesktopPhase::Retiring(2));

            state.link = Link::Ready(Generation(3));
            put(&mut state, &input, old).unwrap();
            assert_eq!(put(&mut state, &input, now), Err(DesktopError::StalePacket));
            assert_eq!(state.phase(), DesktopPhase::Retiring(3));
        }
    }

    #[test]
    fn in_place_input_waits_in_one_order_with_packets() {
        let mut state = ready_state(1);
        let now = input_time().unwrap();
        let inputs = [
            Seen::Packet(vec![1]),
            move_by(3, -4),
            press_secondary(),
            Seen::Packet(vec![2]),
            wheel(0, 40),
            move_by(-7, 9),
        ];
        for input in &inputs {
            put(&mut state, input, now).unwrap();
        }
        let mut popped = Vec::new();
        while let Some(queued) = state.pop(Generation(1), now) {
            popped.push(match queued.item {
                Item::Packet(bytes) => Seen::Packet(bytes.to_vec()),
                Item::InPlace(action) => Seen::InPlace(action),
            });
        }
        assert_eq!(popped, inputs);
        assert_eq!(state.phase(), DesktopPhase::Ready(1));
    }

    #[test]
    fn movement_adds_into_movement_at_the_tail_and_never_fills_the_queue() {
        let mut state = ready_state(1);
        let now = input_time().unwrap();
        let (mut dx, mut dy) = (0_i16, 0_i16);
        for step in 0..100_i16 {
            let movement = (step % 7 - 3, 5 - step % 11);
            put(&mut state, &move_by(movement.0, movement.1), now).unwrap();
            dx += movement.0;
            dy += movement.1;
        }
        assert_eq!(seen(&state), [move_by(dx, dy)]);
        assert_eq!(state.phase(), DesktopPhase::Ready(1));
    }

    #[test]
    fn movement_is_not_added_across_other_input_or_past_i16() {
        let now = input_time().unwrap();
        for between in [Seen::Packet(vec![1]), press_secondary(), wheel(40, 0)] {
            let mut state = ready_state(1);
            let inputs = [move_by(1, 2), between, move_by(3, 4)];
            for input in &inputs {
                put(&mut state, input, now).unwrap();
            }
            assert_eq!(seen(&state), inputs);
        }
        for inputs in [
            [move_by(i16::MAX, 0), move_by(1, 0)],
            [move_by(0, i16::MIN), move_by(0, -1)],
        ] {
            let mut state = ready_state(1);
            for input in &inputs {
                put(&mut state, input, now).unwrap();
            }
            assert_eq!(seen(&state), inputs);
        }
    }

    #[test]
    fn merged_movement_keeps_its_first_arrival_for_freshness() {
        let mut state = ready_state(1);
        let received = input_time().unwrap();
        put(&mut state, &move_by(1, 1), received).unwrap();
        put(&mut state, &move_by(1, 1), received + MAX_PACKET_AGE).unwrap();
        assert_eq!(seen(&state), [move_by(2, 2)]);
        let after = received + MAX_PACKET_AGE + Duration::from_millis(1);
        assert!(state.pop(Generation(1), after).is_none());
        assert_eq!(state.phase(), DesktopPhase::Retiring(1));
    }

    #[test]
    fn in_place_wheel_past_rdxi_bound_retires_like_an_oversized_packet() {
        let now = input_time().unwrap();
        for (horizontal, vertical) in [(4097, 0), (0, -4097)] {
            let mut state = ready_state(1);
            assert_eq!(
                put(&mut state, &wheel(horizontal, vertical), now),
                Err(DesktopError::Protocol)
            );
            assert_eq!(state.phase(), DesktopPhase::Retiring(1));
        }
        let mut state = ready_state(1);
        put(&mut state, &wheel(4096, -4096), now).unwrap();
        assert_eq!(seen(&state), [wheel(4096, -4096)]);
    }

    #[test]
    fn popped_packet_expires_before_dispatch_after_a_pause() {
        let handle = ready_handle();
        let received = input_time().unwrap();
        lock(&handle.state).enqueue(&[1], received).unwrap();
        let packet = lock(&handle.state).pop(Generation(1), received).unwrap();
        let dispatch_time = received + MAX_PACKET_AGE + Duration::from_millis(1);
        let result = dispatch_ready(&handle.state, &handle.dispatch_gate, Generation(1), || {
            packet.is_fresh(dispatch_time)
        });
        assert_eq!(result, Some(false));
    }

    #[test]
    fn disconnect_clears_frame_grant_and_packets() {
        let mut state = State::new();
        state.link = Link::Ready(Generation(1));
        state.grant = Some((Generation(1), [7; 24], input_time().unwrap()));
        state.enqueue(&[1], input_time().unwrap()).unwrap();
        put(&mut state, &press_secondary(), input_time().unwrap()).unwrap();
        state.channel_changed(false);
        assert!(state.grant.is_none());
        assert!(state.frame.is_none());
        assert!(state.queue.is_empty());
    }

    #[test]
    fn next_epoch_exceeds_last_published_and_fails_on_overflow() {
        let mut state = State::new();
        let initial = SessionEpoch::new(17).unwrap();
        assert_eq!(state.next_epoch(initial).unwrap().get(), 17);
        state.last_published_epoch = 17;
        assert_eq!(state.next_epoch(initial).unwrap().get(), 18);
        state.last_published_epoch = u64::MAX;
        assert_eq!(state.next_epoch(initial), Err(DesktopError::Epoch));
    }

    #[test]
    fn recoverable_input_errors_are_classified_separately_from_fatal_errors() {
        for recoverable in [
            InputError::Invalidated,
            InputError::Expired,
            InputError::AlreadyDown,
            InputError::OutcomeUnknown,
            InputError::ReleaseUnconfirmed,
            InputError::Unsupported,
            InputError::NotReady,
            InputError::WorkerExited,
        ] {
            assert!(is_recoverable_input_error(recoverable), "{recoverable:?}");
            assert!(is_recoverable_control_error(&ControlError::Sink(
                recoverable
            )));
        }
        for fatal in [
            InputError::Unavailable,
            InputError::Protocol,
            InputError::Io,
        ] {
            assert!(!is_recoverable_input_error(fatal), "{fatal:?}");
            assert!(!is_recoverable_control_error(&ControlError::Sink(fatal)));
        }
        assert!(!is_recoverable_control_error(&ControlError::Closed));
        assert!(!is_recoverable_control_error(&ControlError::ClockReversed));
        assert!(!is_recoverable_control_error(&ControlError::Exhausted));
        assert!(!is_recoverable_control_error(&ControlError::HeldKeyLimit));
    }

    #[test]
    fn backlog_and_stale_packet_recover_after_confirmed_cleanup() {
        let handle = ready_handle();
        lock(&handle.state).next_generation = 2;
        let now = input_time().unwrap();
        for _ in 0..MAX_QUEUED_PACKETS {
            handle.enqueue(&[1]).unwrap();
        }
        assert_eq!(handle.enqueue(&[1]), Err(DesktopError::Backlog));
        assert_eq!(handle.phase(), DesktopPhase::Retiring(1));
        assert_eq!(handle.failure(), None);
        assert_eq!(
            handle.take_input_fault().as_deref(),
            Some("input queue backlog")
        );
        lock(&handle.state).finish_retirement(Generation(1), true);
        assert_eq!(handle.phase(), DesktopPhase::Opening(2));
        assert_eq!(handle.failure(), None);

        let mut state = ready_state(2);
        state.next_generation = 3;
        let old = now - MAX_PACKET_AGE - Duration::from_millis(1);
        state.enqueue(&[1], old).unwrap();
        assert!(state.pop(Generation(2), now).is_none());
        assert_eq!(state.phase(), DesktopPhase::Retiring(2));
        assert_eq!(
            state.last_input_fault.as_deref(),
            Some("stale input packet")
        );
        state.finish_retirement(Generation(2), true);
        assert_eq!(state.phase(), DesktopPhase::Opening(3));

        state.link = Link::Ready(Generation(3));
        state.restart_input_for(
            Generation(3),
            Instant::now(),
            "input control: Sink(OutcomeUnknown)".into(),
        );
        state.finish_retirement(Generation(3), false);
        assert_eq!(state.phase(), DesktopPhase::Failed);
        assert_eq!(
            state.fault_detail.as_deref(),
            Some("input cleanup unconfirmed")
        );
    }

    #[test]
    fn failure_detail_preserves_restart_limit_root_cause() {
        let handle = ready_handle();
        let now = Instant::now();
        for generation in 1..=MAX_INPUT_RESTARTS as u64 {
            let mut state = lock(&handle.state);
            state.link = Link::Ready(Generation(generation));
            state.restart_input_for(
                Generation(generation),
                now,
                "input control: Sink(OutcomeUnknown)".into(),
            );
            state.finish_retirement(Generation(generation), true);
        }
        let final_gen = Generation(MAX_INPUT_RESTARTS as u64 + 1);
        {
            let mut state = lock(&handle.state);
            state.link = Link::Ready(final_gen);
            state.restart_input_for(final_gen, now, "input control: Sink(OutcomeUnknown)".into());
        }
        assert_eq!(handle.failure(), Some(DesktopError::Input));
        assert_eq!(
            handle.failure_detail().as_deref(),
            Some("input restart limit exceeded (last: input control: Sink(OutcomeUnknown))")
        );
    }
}
