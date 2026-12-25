//! Host-side reverse viewer-to-host microphone session state machine (`DirectMic`), 10-rejected-
//! frames-in-1 s watchdog (`RejectionWatchdog`), and Guest / Web Connect sink (`GuestMicSink`).
//!
//! All blocking virtual microphone operations (`probe`, `open`, `set_active`, `close`) execute on
//! a single serialized blocking worker thread per session, never on the Tokio signaling loop or
//! main UI thread. Teardown immediately disables UDP `0x31` acceptance, flushes & mutes the PCM
//! playout buffer, clears the host active-mic viewing notice, and signals the worker to disarm
//! and restore the previous system default input device.

use crate::mic_setting::MicSession;
use crate::virtual_mic::{
    MicRenderSource, VirtualMicAvailability, VirtualMicBackend, VirtualMicError, VirtualMicHandle,
};
use rdx_direct_media::host::MicReceiver;
use rdx_host::media_primitives::sender_wait::SenderWake;
use rdx_input::mic::{MicHostState, MicRequest, MicRequestState, MicState, MicStateFlags};
use std::collections::VecDeque;
#[cfg(any(
    not(feature = "direct-audio"),
    all(
        feature = "guest-links",
        feature = "direct-audio",
        not(target_os = "windows")
    ),
    test
))]
use std::sync::atomic::AtomicBool;
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
use std::sync::atomic::AtomicU8;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex, PoisonError,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(feature = "direct-audio")]
use rdx_direct_audio::mic::{
    mic_queue, MicBuffer, MicControl, MicDecoder, MicPlayoutTarget, MicProducer,
};
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
use rdx_direct_audio::{
    body::{AudioBody, BodyPoint, Flags, MicCodec, PRIMARY_MAX_LEN, PRIMARY_MIN_LEN},
    CODEC_OPUS_MONO_10MS, CODEC_OPUS_MONO_20MS,
};

/// Sliding window for consecutive/burst rejected reverse-mic frames before tripping `DriverError`.
pub(crate) const REJECT_WINDOW: Duration = Duration::from_secs(1);
/// Rejection threshold within [`REJECT_WINDOW`] that disarms the virtual mic and emits
/// `MIC_STATE::DriverError` while keeping video/input/forward audio running.
pub(crate) const REJECT_THRESHOLD: u64 = 10;
/// Bounded wait when joining the blocking mic worker during session teardown.
const WORKER_STOP_WAIT: Duration = Duration::from_secs(2);
/// Periodic health/setting poll cadence for `GuestMicSink`'s background worker.
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
const GUEST_WORKER_POLL: Duration = Duration::from_millis(100);

/// Sliding 1-second rejected-frame counter. Tripping [`REJECT_THRESHOLD`] within [`REJECT_WINDOW`]
/// signals a persistent malformed/decode fault (`MIC_STATE::DriverError`).
#[derive(Debug, Default)]
pub(crate) struct RejectionWatchdog {
    events: VecDeque<(Instant, u64)>,
    window_total: u64,
    last_observed: u64,
}

impl RejectionWatchdog {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reset(&mut self, baseline: u64) {
        self.events.clear();
        self.window_total = 0;
        self.last_observed = baseline;
    }

    /// Observes a monotonically increasing cumulative `total_rejected` counter at `now`.
    /// Returns `true` if `>= REJECT_THRESHOLD` rejections occurred within [`REJECT_WINDOW`].
    pub(crate) fn observe(&mut self, now: Instant, total_rejected: u64) -> bool {
        let delta = total_rejected.saturating_sub(self.last_observed);
        self.last_observed = total_rejected;
        self.record_delta(now, delta)
    }

    /// Records `delta` new rejections at `now` and checks whether the 1 s threshold was reached.
    pub(crate) fn record_delta(&mut self, now: Instant, delta: u64) -> bool {
        while let Some(&(ts, count)) = self.events.front() {
            if now.saturating_duration_since(ts) > REJECT_WINDOW {
                self.events.pop_front();
                self.window_total = self.window_total.saturating_sub(count);
            } else {
                break;
            }
        }
        if delta > 0 {
            if let Some((last_ts, last_count)) = self.events.back_mut() {
                if *last_ts == now {
                    *last_count = last_count.saturating_add(delta);
                } else {
                    self.events.push_back((now, delta));
                }
            } else {
                self.events.push_back((now, delta));
            }
            self.window_total = self.window_total.saturating_add(delta);
        }
        self.window_total >= REJECT_THRESHOLD
    }
}

/// Playout buffer control surface shared between `DirectMic`, `GuestMicSink`, and tests with or
/// without `feature = "direct-audio"`.
#[derive(Clone)]
struct PlayoutControl {
    #[cfg(feature = "direct-audio")]
    inner: MicControl,
    #[cfg(not(feature = "direct-audio"))]
    active: Arc<AtomicBool>,
    #[cfg(not(feature = "direct-audio"))]
    flushes: Arc<AtomicU64>,
}

impl PlayoutControl {
    fn set_active(&self, active: bool) {
        #[cfg(feature = "direct-audio")]
        {
            self.inner.set_active(active);
            self.inner.set_muted(!active);
        }
        #[cfg(not(feature = "direct-audio"))]
        {
            self.active.store(active, Ordering::Release);
        }
    }

    fn flush(&self) {
        #[cfg(feature = "direct-audio")]
        {
            self.inner.flush();
        }
        #[cfg(not(feature = "direct-audio"))]
        {
            self.flushes.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn rejected(&self) -> u64 {
        #[cfg(feature = "direct-audio")]
        {
            self.inner.stats().rejected
        }
        #[cfg(not(feature = "direct-audio"))]
        {
            0
        }
    }
}

/// Producer end of the playout buffer (wrapping `MicProducer` under `direct-audio`).
struct PlayoutProducer {
    #[cfg(feature = "direct-audio")]
    inner: MicProducer,
}

impl PlayoutProducer {
    fn reset_dedup(&mut self) {
        #[cfg(feature = "direct-audio")]
        {
            self.inner.reset_dedup();
        }
    }

    fn push_encoded(&mut self, bytes: &[u8], allow_10ms: bool, arrival_us: i64) -> bool {
        #[cfg(feature = "direct-audio")]
        {
            match self.inner.push_encoded(bytes, allow_10ms, arrival_us) {
                Ok(_) | Err(rdx_direct_audio::mic::MicPushError::Full) => true,
                Err(rdx_direct_audio::mic::MicPushError::Malformed) => false,
            }
        }
        #[cfg(not(feature = "direct-audio"))]
        {
            let _ = (bytes, allow_10ms, arrival_us);
            false
        }
    }

    #[cfg(all(
        feature = "guest-links",
        feature = "direct-audio",
        not(target_os = "windows")
    ))]
    fn push_body(&mut self, body: &AudioBody<'_>, codec: MicCodec, arrival_us: i64) -> bool {
        if body.primary.len() < PRIMARY_MIN_LEN || body.primary.len() > PRIMARY_MAX_LEN {
            return false;
        }
        match self.inner.push_body(body, codec, arrival_us) {
            Ok(_) | Err(rdx_direct_audio::queue::Full) => true,
        }
    }
}

fn create_playout(
    #[allow(unused_variables)] is_lan: bool,
) -> Result<(PlayoutProducer, PlayoutControl, MicRenderSource), VirtualMicError> {
    #[cfg(feature = "direct-audio")]
    {
        let (producer, consumer) = mic_queue();
        let decoder = MicDecoder::new().map_err(|_| VirtualMicError::OpenFailed)?;
        let target = if is_lan {
            MicPlayoutTarget::lan()
        } else {
            MicPlayoutTarget::wan()
        };
        let buffer = Box::new(MicBuffer::new(consumer, decoder, target));
        let control = buffer.control();
        control.set_active(false);
        control.set_muted(true);
        let source = MicRenderSource::from_mic_buffer(buffer);
        Ok((
            PlayoutProducer { inner: producer },
            PlayoutControl { inner: control },
            source,
        ))
    }
    #[cfg(not(feature = "direct-audio"))]
    {
        let control = PlayoutControl {
            active: Arc::new(AtomicBool::new(false)),
            flushes: Arc::new(AtomicU64::new(0)),
        };
        Ok((PlayoutProducer {}, control, MicRenderSource::silence()))
    }
}

enum WorkerCommand {
    Probe {
        generation: u64,
    },
    OpenAndArm {
        generation: u64,
        source: MicRenderSource,
    },
    SetArmed {
        generation: u64,
        armed: bool,
    },
    Close {
        generation: u64,
        /// When `Some(open_gen)`, close only if the worker's live handle was opened by `open_gen`.
        only_if_gen: Option<u64>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerEvent {
    Probed {
        generation: u64,
        availability: VirtualMicAvailability,
    },
    OpenedAndArmed {
        generation: u64,
        result: Result<(), VirtualMicError>,
    },
    Armed {
        generation: u64,
        armed: bool,
        result: Result<(), VirtualMicError>,
    },
    Closed {
        generation: u64,
    },
}

struct WorkerState {
    commands: VecDeque<WorkerCommand>,
    events: VecDeque<WorkerEvent>,
    done: bool,
}

type SharedWorkerState = Arc<(Mutex<WorkerState>, Condvar)>;

/// Serialized single blocking worker thread for one session's `VirtualMicBackend` / `VirtualMicHandle`.
struct MicWorker {
    shared: SharedWorkerState,
    thread: Option<JoinHandle<()>>,
}

impl MicWorker {
    fn spawn(
        backend: Arc<dyn VirtualMicBackend>,
        setting: Option<Arc<MicSession>>,
        wake: SenderWake,
    ) -> Self {
        let shared = Arc::new((
            Mutex::new(WorkerState {
                commands: VecDeque::new(),
                events: VecDeque::new(),
                done: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rdx-mic-worker".into())
            .spawn(move || run_worker(backend, setting, worker_shared, wake))
            .ok();
        if thread.is_none() {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.done = true;
            cvar.notify_all();
        }
        Self { shared, thread }
    }

    fn is_done(&self) -> bool {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(PoisonError::into_inner).done
    }

    fn send(&self, cmd: WorkerCommand) {
        let (lock, cvar) = &*self.shared;
        let _dropped = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if state.done {
                Some(cmd)
            } else {
                state.commands.push_back(cmd);
                cvar.notify_one();
                None
            }
        };
    }

    fn pop_event(&self) -> Option<WorkerEvent> {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .pop_front()
    }

    /// Signals the worker to stop without blocking. Drops any superseded queued commands
    /// (including boxed `MicRenderSource` / `MicDecoder`) outside the mutex.
    fn begin_stop(&self) {
        let (lock, cvar) = &*self.shared;
        let _cleared = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if state.done {
                VecDeque::new()
            } else {
                let old = std::mem::take(&mut state.commands);
                state.commands.push_back(WorkerCommand::Shutdown);
                cvar.notify_one();
                old
            }
        };
    }

    fn take_join(&mut self) -> Option<(SharedWorkerState, JoinHandle<()>)> {
        self.begin_stop();
        self.thread
            .take()
            .map(|handle| (Arc::clone(&self.shared), handle))
    }
}

impl Drop for MicWorker {
    fn drop(&mut self) {
        self.begin_stop();
    }
}

/// Joins the blocking mic worker up to [`WORKER_STOP_WAIT`], returning whether it exited cleanly.
/// Must run off Tokio / UI event loops.
fn join_mic_worker(shared: SharedWorkerState, handle: JoinHandle<()>) -> bool {
    let (lock, cvar) = &*shared;
    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let (guard, _) = cvar
        .wait_timeout_while(guard, WORKER_STOP_WAIT, |state| !state.done)
        .unwrap_or_else(PoisonError::into_inner);
    let finished = guard.done;
    drop(guard);
    if finished {
        let _ = handle.join();
    }
    finished
}

fn run_worker(
    backend: Arc<dyn VirtualMicBackend>,
    setting: Option<Arc<MicSession>>,
    shared: SharedWorkerState,
    wake: SenderWake,
) {
    let mut handle: Option<(u64, Box<dyn VirtualMicHandle>)> = None;
    let (lock, cvar) = &*shared;
    loop {
        let cmd = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while state.commands.is_empty() {
                state = cvar.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.commands.pop_front().expect("non-empty queue")
        };
        let event = match cmd {
            WorkerCommand::Probe { generation } => {
                let availability = backend.probe().availability;
                Some(WorkerEvent::Probed {
                    generation,
                    availability,
                })
            }
            WorkerCommand::OpenAndArm { generation, source } => {
                if let Some((_, old)) = handle.take() {
                    old.close();
                }
                let result = match backend.open(source) {
                    Ok(new_handle) => match new_handle.set_active(true) {
                        Ok(()) => {
                            handle = Some((generation, new_handle));
                            Ok(())
                        }
                        Err(err) => {
                            new_handle.close();
                            Err(err)
                        }
                    },
                    Err(err) => Err(err),
                };
                Some(WorkerEvent::OpenedAndArmed { generation, result })
            }
            WorkerCommand::SetArmed { generation, armed } => {
                let result = match handle.as_ref() {
                    Some((_, h)) => h.set_active(armed),
                    None if !armed => Ok(()),
                    None => Err(VirtualMicError::OpenFailed),
                };
                Some(WorkerEvent::Armed {
                    generation,
                    armed,
                    result,
                })
            }
            WorkerCommand::Close {
                generation,
                only_if_gen,
            } => {
                let should_close = match (only_if_gen, handle.as_ref()) {
                    (None, Some(_)) => true,
                    (Some(target), Some((open_gen, _))) => *open_gen == target,
                    _ => false,
                };
                if should_close {
                    if let Some((_, old)) = handle.take() {
                        old.close();
                    }
                }
                Some(WorkerEvent::Closed { generation })
            }
            WorkerCommand::Shutdown => {
                if let Some((_, old)) = handle.take() {
                    old.close();
                }
                if let Some(setting) = &setting {
                    setting.went_by(setting.now().turn);
                }
                break;
            }
        };
        if let Some(ev) = event {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.events.push_back(ev);
            drop(state);
            wake.wake();
        }
    }
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    state.done = true;
    cvar.notify_all();
}

/// Non-blocking feeder thread that pops `0x31` UDP packets from `MicReceiver` on `set_mic_wake`
/// and pushes them into the current `PlayoutProducer`.
struct PacketIngest {
    state: Arc<(Mutex<IngestState>, Condvar)>,
    malformed: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

struct IngestState {
    running: bool,
    woken: bool,
    accepting: bool,
    allow_10ms: bool,
    producer: Option<PlayoutProducer>,
}

impl PacketIngest {
    fn spawn(
        mut receiver: MicReceiver,
        wake_session: SenderWake,
    ) -> (Self, Arc<dyn Fn() + Send + Sync>) {
        let state = Arc::new((
            Mutex::new(IngestState {
                running: true,
                woken: false,
                accepting: false,
                allow_10ms: true,
                producer: None,
            }),
            Condvar::new(),
        ));
        let malformed = Arc::new(AtomicU64::new(0));
        let wake_state = Arc::clone(&state);
        let wake_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let (lock, cvar) = &*wake_state;
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            guard.woken = true;
            cvar.notify_one();
        });
        let thread_state = Arc::clone(&state);
        let thread_malformed = Arc::clone(&malformed);
        let thread = thread::Builder::new()
            .name("rdx-mic-ingest".into())
            .spawn(move || {
                let (lock, cvar) = &*thread_state;
                loop {
                    {
                        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        while guard.running && !guard.woken {
                            guard = cvar.wait(guard).unwrap_or_else(PoisonError::into_inner);
                        }
                        if !guard.running {
                            break;
                        }
                        guard.woken = false;
                    }
                    let mut saw_malformed = false;
                    while let Some(packet) = receiver.pop() {
                        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        if !guard.running {
                            return;
                        }
                        if !guard.accepting {
                            continue;
                        }
                        let allow_10ms = guard.allow_10ms;
                        if let Some(producer) = guard.producer.as_mut() {
                            if !producer.push_encoded(
                                packet.as_bytes(),
                                allow_10ms,
                                packet.arrival_us,
                            ) {
                                thread_malformed.fetch_add(1, Ordering::AcqRel);
                                saw_malformed = true;
                            }
                        }
                    }
                    if saw_malformed {
                        wake_session.wake();
                    }
                }
            })
            .ok();
        (
            Self {
                state,
                malformed,
                thread,
            },
            wake_fn,
        )
    }

    fn set_producer(&self, producer: Option<PlayoutProducer>, accepting: bool, allow_10ms: bool) {
        let (lock, cvar) = &*self.state;
        let _old = {
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let old = std::mem::replace(&mut guard.producer, producer);
            guard.accepting = accepting;
            guard.allow_10ms = allow_10ms;
            guard.woken = true;
            cvar.notify_one();
            old
        };
    }

    fn set_accepting(&self, accepting: bool, reset_dedup: bool, allow_10ms: bool) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.accepting = accepting;
        guard.allow_10ms = allow_10ms;
        if reset_dedup {
            if let Some(producer) = guard.producer.as_mut() {
                producer.reset_dedup();
            }
        }
        guard.woken = true;
        cvar.notify_one();
    }

    fn malformed_count(&self) -> u64 {
        self.malformed.load(Ordering::Acquire)
    }

    /// Signals the ingest thread to stop without blocking and drops the producer outside the lock.
    fn begin_stop(&self) {
        let (lock, cvar) = &*self.state;
        let _old = {
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            guard.running = false;
            guard.accepting = false;
            let old = guard.producer.take();
            cvar.notify_one();
            old
        };
    }

    fn take_join(&mut self) -> Option<JoinHandle<()>> {
        self.begin_stop();
        self.thread.take()
    }
}

impl Drop for PacketIngest {
    fn drop(&mut self) {
        self.begin_stop();
    }
}

/// Actions emitted by [`DirectMic`] for `direct_session::Loop` to apply synchronously on its
/// non-blocking turn (enabling/disabling UDP `0x31` acceptance, updating host viewing notice,
/// and queuing outbound `0x8d` `MIC_STATE`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MicStep {
    /// Desired `HostController::set_takes_mic` state (`Some(bool)` on transitions).
    pub(crate) takes_mic: Option<bool>,
    /// Desired host active-mic viewing notice state (`Some(bool)` on transitions).
    pub(crate) notice_active: Option<bool>,
    /// Encoded `0x8d` `MIC_STATE` message to send on the reliable `control` lane.
    pub(crate) state_message: Option<MicState>,
}

/// Reverse viewer-to-host microphone state machine for one Direct v2 session.
pub(crate) struct DirectMic {
    setting: Option<Arc<MicSession>>,
    is_lan: bool,
    worker: MicWorker,
    ingest: Option<PacketIngest>,
    control: Option<PlayoutControl>,
    watchdog: RejectionWatchdog,
    generation: u64,
    handle_open: bool,
    /// Pending open/arm waiting for worker confirmation.
    pending_open: Option<u64>,
    pending_arm: Option<(u64, bool)>,
    pending_close_turn: Option<(u64, u64)>,
    driver_ready: Option<bool>,
    viewer_wants_active: bool,
    faulted: bool,
    host_allows: bool,
    current_state: Option<MicHostState>,
    last_sent_state: Option<MicState>,
    takes_mic: bool,
    notice_active: bool,
    stopped: bool,
}

impl DirectMic {
    /// Creates the reverse-mic state machine for a Direct v2 session that settled `microphone`.
    /// Immediately dispatches a non-blocking `probe()` on the blocking worker so the host sends
    /// initial `MIC_STATE::Ready` or `MIC_STATE::DriverMissing` (with `takes_mic` kept false).
    pub(crate) fn start(
        backend: Arc<dyn VirtualMicBackend>,
        setting: Option<MicSession>,
        receiver: Option<MicReceiver>,
        wake: SenderWake,
        is_lan: bool,
    ) -> (Self, Option<Arc<dyn Fn() + Send + Sync>>) {
        let setting = setting.map(Arc::new);
        let host_allows = setting.as_ref().is_none_or(|s| s.now().allows);
        let worker = MicWorker::spawn(backend, setting.clone(), wake.clone());
        let (ingest, mic_wake) = match receiver {
            Some(rx) => {
                let (ingest, wake_fn) = PacketIngest::spawn(rx, wake);
                (Some(ingest), Some(wake_fn))
            }
            None => (None, None),
        };
        let mut mic = Self {
            setting,
            is_lan,
            worker,
            ingest,
            control: None,
            watchdog: RejectionWatchdog::new(),
            generation: 1,
            handle_open: false,
            pending_open: None,
            pending_arm: None,
            pending_close_turn: None,
            driver_ready: None,
            viewer_wants_active: false,
            faulted: false,
            host_allows,
            current_state: None,
            last_sent_state: None,
            takes_mic: false,
            notice_active: false,
            stopped: false,
        };
        if !host_allows {
            mic.current_state = Some(MicHostState::HostOff);
            if let Some(s) = &mic.setting {
                s.went_by(s.now().turn);
            }
        } else if mic.worker.is_done() {
            mic.faulted = true;
            mic.current_state = Some(MicHostState::DriverError);
        } else {
            mic.worker.send(WorkerCommand::Probe {
                generation: mic.generation,
            });
        }
        (mic, mic_wake)
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn current_rejections(&self) -> u64 {
        let decoded_rejected = self.control.as_ref().map_or(0, PlayoutControl::rejected);
        let malformed = self
            .ingest
            .as_ref()
            .map_or(0, PacketIngest::malformed_count);
        decoded_rejected.saturating_add(malformed)
    }

    fn desired_wire_state(&self) -> Option<MicState> {
        let state = self.current_state?;
        let accepts_10ms = cfg!(feature = "direct-audio")
            && matches!(
                state,
                MicHostState::Ready | MicHostState::Active | MicHostState::Paused
            );
        Some(MicState {
            state,
            flags: MicStateFlags { accepts_10ms },
        })
    }

    /// Handles a validated viewer `0x49` `MIC_REQUEST`. Never blocks.
    pub(crate) fn on_request(&mut self, request: MicRequest, now: Instant) -> MicStep {
        let mut step = MicStep::default();
        if self.stopped {
            return step;
        }
        match request.state {
            MicRequestState::Off => {
                self.viewer_wants_active = false;
                self.faulted = false;
                self.pending_open = None;
                self.disarm_keep_published(&mut step);
                self.current_state = if !self.host_allows {
                    Some(MicHostState::HostOff)
                } else {
                    match self.driver_ready {
                        Some(true) => Some(MicHostState::Ready),
                        Some(false) => Some(MicHostState::DriverMissing),
                        None => None,
                    }
                };
            }
            MicRequestState::Active | MicRequestState::PushToTalk => {
                self.viewer_wants_active = true;
                if !self.host_allows {
                    self.disarm_and_close(None, &mut step);
                    self.current_state = Some(MicHostState::HostOff);
                } else if self.faulted {
                    self.current_state = Some(MicHostState::DriverError);
                } else if self.handle_open {
                    if !self.takes_mic && !matches!(self.pending_arm, Some((_, true))) {
                        let gen = self.next_generation();
                        self.pending_arm = Some((gen, true));
                        self.worker.send(WorkerCommand::SetArmed {
                            generation: gen,
                            armed: true,
                        });
                    }
                } else if self.driver_ready == Some(false) {
                    // Re-probe off-thread in case the driver was installed mid-session.
                    let gen = self.next_generation();
                    self.worker.send(WorkerCommand::Probe { generation: gen });
                    self.current_state = Some(MicHostState::DriverMissing);
                } else if self.pending_open.is_none() {
                    self.begin_open(now, &mut step);
                }
            }
        }
        self.emit_pending_state(&mut step);
        step
    }

    fn begin_open(&mut self, _now: Instant, step: &mut MicStep) {
        match create_playout(self.is_lan) {
            Ok((producer, control, source)) => {
                if let Some(ingest) = &self.ingest {
                    ingest.set_producer(Some(producer), false, true);
                }
                self.control = Some(control);
                self.watchdog.reset(self.current_rejections());
                let gen = self.next_generation();
                self.pending_open = Some(gen);
                self.pending_arm = None;
                self.worker.send(WorkerCommand::OpenAndArm {
                    generation: gen,
                    source,
                });
            }
            Err(_) => {
                self.faulted = true;
                self.current_state = Some(MicHostState::DriverError);
                self.set_takes_mic(false, step);
                self.set_notice_active(false, step);
            }
        }
    }

    /// Disarms audio transmission and flushes buffers immediately while keeping Device A
    /// published for low-latency PTT / mute toggle within the same session.
    fn disarm_keep_published(&mut self, step: &mut MicStep) {
        self.set_takes_mic(false, step);
        self.set_notice_active(false, step);
        if let Some(ingest) = &self.ingest {
            ingest.set_accepting(false, false, true);
        }
        if let Some(control) = &self.control {
            control.set_active(false);
            control.flush();
        }
        if self.handle_open {
            let gen = self.next_generation();
            self.pending_arm = Some((gen, false));
            self.worker.send(WorkerCommand::SetArmed {
                generation: gen,
                armed: false,
            });
        }
    }

    /// Immediately stops `takes_mic`, zeroes & flushes playout, clears active-mic notice, and
    /// schedules full handle teardown (`Close`) on the blocking worker.
    fn disarm_and_close(&mut self, setting_turn: Option<u64>, step: &mut MicStep) {
        self.set_takes_mic(false, step);
        self.set_notice_active(false, step);
        self.pending_open = None;
        self.pending_arm = None;
        if let Some(ingest) = &self.ingest {
            ingest.set_producer(None, false, true);
        }
        if let Some(control) = &self.control {
            control.set_active(false);
            control.flush();
        }
        self.control = None;
        if self.handle_open || setting_turn.is_some() {
            self.handle_open = false;
            if self.worker.is_done() {
                if let Some(turn) = setting_turn {
                    if let Some(setting) = &self.setting {
                        setting.went_by(turn);
                    }
                }
            } else {
                let gen = self.next_generation();
                if let Some(turn) = setting_turn {
                    self.pending_close_turn = Some((gen, turn));
                }
                self.worker.send(WorkerCommand::Close {
                    generation: gen,
                    only_if_gen: None,
                });
            }
        }
    }

    fn set_takes_mic(&mut self, takes: bool, step: &mut MicStep) {
        if self.takes_mic != takes {
            self.takes_mic = takes;
            step.takes_mic = Some(takes);
        }
    }

    fn set_notice_active(&mut self, active: bool, step: &mut MicStep) {
        if self.notice_active != active {
            self.notice_active = active;
            step.notice_active = Some(active);
        }
    }

    fn emit_pending_state(&mut self, step: &mut MicStep) {
        if let Some(desired) = self.desired_wire_state() {
            if self.last_sent_state != Some(desired) {
                step.state_message = Some(desired);
            }
        }
    }

    /// Records that `state` was accepted by the session's `control` lane.
    pub(crate) fn note_state_sent(&mut self, state: MicState) {
        self.last_sent_state = Some(state);
    }

    /// Called when the current Direct UDP attempt ends mid-session: immediately disarms & flushes
    /// so stale packets cannot play, while keeping session teardown clean.
    pub(crate) fn on_attempt_ended(&mut self) -> MicStep {
        let mut step = MicStep::default();
        if self.stopped {
            return step;
        }
        if self.takes_mic || self.pending_open.is_some() {
            self.pending_open = None;
            self.disarm_keep_published(&mut step);
            if self.viewer_wants_active && self.host_allows && !self.faulted {
                self.current_state = Some(MicHostState::Paused);
            }
        }
        self.emit_pending_state(&mut step);
        step
    }

    /// Polls `host-mic.json`, completed blocking worker events, and the 10-rejected-frames-in-1 s
    /// watchdog. Never blocks.
    pub(crate) fn poll(&mut self, now: Instant) -> MicStep {
        let mut step = MicStep::default();
        if self.stopped {
            return step;
        }
        // 1. Follow `host-mic.json` dynamically (narrowing tears down immediately before `went_by`).
        if let Some(setting) = &self.setting {
            let turn = setting.now();
            if turn.allows != self.host_allows {
                self.host_allows = turn.allows;
                if !turn.allows {
                    self.viewer_wants_active = false;
                    self.disarm_and_close(Some(turn.turn), &mut step);
                    self.current_state = Some(MicHostState::HostOff);
                } else {
                    self.pending_close_turn = None;
                    setting.went_by(turn.turn);
                    self.faulted = false;
                    let gen = self.next_generation();
                    self.worker.send(WorkerCommand::Probe { generation: gen });
                }
            } else if !turn.allows && self.pending_close_turn.is_none() {
                setting.went_by(turn.turn);
            }
        }

        // 2. Drain non-blocking worker events.
        while let Some(event) = self.worker.pop_event() {
            match event {
                WorkerEvent::Probed {
                    generation,
                    availability,
                } => {
                    if generation != self.generation || !self.host_allows {
                        continue;
                    }
                    let ready = availability == VirtualMicAvailability::Ready;
                    self.driver_ready = Some(ready);
                    if ready {
                        if self.viewer_wants_active
                            && !self.faulted
                            && !self.handle_open
                            && self.pending_open.is_none()
                        {
                            self.begin_open(now, &mut step);
                        } else if !self.takes_mic {
                            self.current_state = Some(MicHostState::Ready);
                        }
                    } else {
                        self.current_state = Some(MicHostState::DriverMissing);
                        self.set_takes_mic(false, &mut step);
                        self.set_notice_active(false, &mut step);
                    }
                }
                WorkerEvent::OpenedAndArmed { generation, result } => {
                    if self.pending_open != Some(generation) {
                        // Superseded by Off / on_attempt_ended / HostOff: only enqueue a
                        // generation-scoped Close when no newer open is pending or live so a
                        // stale event can never close a newer handle.
                        if result.is_ok() && self.pending_open.is_none() && !self.handle_open {
                            let close_gen = self.next_generation();
                            self.worker.send(WorkerCommand::Close {
                                generation: close_gen,
                                only_if_gen: Some(generation),
                            });
                        }
                        continue;
                    }
                    self.pending_open = None;
                    match result {
                        Ok(()) if self.host_allows && self.viewer_wants_active && !self.faulted => {
                            self.handle_open = true;
                            self.driver_ready = Some(true);
                            if let Some(control) = &self.control {
                                control.set_active(true);
                            }
                            if let Some(ingest) = &self.ingest {
                                ingest.set_accepting(true, true, true);
                            }
                            self.watchdog.reset(self.current_rejections());
                            self.set_takes_mic(true, &mut step);
                            self.set_notice_active(true, &mut step);
                            self.current_state = Some(MicHostState::Active);
                        }
                        Ok(()) => {
                            self.handle_open = true;
                            if !self.host_allows {
                                self.disarm_and_close(None, &mut step);
                                self.current_state = Some(MicHostState::HostOff);
                            } else {
                                self.disarm_keep_published(&mut step);
                                self.current_state = Some(MicHostState::Ready);
                            }
                        }
                        Err(VirtualMicError::DriverMissing | VirtualMicError::NotVerified) => {
                            self.driver_ready = Some(false);
                            self.disarm_and_close(None, &mut step);
                            self.current_state = Some(MicHostState::DriverMissing);
                        }
                        Err(_) => {
                            self.faulted = true;
                            self.disarm_and_close(None, &mut step);
                            self.current_state = Some(MicHostState::DriverError);
                        }
                    }
                }
                WorkerEvent::Armed {
                    generation,
                    armed,
                    result,
                } => {
                    if self.pending_arm != Some((generation, armed)) {
                        continue;
                    }
                    self.pending_arm = None;
                    if armed {
                        match result {
                            Ok(()) if self.host_allows && self.viewer_wants_active => {
                                if let Some(control) = &self.control {
                                    control.set_active(true);
                                }
                                if let Some(ingest) = &self.ingest {
                                    ingest.set_accepting(true, true, true);
                                }
                                self.watchdog.reset(self.current_rejections());
                                self.set_takes_mic(true, &mut step);
                                self.set_notice_active(true, &mut step);
                                self.current_state = Some(MicHostState::Active);
                            }
                            Ok(()) => {
                                self.disarm_keep_published(&mut step);
                            }
                            Err(_) => {
                                self.faulted = true;
                                self.disarm_and_close(None, &mut step);
                                self.current_state = Some(MicHostState::DriverError);
                            }
                        }
                    }
                }
                WorkerEvent::Closed { generation } => {
                    if let Some((close_gen, turn)) = self.pending_close_turn {
                        if generation == close_gen {
                            self.pending_close_turn = None;
                            if let Some(setting) = &self.setting {
                                setting.went_by(turn);
                            }
                        }
                    }
                }
            }
        }

        // 3. 10-rejected-frames-in-1 s watchdog while actively accepting mic audio.
        if self.takes_mic && self.watchdog.observe(now, self.current_rejections()) {
            self.faulted = true;
            self.disarm_and_close(None, &mut step);
            self.current_state = Some(MicHostState::DriverError);
        }

        self.emit_pending_state(&mut step);
        step
    }

    /// Returns whether a background worker operation or state reply is pending so `direct_session`
    /// keeps a short poll cap until settled.
    pub(crate) fn is_busy(&self) -> bool {
        self.pending_open.is_some()
            || self.pending_arm.is_some()
            || self.pending_close_turn.is_some()
            || self.takes_mic
            || self
                .desired_wire_state()
                .is_some_and(|desired| self.last_sent_state != Some(desired))
    }

    /// Non-blocking immediate cutoff on session end, Tailscale revocation, `LanHostingOff`, or
    /// shutdown: disables `takes_mic`, zeroes & flushes `MicBuffer`, clears host viewing notice,
    /// and signals the ingest and virtual-mic worker threads to stop without blocking Tokio.
    pub(crate) fn begin_stop(&mut self) -> MicStep {
        let mut step = MicStep::default();
        if self.stopped {
            return step;
        }
        self.stopped = true;
        self.pending_open = None;
        self.pending_arm = None;
        self.pending_close_turn = None;
        self.handle_open = false;
        self.set_takes_mic(false, &mut step);
        self.set_notice_active(false, &mut step);
        if let Some(ingest) = &self.ingest {
            ingest.begin_stop();
        }
        if let Some(control) = self.control.take() {
            control.set_active(false);
            control.flush();
        }
        self.worker.begin_stop();
        if self.worker.is_done() {
            if let Some(setting) = &self.setting {
                setting.went_by(setting.now().turn);
            }
        }
        step
    }

    /// Completes background teardown off the Tokio runtime via `spawn_blocking` after
    /// [`begin_stop`](Self::begin_stop) has already cut off media and signaling.
    pub(crate) async fn finish(&mut self) {
        let _ = self.begin_stop();
        let ingest_thread = self.ingest.as_mut().and_then(PacketIngest::take_join);
        let worker_join = self.worker.take_join();
        let setting = self.setting.take();
        if ingest_thread.is_some() || worker_join.is_some() {
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(handle) = ingest_thread {
                    let _ = handle.join();
                }
                let worker_finished = match worker_join {
                    Some((shared, handle)) => join_mic_worker(shared, handle),
                    None => true,
                };
                if worker_finished {
                    if let Some(setting) = setting {
                        setting.went_by(setting.now().turn);
                    }
                }
            })
            .await;
        } else if let Some(setting) = setting {
            setting.went_by(setting.now().turn);
        }
    }

    #[cfg(test)]
    fn stop_and_join(&mut self) -> MicStep {
        let step = self.begin_stop();
        if let Some(handle) = self.ingest.as_mut().and_then(PacketIngest::take_join) {
            let _ = handle.join();
        }
        let worker_finished = match self.worker.take_join() {
            Some((shared, handle)) => join_mic_worker(shared, handle),
            None => true,
        };
        if worker_finished {
            if let Some(setting) = self.setting.take() {
                setting.went_by(setting.now().turn);
            }
        }
        step
    }
}

impl Drop for DirectMic {
    fn drop(&mut self) {
        let _ = self.begin_stop();
    }
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
const DRIVER_UNKNOWN: u8 = 0;
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
const DRIVER_READY: u8 = 1;
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
const DRIVER_MISSING: u8 = 2;

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
fn wire_mic_state(state: MicHostState) -> MicState {
    let accepts_10ms = matches!(
        state,
        MicHostState::Ready | MicHostState::Active | MicHostState::Paused
    );
    MicState {
        state,
        flags: MicStateFlags { accepts_10ms },
    }
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
fn flush_guest_control(control_slot: &Mutex<Option<PlayoutControl>>) {
    let ctrl = control_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(ctrl) = ctrl {
        ctrl.set_active(false);
        ctrl.flush();
    }
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
fn clear_guest_playout(
    control_slot: &Mutex<Option<PlayoutControl>>,
    producer_slot: &Mutex<Option<PlayoutProducer>>,
) {
    let old_ctrl = control_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let old_prod = producer_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(ctrl) = old_ctrl {
        ctrl.set_active(false);
        ctrl.flush();
    }
    drop(old_prod);
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
fn set_guest_playout(
    control_slot: &Mutex<Option<PlayoutControl>>,
    producer_slot: &Mutex<Option<PlayoutProducer>>,
    control: PlayoutControl,
    producer: PlayoutProducer,
) {
    let old_prod = producer_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(producer);
    let old_ctrl = control_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(control);
    drop(old_prod);
    drop(old_ctrl);
}

/// Guest Link & Web Connect reverse-microphone sink (`rdx_guest_link::MicSink`) backed by the
/// exact same [`VirtualMicBackend`], `MicBuffer`, [`RejectionWatchdog`], `host-mic.json`
/// [`MicSession`], and host active-mic viewing notice as Direct v2 sessions.
#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
pub(crate) struct GuestMicSink {
    shared: Arc<(Mutex<GuestWorkerState>, Condvar)>,
    control: Arc<Mutex<Option<PlayoutControl>>>,
    producer: Arc<Mutex<Option<PlayoutProducer>>>,
    malformed: Arc<AtomicU64>,
    accepting: Arc<AtomicBool>,
    driver_ready: Arc<AtomicU8>,
    notice: Arc<dyn Fn(bool) + Send + Sync>,
    setting: Arc<MicSession>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
enum GuestCmd {
    Request(MicRequest),
    End,
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
struct GuestWorkerState {
    commands: VecDeque<GuestCmd>,
    check_watchdog: bool,
    ending: bool,
    done: bool,
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
impl GuestMicSink {
    fn start(
        backend: Arc<dyn VirtualMicBackend>,
        setting: MicSession,
        notice: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> (Self, tokio::sync::mpsc::Receiver<MicState>) {
        let (state_tx, state_rx) = tokio::sync::mpsc::channel(64);
        let shared = Arc::new((
            Mutex::new(GuestWorkerState {
                commands: VecDeque::new(),
                check_watchdog: false,
                ending: false,
                done: false,
            }),
            Condvar::new(),
        ));
        let control = Arc::new(Mutex::new(None));
        let producer = Arc::new(Mutex::new(None));
        let malformed = Arc::new(AtomicU64::new(0));
        let accepting = Arc::new(AtomicBool::new(false));
        let driver_ready = Arc::new(AtomicU8::new(DRIVER_UNKNOWN));
        let setting = Arc::new(setting);

        let w_shared = Arc::clone(&shared);
        let w_control = Arc::clone(&control);
        let w_producer = Arc::clone(&producer);
        let w_malformed = Arc::clone(&malformed);
        let w_accepting = Arc::clone(&accepting);
        let w_driver_ready = Arc::clone(&driver_ready);
        let w_notice = Arc::clone(&notice);
        let w_setting = Arc::clone(&setting);

        let thread = thread::Builder::new()
            .name("rdx-guest-mic-worker".into())
            .spawn(move || {
                run_guest_worker(
                    backend,
                    w_setting,
                    w_shared,
                    w_control,
                    w_producer,
                    w_malformed,
                    w_accepting,
                    w_driver_ready,
                    w_notice,
                    state_tx,
                );
            })
            .ok();
        if thread.is_none() {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.ending = true;
            state.done = true;
            cvar.notify_all();
            setting.went_by(setting.now().turn);
        }

        let sink = Self {
            shared,
            control,
            producer,
            malformed,
            accepting,
            driver_ready,
            notice,
            setting,
            thread,
        };
        (sink, state_rx)
    }

    /// Creates a `MicFeed` with async `MicState` updates for Web Connect or an opt-in
    /// `--input --mic` Guest Link. Never blocks the caller's session task.
    pub(crate) fn feed(
        backend: Arc<dyn VirtualMicBackend>,
        setting: MicSession,
        notice: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> rdx_guest_link::MicFeed {
        let (sink, state_rx) = Self::start(backend, setting, notice);
        rdx_guest_link::MicFeed::with_states(Box::new(sink), state_rx)
    }

    /// Strictly non-blocking teardown (safe to invoke from `rdx-guest-link`'s Tokio runtime in
    /// `MicSink::end()` and `Drop`). Clears audio acceptance, notice, and playout immediately
    /// and signals the background worker to close the handle and mark `MicSession::went_by`.
    fn shutdown(&mut self) {
        self.accepting.store(false, Ordering::Release);
        (self.notice)(false);
        clear_guest_playout(&self.control, &self.producer);
        let (already_done, cleared) = {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.ending = true;
            if state.done {
                (true, VecDeque::new())
            } else {
                let old = std::mem::take(&mut state.commands);
                state.commands.push_back(GuestCmd::End);
                cvar.notify_all();
                (false, old)
            }
        };
        drop(cleared);
        // Detach so Tokio is never blocked waiting on an OS audio driver close; `run_guest_worker`
        // holds its own `Arc<MicSession>` until `handle.close()` finishes and marks `went_by`.
        let _ = self.thread.take();
        if already_done {
            self.setting.went_by(self.setting.now().turn);
        }
    }

    fn disarm_local(&self) {
        self.accepting.store(false, Ordering::Release);
        (self.notice)(false);
        flush_guest_control(&self.control);
    }

    fn enqueue(&self, cmd: GuestCmd) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.done {
            state.commands.push_back(cmd);
            cvar.notify_one();
        }
    }

    fn note_malformed(&self) {
        self.malformed.fetch_add(1, Ordering::AcqRel);
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.done {
            state.check_watchdog = true;
            cvar.notify_one();
        }
    }
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
impl rdx_guest_link::MicSink for GuestMicSink {
    fn on_request(&mut self, request: MicRequest) -> Option<MicState> {
        if !self.setting.now().allows {
            self.disarm_local();
            self.enqueue(GuestCmd::Request(MicRequest {
                state: MicRequestState::Off,
                flags: request.flags,
            }));
            return Some(wire_mic_state(MicHostState::HostOff));
        }
        let immediate = if request.state == MicRequestState::Off {
            self.disarm_local();
            // Return the non-Active state immediately so `rdx-guest-link` clears `mic_active` and
            // `lane.set_takes_mic(false)` synchronously without waiting on the worker thread.
            match self.driver_ready.load(Ordering::Acquire) {
                DRIVER_READY => Some(wire_mic_state(MicHostState::Ready)),
                DRIVER_MISSING => Some(wire_mic_state(MicHostState::DriverMissing)),
                _ => None,
            }
        } else {
            None
        };
        self.enqueue(GuestCmd::Request(request));
        immediate
    }

    fn on_audio(&mut self, audio: rdx_guest_link::MicAudio) {
        if !self.accepting.load(Ordering::Acquire) {
            return;
        }
        let codec = match audio.codec {
            CODEC_OPUS_MONO_20MS => MicCodec::OpusMono20ms,
            CODEC_OPUS_MONO_10MS => MicCodec::OpusMono10ms,
            _ => {
                self.note_malformed();
                return;
            }
        };
        let body = AudioBody {
            seq: audio.seq,
            capture_us: audio.capture_us.min(i64::MAX as u64) as i64,
            flags: Flags {
                reset: audio.reset,
                pause: audio.pause,
                point: BodyPoint::Full,
            },
            primary: &audio.opus,
            redundant: &[],
        };
        let accepted = {
            let mut slot = self.producer.lock().unwrap_or_else(PoisonError::into_inner);
            match slot.as_mut() {
                Some(producer) => producer.push_body(&body, codec, rdx_direct_media::now_us()),
                None => true,
            }
        };
        if !accepted {
            self.note_malformed();
        }
    }

    fn end(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
impl Drop for GuestMicSink {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(
    feature = "guest-links",
    feature = "direct-audio",
    not(target_os = "windows")
))]
#[allow(clippy::too_many_arguments)]
fn run_guest_worker(
    backend: Arc<dyn VirtualMicBackend>,
    setting: Arc<MicSession>,
    shared: Arc<(Mutex<GuestWorkerState>, Condvar)>,
    control_slot: Arc<Mutex<Option<PlayoutControl>>>,
    producer_slot: Arc<Mutex<Option<PlayoutProducer>>>,
    malformed: Arc<AtomicU64>,
    accepting: Arc<AtomicBool>,
    driver_ready_flag: Arc<AtomicU8>,
    notice: Arc<dyn Fn(bool) + Send + Sync>,
    state_tx: tokio::sync::mpsc::Sender<MicState>,
) {
    let mut handle: Option<Box<dyn VirtualMicHandle>> = None;
    let mut watchdog = RejectionWatchdog::new();
    let mut faulted = false;
    let mut host_allows = setting.now().allows;
    let set_driver_ready = |ready: bool| -> bool {
        driver_ready_flag.store(
            if ready { DRIVER_READY } else { DRIVER_MISSING },
            Ordering::Release,
        );
        ready
    };
    let mut driver_ready =
        set_driver_ready(backend.probe().availability == VirtualMicAvailability::Ready);

    let teardown_handle = |handle: &mut Option<Box<dyn VirtualMicHandle>>| {
        accepting.store(false, Ordering::Release);
        notice(false);
        clear_guest_playout(&control_slot, &producer_slot);
        if let Some(old) = handle.take() {
            old.close();
        }
    };

    let (lock, cvar) = &*shared;
    let mut last_sent: Option<MicState> = None;
    let mut send_state = |state: MicHostState| {
        let msg = wire_mic_state(state);
        if last_sent == Some(msg) {
            return;
        }
        let mut pending = msg;
        loop {
            match state_tx.try_send(pending) {
                Ok(()) => {
                    last_sent = Some(msg);
                    return;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                    pending = returned;
                    let ending = {
                        let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        if guard.ending {
                            true
                        } else {
                            let (guard, _) = cvar
                                .wait_timeout_while(guard, Duration::from_millis(5), |s| !s.ending)
                                .unwrap_or_else(PoisonError::into_inner);
                            guard.ending
                        }
                    };
                    if ending {
                        return;
                    }
                }
            }
        }
    };

    if !host_allows {
        setting.went_by(setting.now().turn);
        send_state(MicHostState::HostOff);
    } else if driver_ready {
        send_state(MicHostState::Ready);
    } else {
        send_state(MicHostState::DriverMissing);
    }

    let total_rejected = || -> u64 {
        let ctrl_rej = control_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or(0, PlayoutControl::rejected);
        ctrl_rej.saturating_add(malformed.load(Ordering::Acquire))
    };

    let has_newer_cancel = || -> bool {
        let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.ending
            || guard.commands.iter().any(|cmd| {
                matches!(
                    cmd,
                    GuestCmd::End
                        | GuestCmd::Request(MicRequest {
                            state: MicRequestState::Off,
                            ..
                        })
                )
            })
    };

    loop {
        let cmd = {
            let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let (mut guard, _) = cvar
                .wait_timeout_while(guard, GUEST_WORKER_POLL, |s| {
                    s.commands.is_empty() && !s.check_watchdog
                })
                .unwrap_or_else(PoisonError::into_inner);
            guard.check_watchdog = false;
            guard.commands.pop_front()
        };

        // Check `host-mic.json` dynamically on every turn.
        let turn = setting.now();
        if turn.allows != host_allows {
            host_allows = turn.allows;
            if !host_allows {
                teardown_handle(&mut handle);
                setting.went_by(turn.turn);
                send_state(MicHostState::HostOff);
            } else {
                faulted = false;
                setting.went_by(turn.turn);
                driver_ready =
                    set_driver_ready(backend.probe().availability == VirtualMicAvailability::Ready);
                send_state(if driver_ready {
                    MicHostState::Ready
                } else {
                    MicHostState::DriverMissing
                });
            }
        } else if !host_allows {
            setting.went_by(turn.turn);
        }

        // Check 10-rejected-frames-in-1 s watchdog while actively streaming.
        if accepting.load(Ordering::Acquire) && watchdog.observe(Instant::now(), total_rejected()) {
            faulted = true;
            teardown_handle(&mut handle);
            send_state(MicHostState::DriverError);
        }

        match cmd {
            None => continue,
            Some(GuestCmd::End) => {
                teardown_handle(&mut handle);
                setting.went_by(setting.now().turn);
                break;
            }
            Some(GuestCmd::Request(request)) => match request.state {
                MicRequestState::Off => {
                    faulted = false;
                    accepting.store(false, Ordering::Release);
                    notice(false);
                    flush_guest_control(&control_slot);
                    if let Some(h) = handle.as_ref() {
                        let _ = h.set_active(false);
                    }
                    send_state(if !host_allows {
                        MicHostState::HostOff
                    } else if driver_ready {
                        MicHostState::Ready
                    } else {
                        MicHostState::DriverMissing
                    });
                }
                MicRequestState::Active | MicRequestState::PushToTalk => {
                    if !host_allows {
                        send_state(MicHostState::HostOff);
                        continue;
                    }
                    if faulted {
                        send_state(MicHostState::DriverError);
                        continue;
                    }
                    if handle.is_none() {
                        if !driver_ready {
                            driver_ready = set_driver_ready(
                                backend.probe().availability == VirtualMicAvailability::Ready,
                            );
                            if !driver_ready {
                                send_state(MicHostState::DriverMissing);
                                continue;
                            }
                        }
                        let Ok((producer, control, source)) = create_playout(false) else {
                            faulted = true;
                            send_state(MicHostState::DriverError);
                            continue;
                        };
                        match backend.open(source) {
                            Ok(new_handle) => {
                                handle = Some(new_handle);
                                set_guest_playout(&control_slot, &producer_slot, control, producer);
                            }
                            Err(VirtualMicError::DriverMissing | VirtualMicError::NotVerified) => {
                                driver_ready = set_driver_ready(false);
                                send_state(MicHostState::DriverMissing);
                                continue;
                            }
                            Err(_) => {
                                faulted = true;
                                send_state(MicHostState::DriverError);
                                continue;
                            }
                        }
                    }

                    // Re-check `host-mic.json` and queued Off/End after blocking `open()`.
                    let post_open = setting.now();
                    if !post_open.allows {
                        host_allows = false;
                        teardown_handle(&mut handle);
                        setting.went_by(post_open.turn);
                        send_state(MicHostState::HostOff);
                        continue;
                    }
                    if has_newer_cancel() {
                        continue;
                    }

                    if let Some(h) = handle.as_ref() {
                        match h.set_active(true) {
                            Ok(()) => {
                                // Re-check `host-mic.json` and queued Off/End after blocking
                                // `set_active(true)` before enabling acceptance/notice/Active.
                                let post_arm = setting.now();
                                if !post_arm.allows {
                                    host_allows = false;
                                    teardown_handle(&mut handle);
                                    setting.went_by(post_arm.turn);
                                    send_state(MicHostState::HostOff);
                                    continue;
                                }
                                if has_newer_cancel() {
                                    let _ = h.set_active(false);
                                    continue;
                                }
                                if let Some(producer) = producer_slot
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .as_mut()
                                {
                                    producer.reset_dedup();
                                }
                                let ctrl = control_slot
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .clone();
                                if let Some(ctrl) = ctrl {
                                    ctrl.set_active(true);
                                }
                                watchdog.reset(total_rejected());
                                accepting.store(true, Ordering::Release);
                                notice(true);
                                send_state(MicHostState::Active);
                            }
                            Err(_) => {
                                faulted = true;
                                teardown_handle(&mut handle);
                                send_state(MicHostState::DriverError);
                            }
                        }
                    }
                }
            },
        }
    }

    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    state.done = true;
    cvar.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mic_setting::Allowing;
    use crate::virtual_mic::{VirtualMicKind, VirtualMicProbe, VirtualMicTelemetry};
    use rdx_input::mic::MicRequestFlags;
    use std::sync::atomic::AtomicUsize;

    struct FakeBackend {
        availability: Mutex<VirtualMicAvailability>,
        open_result: Mutex<Result<(), VirtualMicError>>,
        set_active_result: Mutex<Result<(), VirtualMicError>>,
        opens: AtomicUsize,
        closes: AtomicUsize,
        armed_events: Mutex<Vec<bool>>,
        open_gates: Mutex<VecDeque<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        close_gates: Mutex<VecDeque<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        handles: Mutex<Vec<Arc<AtomicBool>>>,
        sources: Mutex<Vec<Arc<Mutex<Option<MicRenderSource>>>>>,
    }

    impl FakeBackend {
        fn new(availability: VirtualMicAvailability) -> Arc<Self> {
            Arc::new(Self {
                availability: Mutex::new(availability),
                open_result: Mutex::new(Ok(())),
                set_active_result: Mutex::new(Ok(())),
                opens: AtomicUsize::new(0),
                closes: AtomicUsize::new(0),
                armed_events: Mutex::new(Vec::new()),
                open_gates: Mutex::new(VecDeque::new()),
                close_gates: Mutex::new(VecDeque::new()),
                handles: Mutex::new(Vec::new()),
                sources: Mutex::new(Vec::new()),
            })
        }

        fn push_open_gate(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            self.open_gates
                .lock()
                .unwrap()
                .push_back((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        #[allow(dead_code)]
        fn push_close_gate(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            self.close_gates
                .lock()
                .unwrap()
                .push_back((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        fn handle_closed(&self, index: usize) -> bool {
            self.handles.lock().unwrap()[index].load(Ordering::Acquire)
        }

        #[cfg(all(
            feature = "guest-links",
            feature = "direct-audio",
            not(target_os = "windows")
        ))]
        fn render_handle(&self, index: usize, out: &mut [f32], output_time_us: i64) {
            let slot = Arc::clone(&self.sources.lock().unwrap()[index]);
            let mut guard = slot.lock().unwrap();
            if let Some(source) = guard.as_mut() {
                source.render_into(out, output_time_us);
            }
        }
    }

    struct FakeHandle {
        backend: Arc<FakeBackend>,
        closed: Arc<AtomicBool>,
        source: Arc<Mutex<Option<MicRenderSource>>>,
    }

    impl FakeHandle {
        fn finish_close(&self) {
            if !self.closed.swap(true, Ordering::AcqRel) {
                let dropped = self.source.lock().unwrap().take();
                drop(dropped);
                let gate = self.backend.close_gates.lock().unwrap().pop_front();
                if let Some((entered_tx, release_rx)) = gate {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                self.backend.closes.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    impl VirtualMicHandle for FakeHandle {
        fn set_active(&self, active: bool) -> Result<(), VirtualMicError> {
            self.backend.armed_events.lock().unwrap().push(active);
            if active {
                (*self.backend.set_active_result.lock().unwrap())?;
            }
            Ok(())
        }

        fn sink_telemetry(&self) -> VirtualMicTelemetry {
            VirtualMicTelemetry::default()
        }

        fn close(self: Box<Self>) {
            self.finish_close();
        }
    }

    impl Drop for FakeHandle {
        fn drop(&mut self) {
            self.finish_close();
        }
    }

    impl VirtualMicBackend for Arc<FakeBackend> {
        fn probe(&self) -> VirtualMicProbe {
            VirtualMicProbe {
                availability: *self.availability.lock().unwrap(),
                kind: VirtualMicKind::Stub,
                driver_version: Some("1.0.0".into()),
            }
        }

        fn open(
            &self,
            source: MicRenderSource,
        ) -> Result<Box<dyn VirtualMicHandle>, VirtualMicError> {
            self.opens.fetch_add(1, Ordering::AcqRel);
            let gate = self.open_gates.lock().unwrap().pop_front();
            if let Some((entered_tx, release_rx)) = gate {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            (*self.open_result.lock().unwrap())?;
            let closed = Arc::new(AtomicBool::new(false));
            let source_slot = Arc::new(Mutex::new(Some(source)));
            self.handles.lock().unwrap().push(Arc::clone(&closed));
            self.sources.lock().unwrap().push(Arc::clone(&source_slot));
            Ok(Box::new(FakeHandle {
                backend: Arc::clone(self),
                closed,
                source: source_slot,
            }))
        }
    }

    fn poll_until_state(mic: &mut DirectMic) -> MicStep {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut combined = MicStep::default();
        while Instant::now() < deadline {
            let step = mic.poll(Instant::now());
            if step.takes_mic.is_some() {
                combined.takes_mic = step.takes_mic;
            }
            if step.notice_active.is_some() {
                combined.notice_active = step.notice_active;
            }
            if let Some(state) = step.state_message {
                mic.note_state_sent(state);
                combined.state_message = Some(state);
                return combined;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for MicState transition");
    }

    #[test]
    fn watchdog_trips_at_ten_rejections_within_one_second_and_expires_old_events() {
        let mut wd = RejectionWatchdog::new();
        let t0 = Instant::now();
        // 9 rejections within 1 s do not trip.
        for i in 0..9 {
            assert!(!wd.record_delta(t0 + Duration::from_millis(i * 100), 1));
        }
        // Advance past 1 s from the first event so old events expire before adding 1 more.
        assert!(!wd.record_delta(t0 + Duration::from_millis(1_050), 1));
        // Now push 10 within 500 ms -> trips immediately.
        assert!(wd.record_delta(t0 + Duration::from_millis(1_200), 10));
    }

    #[test]
    fn missing_driver_emits_driver_missing_with_takes_mic_false() {
        let backend = FakeBackend::new(VirtualMicAvailability::NotInstalled);
        let allowing = Allowing::new();
        allowing.set_allows(true);
        let (mut mic, _) = DirectMic::start(
            Arc::new(Arc::clone(&backend)),
            Some(allowing.open()),
            None,
            SenderWake::default(),
            true,
        );
        let step = poll_until_state(&mut mic);
        assert_eq!(
            step.state_message.map(|s| s.state),
            Some(MicHostState::DriverMissing)
        );
        assert_eq!(step.takes_mic, None);
        assert_eq!(backend.opens.load(Ordering::Acquire), 0);
        let _ = mic.stop_and_join();
    }

    #[test]
    fn active_off_active_reuses_handle_and_host_mic_off_tears_down_synchronously() {
        let backend = FakeBackend::new(VirtualMicAvailability::Ready);
        let allowing = Allowing::new();
        allowing.set_allows(true);
        let session = allowing.open();
        let (mut mic, _) = DirectMic::start(
            Arc::new(Arc::clone(&backend)),
            Some(session),
            None,
            SenderWake::default(),
            true,
        );
        let initial = poll_until_state(&mut mic);
        assert_eq!(
            initial.state_message.map(|s| s.state),
            Some(MicHostState::Ready)
        );

        // Request Active -> opens handle, arms it, enables takes_mic and active-mic notice.
        let _ = mic.on_request(
            MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            },
            Instant::now(),
        );
        let active = poll_until_state(&mut mic);
        assert_eq!(
            active.state_message.map(|s| s.state),
            Some(MicHostState::Active)
        );
        assert_eq!(active.takes_mic, Some(true));
        assert_eq!(active.notice_active, Some(true));
        assert_eq!(backend.opens.load(Ordering::Acquire), 1);

        // Request Off -> disarms while keeping Device A open, disables takes_mic & notice.
        let off = mic.on_request(
            MicRequest {
                state: MicRequestState::Off,
                flags: MicRequestFlags::default(),
            },
            Instant::now(),
        );
        assert_eq!(off.takes_mic, Some(false));
        assert_eq!(off.notice_active, Some(false));
        assert_eq!(
            off.state_message.map(|s| s.state),
            Some(MicHostState::Ready)
        );
        mic.note_state_sent(off.state_message.unwrap());
        assert_eq!(backend.closes.load(Ordering::Acquire), 0);

        // Re-request PushToTalk -> re-arms the same handle without re-opening.
        let _ = mic.on_request(
            MicRequest {
                state: MicRequestState::PushToTalk,
                flags: MicRequestFlags::default(),
            },
            Instant::now(),
        );
        let ptt = poll_until_state(&mut mic);
        assert_eq!(
            ptt.state_message.map(|s| s.state),
            Some(MicHostState::Active)
        );
        assert_eq!(ptt.takes_mic, Some(true));
        assert_eq!(ptt.notice_active, Some(true));
        assert_eq!(backend.opens.load(Ordering::Acquire), 1);

        // Toggle host-mic.json OFF -> immediately disables takes_mic & notice, emits HostOff,
        // closes handle, and reports went_by so Allowing::word() transitions to HostMic::Off.
        allowing.set_allows(false);
        assert_eq!(allowing.word(), rdx_session::access::HostMic::On);
        let host_off = poll_until_state(&mut mic);
        assert_eq!(host_off.takes_mic, Some(false));
        assert_eq!(host_off.notice_active, Some(false));
        assert_eq!(
            host_off.state_message.map(|s| s.state),
            Some(MicHostState::HostOff)
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while allowing.word() != rdx_session::access::HostMic::Off && Instant::now() < deadline {
            let _ = mic.poll(Instant::now());
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(allowing.word(), rdx_session::access::HostMic::Off);
        assert_eq!(backend.closes.load(Ordering::Acquire), 1);
    }

    #[test]
    fn rapid_active_off_active_and_attempt_ended_preserve_live_handle() {
        let active_req = MicRequest {
            state: MicRequestState::Active,
            flags: MicRequestFlags::default(),
        };
        let off_req = MicRequest {
            state: MicRequestState::Off,
            flags: MicRequestFlags::default(),
        };

        // Case 1: Active (H1 in flight) -> Off -> Active (H2 queued) must keep H2 alive.
        {
            let backend = FakeBackend::new(VirtualMicAvailability::Ready);
            let allowing = Allowing::new();
            allowing.set_allows(true);
            let (mut mic, _) = DirectMic::start(
                Arc::new(Arc::clone(&backend)),
                Some(allowing.open()),
                None,
                SenderWake::default(),
                true,
            );
            assert_eq!(
                poll_until_state(&mut mic).state_message.map(|s| s.state),
                Some(MicHostState::Ready)
            );

            let (h1_entered, h1_release) = backend.push_open_gate();
            let _ = mic.on_request(active_req, Instant::now());
            h1_entered
                .recv_timeout(Duration::from_secs(2))
                .expect("H1 open started");

            let _ = mic.on_request(off_req, Instant::now());
            let _ = mic.on_request(active_req, Instant::now());
            let _ = h1_release.send(());

            let active = poll_until_state(&mut mic);
            assert_eq!(
                active.state_message.map(|s| s.state),
                Some(MicHostState::Active)
            );
            assert_eq!(active.takes_mic, Some(true));
            assert_eq!(active.notice_active, Some(true));

            // Allow any follow-up worker command queued by `poll()` to run.
            for _ in 0..10 {
                let _ = mic.poll(Instant::now());
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(backend.opens.load(Ordering::Acquire), 2);
            assert_eq!(
                backend.closes.load(Ordering::Acquire),
                1,
                "stale OpenedAndArmed(g1) must not enqueue a Close that kills live H2"
            );
            assert!(backend.handle_closed(0), "superseded H1 must be closed");
            assert!(!backend.handle_closed(1), "live H2 must remain open");
        }

        // Case 2: Active (H1 in flight) -> on_attempt_ended -> Active (H2) must keep H2 alive.
        {
            let backend = FakeBackend::new(VirtualMicAvailability::Ready);
            let allowing = Allowing::new();
            allowing.set_allows(true);
            let (mut mic, _) = DirectMic::start(
                Arc::new(Arc::clone(&backend)),
                Some(allowing.open()),
                None,
                SenderWake::default(),
                true,
            );
            assert_eq!(
                poll_until_state(&mut mic).state_message.map(|s| s.state),
                Some(MicHostState::Ready)
            );

            let (h1_entered, h1_release) = backend.push_open_gate();
            let _ = mic.on_request(active_req, Instant::now());
            h1_entered
                .recv_timeout(Duration::from_secs(2))
                .expect("H1 open started");

            let paused = mic.on_attempt_ended();
            if let Some(st) = paused.state_message {
                mic.note_state_sent(st);
            }
            let _ = mic.on_request(active_req, Instant::now());
            let _ = h1_release.send(());

            let active = poll_until_state(&mut mic);
            assert_eq!(
                active.state_message.map(|s| s.state),
                Some(MicHostState::Active)
            );
            for _ in 0..10 {
                let _ = mic.poll(Instant::now());
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(backend.opens.load(Ordering::Acquire), 2);
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
            assert!(backend.handle_closed(0));
            assert!(!backend.handle_closed(1));
        }

        // Case 3: Active (H1 in flight) -> Off (no follow-up Active) must close stale H1.
        {
            let backend = FakeBackend::new(VirtualMicAvailability::Ready);
            let allowing = Allowing::new();
            allowing.set_allows(true);
            let (mut mic, _) = DirectMic::start(
                Arc::new(Arc::clone(&backend)),
                Some(allowing.open()),
                None,
                SenderWake::default(),
                true,
            );
            assert_eq!(
                poll_until_state(&mut mic).state_message.map(|s| s.state),
                Some(MicHostState::Ready)
            );

            let (h1_entered, h1_release) = backend.push_open_gate();
            let _ = mic.on_request(active_req, Instant::now());
            h1_entered
                .recv_timeout(Duration::from_secs(2))
                .expect("H1 open started");

            let _ = mic.on_request(off_req, Instant::now());
            let _ = h1_release.send(());

            let deadline = Instant::now() + Duration::from_secs(2);
            while backend.closes.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
                let _ = mic.poll(Instant::now());
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(backend.opens.load(Ordering::Acquire), 1);
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
            assert!(backend.handle_closed(0));
        }
    }

    #[cfg(all(
        feature = "guest-links",
        feature = "direct-audio",
        not(target_os = "windows")
    ))]
    async fn next_guest_state(rx: &mut tokio::sync::mpsc::Receiver<MicState>) -> MicHostState {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for GuestMicSink state")
            .expect("GuestMicSink state channel closed")
            .state
    }

    #[cfg(all(
        feature = "guest-links",
        feature = "direct-audio",
        not(target_os = "windows")
    ))]
    #[tokio::test(flavor = "current_thread")]
    async fn guest_mic_host_off_during_open_never_activates_and_off_and_end_do_not_block() {
        use rdx_guest_link::MicSink;

        let backend = FakeBackend::new(VirtualMicAvailability::Ready);
        let allowing = Allowing::new();
        allowing.set_allows(true);
        let notice_log = Arc::new(Mutex::new(Vec::<bool>::new()));
        let log_clone = Arc::clone(&notice_log);
        let (mut sink, mut state_rx) = GuestMicSink::start(
            Arc::new(Arc::clone(&backend)),
            allowing.open(),
            Arc::new(move |active| log_clone.lock().unwrap().push(active)),
        );
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);

        // 1. Flip `host-mic.json` OFF while `backend.open()` is blocking -> must never emit
        // Active, must never call `notice(true)`, must close the handle, and must emit HostOff.
        let (open_entered, release_open) = backend.push_open_gate();
        assert_eq!(
            sink.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            }),
            None
        );
        open_entered
            .recv_timeout(Duration::from_secs(2))
            .expect("guest worker entered open");
        allowing.set_allows(false);
        let _ = release_open.send(());

        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::HostOff);
        assert!(
            !notice_log.lock().unwrap().contains(&true),
            "notice must never flip true when host-mic turned off during open"
        );
        assert_eq!(backend.closes.load(Ordering::Acquire), 1);
        assert_eq!(allowing.word(), rdx_session::access::HostMic::Off);

        // 2. Re-enable host-mic, activate, then send Off -> `on_request(Off)` must immediately
        // return `Some(Ready)` (clearing `takes_mic` synchronously in `rdx-guest-link`).
        allowing.set_allows(true);
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);
        assert_eq!(
            sink.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            }),
            None
        );
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Active);
        assert_eq!(notice_log.lock().unwrap().last().copied(), Some(true));

        let immediate = sink
            .on_request(MicRequest {
                state: MicRequestState::Off,
                flags: MicRequestFlags::default(),
            })
            .expect("on_request(Off) must reply immediately so share.rs clears takes_mic");
        assert_eq!(immediate.state, MicHostState::Ready);
        assert_eq!(notice_log.lock().unwrap().last().copied(), Some(false));
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);

        // 3. Re-activate, hold `close()`, and call `MicSink::end()` -> must return immediately
        // without blocking Tokio while the worker closes in the background.
        let _ = sink.on_request(MicRequest {
            state: MicRequestState::Active,
            flags: MicRequestFlags::default(),
        });
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Active);

        let (close_entered, release_close) = backend.push_close_gate();
        let end_started = Instant::now();
        sink.end();
        assert!(
            end_started.elapsed() < Duration::from_millis(200),
            "GuestMicSink::end() must not block Tokio waiting on VirtualMicHandle::close()"
        );
        assert_eq!(notice_log.lock().unwrap().last().copied(), Some(false));
        close_entered
            .recv_timeout(Duration::from_secs(2))
            .expect("background worker started close");
        let _ = release_close.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        while backend.closes.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(backend.closes.load(Ordering::Acquire), 2);
    }

    #[cfg(all(
        feature = "guest-links",
        feature = "direct-audio",
        not(target_os = "windows")
    ))]
    #[tokio::test(flavor = "current_thread")]
    async fn guest_mic_set_active_error_clears_playout_and_rt_opus_rejections_trip_watchdog() {
        use rdx_guest_link::{MicAudio, MicSink};

        // Case 1: `set_active(true)` error clears `control` & `producer` slots and closes handle.
        {
            let backend = FakeBackend::new(VirtualMicAvailability::Ready);
            *backend.set_active_result.lock().unwrap() = Err(VirtualMicError::IoFailed);
            let allowing = Allowing::new();
            allowing.set_allows(true);
            let (mut sink, mut state_rx) = GuestMicSink::start(
                Arc::new(Arc::clone(&backend)),
                allowing.open(),
                Arc::new(|_| {}),
            );
            assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);

            let _ = sink.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            });
            assert_eq!(
                next_guest_state(&mut state_rx).await,
                MicHostState::DriverError
            );
            assert!(sink.control.lock().unwrap().is_none());
            assert!(sink.producer.lock().unwrap().is_none());
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
            sink.end();
        }

        // Case 2: Malformed `on_audio` payload lengths (oversized / empty) trip the 10-in-1s
        // watchdog into `DriverError`.
        {
            let backend = FakeBackend::new(VirtualMicAvailability::Ready);
            let allowing = Allowing::new();
            allowing.set_allows(true);
            let (mut sink, mut state_rx) = GuestMicSink::start(
                Arc::new(Arc::clone(&backend)),
                allowing.open(),
                Arc::new(|_| {}),
            );
            assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);
            let _ = sink.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            });
            assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Active);

            for seq in 0u32..10 {
                sink.on_audio(MicAudio {
                    seq,
                    capture_us: u64::from(seq) * 20_000,
                    codec: CODEC_OPUS_MONO_20MS,
                    reset: false,
                    pause: false,
                    opus: vec![0xaa; PRIMARY_MAX_LEN + 1],
                });
            }
            assert_eq!(
                next_guest_state(&mut state_rx).await,
                MicHostState::DriverError
            );
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
            sink.end();
        }

        // Case 3: Real `MicBuffer` RT Opus-decode rejection (`render_into` on corrupt Opus frames)
        // increments `control.rejected()` and trips the 10-in-1s watchdog into `DriverError`.
        {
            let backend = FakeBackend::new(VirtualMicAvailability::Ready);
            let allowing = Allowing::new();
            allowing.set_allows(true);
            let (mut sink, mut state_rx) = GuestMicSink::start(
                Arc::new(Arc::clone(&backend)),
                allowing.open(),
                Arc::new(|_| {}),
            );
            assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);
            let _ = sink.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            });
            assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Active);

            // Push 3 small 5-frame bursts of valid-framing 10 ms frames carrying corrupt Opus
            // payloads (each <= target + BURST_US so none are burst-skipped) and drive the RT
            // `MicBuffer::render_into` callback so `MicDecoder` rejects >= 10 frames and trips
            // the 1-second watchdog into `DriverError`.
            let mut pcm = [0.0f32; 480];
            let mut output_us = rdx_direct_media::now_us();
            for batch in 0u32..3 {
                for offset in 0u32..5 {
                    let seq = batch * 5 + offset;
                    sink.on_audio(MicAudio {
                        seq,
                        capture_us: u64::from(offset) * 10_000,
                        codec: CODEC_OPUS_MONO_10MS,
                        reset: offset == 0,
                        pause: false,
                        opus: vec![0xff, 0x00, 0xfe, 0x01],
                    });
                }
                for _ in 0..12 {
                    backend.render_handle(0, &mut pcm, output_us);
                    output_us += 10_000;
                }
                output_us += 1_000_000;
            }
            assert_eq!(
                next_guest_state(&mut state_rx).await,
                MicHostState::DriverError
            );
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
            sink.end();
        }
    }

    #[cfg(all(
        feature = "guest-links",
        feature = "direct-audio",
        not(target_os = "windows")
    ))]
    #[tokio::test(flavor = "current_thread")]
    async fn guest_mic_state_channel_preserves_transitions_under_burst_and_exits_on_end() {
        use rdx_guest_link::MicSink;

        let wait_armed = |backend: &FakeBackend, expected: usize| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while backend.armed_events.lock().unwrap().len() < expected {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for armed_events len {expected}"
                );
                thread::sleep(Duration::from_millis(1));
            }
        };

        // Fill all 64 slots of `state_rx` without draining (32 Active + 32 Ready), then push one
        // more Active + Off + HostOff so `send_state` genuinely hits `TrySendError::Full` and must
        // retry rather than silently drop.
        let backend = FakeBackend::new(VirtualMicAvailability::Ready);
        let allowing = Allowing::new();
        allowing.set_allows(true);
        let (mut sink, mut state_rx) = GuestMicSink::start(
            Arc::new(Arc::clone(&backend)),
            allowing.open(),
            Arc::new(|_| {}),
        );
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::Ready);

        for i in 0..32usize {
            let _ = sink.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            });
            wait_armed(&backend, i * 2 + 1);
            let _ = sink.on_request(MicRequest {
                state: MicRequestState::Off,
                flags: MicRequestFlags::default(),
            });
            wait_armed(&backend, i * 2 + 2);
        }
        // Channel is now full (64 unread states). Queue one more Active (65th state -> Full) and
        // flip host-mic off so both must wait for room and arrive intact once draining begins.
        let _ = sink.on_request(MicRequest {
            state: MicRequestState::Active,
            flags: MicRequestFlags::default(),
        });
        wait_armed(&backend, 65);
        // Wait briefly so the worker's `send_state(Active)` enters the `Full` retry path before
        // draining starts.
        thread::sleep(Duration::from_millis(15));

        let mut received = Vec::with_capacity(66);
        for _ in 0..65 {
            received.push(next_guest_state(&mut state_rx).await);
        }
        assert_eq!(received.len(), 65);
        assert_eq!(received[64], MicHostState::Active);
        allowing.set_allows(false);
        assert_eq!(next_guest_state(&mut state_rx).await, MicHostState::HostOff);
        sink.end();

        // Also verify `end()` exits the worker promptly when `state_rx` is full and never drained.
        let backend2 = FakeBackend::new(VirtualMicAvailability::Ready);
        let allowing2 = Allowing::new();
        allowing2.set_allows(true);
        let (mut sink2, mut state_rx2) = GuestMicSink::start(
            Arc::new(Arc::clone(&backend2)),
            allowing2.open(),
            Arc::new(|_| {}),
        );
        assert_eq!(next_guest_state(&mut state_rx2).await, MicHostState::Ready);
        for i in 0..32usize {
            let _ = sink2.on_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            });
            wait_armed(&backend2, i * 2 + 1);
            let _ = sink2.on_request(MicRequest {
                state: MicRequestState::Off,
                flags: MicRequestFlags::default(),
            });
            wait_armed(&backend2, i * 2 + 2);
        }
        let _ = sink2.on_request(MicRequest {
            state: MicRequestState::Active,
            flags: MicRequestFlags::default(),
        });
        wait_armed(&backend2, 65);
        let shared = Arc::clone(&sink2.shared);
        let started = Instant::now();
        sink2.end();
        assert!(started.elapsed() < Duration::from_millis(200));
        let (lock, cvar) = &*shared;
        let guard = lock.lock().unwrap();
        let (guard, _) = cvar
            .wait_timeout_while(guard, Duration::from_secs(2), |s| !s.done)
            .unwrap();
        assert!(
            guard.done,
            "worker must exit promptly when ended with full state_rx"
        );
        drop(state_rx2);
    }
}
