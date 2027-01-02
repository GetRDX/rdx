//! The viewer endpoint (§12.1): the Rust side of the C ABI (§13.2). One receive thread runs the receive loop,
//! reassembly, timers and every callback; API calls run on the caller's thread and send at once, but never call
//! back: their events are delivered by the receive thread after the call returned.

mod clock;
pub(crate) mod engine;
#[cfg(any(test, feature = "impair"))]
mod impair;
pub(crate) mod lane;
pub(crate) mod reassembly;
mod storm;

use std::collections::VecDeque;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;

use socket2::Socket;

use crate::consts::*;
use crate::fec::RsDecoder;
use crate::net::{
    self, Received, RecvBatch, RecvBatchStep, SendErrorClass, SendReport, Waiter, Waker,
};
use crate::reason::Reason;
use crate::time::now_us;
use engine::{ApiError, SealResult, SendHandle, ViewerEngine, ViewerOutput};
use lane::{LaneSender, LaneState, SendRefusal};

pub use engine::{HostTimes, MicSendError};
pub use lane::InputLanePressure;

/// The kinds an [`EventCallback`] is given (§13.2), with [`EVENT_GRANT`] for version 2.
pub const EVENT_CONTROL: u32 = engine::EVENT_CONTROL;
pub const EVENT_STATE: u32 = engine::EVENT_STATE;
pub const EVENT_INPUT: u32 = engine::EVENT_INPUT;
pub use crate::v2::EVENT_GRANT;

/// The states an [`EVENT_STATE`] carries in its low byte and [`ViewerEndpoint::state`]
/// answers with (`RDX_DM_STATE_*`), from the attempt's validation on.
pub const STATE_ACTIVE: u32 = engine::State::Active as u32;
pub const STATE_PRESENTING: u32 = engine::State::Presenting as u32;
pub const STATE_FAILED: u32 = engine::State::Failed as u32;
pub const STATE_STOPPED: u32 = engine::State::Stopped as u32;
/// The detail of an [`EVENT_INPUT`] that says the input lane is ready.
pub const INPUT_READY: u32 = engine::INPUT_READY;

/// Create flags (§13.2).
pub const WANT_INPUT_LANE: u32 = 1;
/// Harnesses only: accept loopback targets.
pub const ALLOW_LOOPBACK: u32 = 2;

/// RDX_DM_* status codes other than OK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum DmError {
    InvalidArgument = 1,
    InvalidState = 2,
    BufferTooSmall = 3,
    Empty = 4,
    Limit = 5,
    Io = 6,
    Internal = 7,
}

impl From<ApiError> for DmError {
    fn from(error: ApiError) -> Self {
        match error {
            ApiError::InvalidArgument => Self::InvalidArgument,
            ApiError::InvalidState => Self::InvalidState,
            ApiError::Limit => Self::Limit,
        }
    }
}

/// One delivered access unit; `data` is valid only during the callback.
#[derive(Debug, Clone, Copy)]
pub struct DmFrame<'a> {
    pub frame_id: u32,
    pub key: bool,
    pub recovery: bool,
    pub layout_gen: u16,
    /// The attempt's codec, which the answer named ([`ViewerEndpoint::codec`]).
    pub codec: crate::VideoCodec,
    pub data: &'a [u8],
    /// Host times on the viewer clock, once the clock offset is known.
    pub host_times: Option<HostTimes>,
    pub recv_first_us: i64,
    pub recv_last_us: i64,
    pub complete_us: i64,
}

/// Runs on the receive thread. Keep it short (§13.2).
pub type FrameCallback = Box<dyn FnMut(&DmFrame<'_>) + Send>;
/// (kind, detail) as in §13.2: CONTROL 1, STATE 2 (state | reason << 8), INPUT 3; on a version 2 endpoint
/// also GRANT 4 (detail 0).
pub type EventCallback = Box<dyn FnMut(u32, u32) + Send>;
/// Version 2, a session that settled `audio`: one AUDIO body as it was opened, with the
/// time its packet arrived on the viewer clock (the Direct audio design, §4.1). Runs on the
/// receive thread and never under the endpoint's lock; the bytes are valid only during the
/// call. Keep it short: it parses and queues, nothing more.
///
/// It returns its verdict on the body: true when it keeps the body table, false when the
/// body breaks it, and then the endpoint fails the attempt with `internal_error`, as for a
/// malformed body of every type (§4.1). Unit a2 fails the attempt; the viewer core's
/// callback (unit a10) answers whether `rdx_direct_audio::decode_body` took the body.
pub type AudioCallback = Box<dyn FnMut(i64, &[u8]) -> bool + Send>;

/// The fields of `rdx_dm_viewer_stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewerStats {
    pub state: u32,
    pub reason: u32,
    pub host_reason: u32,
    pub datagram_size: u32,
    pub srtt_us: u32,
    pub min_rtt_us: u32,
    pub rtt_gate_us: u32,
    pub clock_offset_us: i64,
    /// u32::MAX when unknown.
    pub clock_error_us: u32,
    pub input_srtt_us: u32,
    pub packets_received: u64,
    pub packets_rejected: u64,
    pub frames_complete: u64,
    pub frames_recovered: u64,
    pub loss_events: u64,
    pub frames_dropped_waiting: u64,
    pub recover_requests: u64,
    pub bytes_received: u64,
    pub send_errors: u64,
    pub input_items_sent: u64,
    pub input_retransmits: u64,
    pub input_acked: u64,
    pub input_lane_offs: u64,
    pub fault_onset_us: i64,
    pub terminal_us: i64,
    /// Shards received and expected since the endpoint was made, the cumulative counts that
    /// FEEDBACK carries; the viewer core reports the loss fraction from them. Rust only: the
    /// C struct `rdx_dm_viewer_stats` is unchanged. Both are 0 before the attempt has a reassembly,
    /// which the core reads as too few to judge.
    pub shards_received: u64,
    pub shards_expected: u64,
    /// AUDIO opened for the [`AudioCallback`] since the endpoint was made, and their packet
    /// bytes. Rust only, as the shard counts.
    pub audio_packets_received: u64,
    pub audio_bytes_received: u64,
    /// NACKs sent, frames a NACK brought back without a key frame, and frames lost although a
    /// NACK asked for them (§7.6). Rust only, as the shard counts.
    pub nacks_sent: u64,
    pub nack_recovered: u64,
    pub nack_expired: u64,
    /// Authenticated VIDEO / VIDEO_RETX datagrams with ECN ECT(1) or CE markings (Direct v2 RFC 9331).
    /// Rust only, as the shard counts.
    pub ecn_ect1: u64,
    pub ecn_ce: u64,
}

struct Callbacks {
    frame: FrameCallback,
    event: EventCallback,
    /// Taken from `Shared::audio` by the receive thread when the first AUDIO is delivered.
    audio: Option<AudioCallback>,
}

/// The endpoint's sockets, each connected to one address of the host.
#[derive(Default)]
struct Sockets {
    /// The attempt's own.
    main: Option<Arc<Socket>>,
    /// Version 2: one per address being probed, by the engine's name for it.
    probes: Vec<(u8, Arc<Socket>)>,
}

/// Maximum pending packets handed off from UI-thread `send_input` to `rdx-dm-viewer` for retry / impair.
const RETRY_QUEUE_MAX: usize = 64;

struct Shared {
    engine: Mutex<ViewerEngine>,
    /// Dedicated lightweight lock for `LaneSender`, shared with `ViewerEngine` so `send_input` never waits on
    /// `Shared::engine` (reassembly, FEC, or network I/O).
    lane: Arc<Mutex<LaneSender>>,
    /// Lock-free / leaf-lock packet sealer shared with `ViewerEngine`.
    send_handle: Arc<SendHandle>,
    /// Packets from UI-thread `send_input` that hit a send error, active impair, or `send_failing`, drained by
    /// `rdx-dm-viewer` so the UI thread never blocks for `SEND_RETRY_WAIT` (500 µs).
    retry_queue: Mutex<VecDeque<(Vec<u8>, Option<SendErrorClass>)>>,
    /// The deadline (`now_us` clock) the receive thread is currently sleeping until, or `i64::MIN` while awake.
    sleep_deadline: AtomicI64,
    sockets: RwLock<Sockets>,
    waiter: Waiter,
    waker: Waker,
    stop: AtomicBool,
    /// A send failed and none succeeded since (§5.16): successes are then reported too.
    send_failing: AtomicBool,
    /// The `impair` fault, once set (quality controls §14).
    #[cfg(any(test, feature = "impair"))]
    impair: Mutex<Option<impair::Impair>>,
    /// Whether `impair` was ever set, read before the mutex is taken.
    #[cfg(any(test, feature = "impair"))]
    impair_armed: AtomicBool,
    /// `enable_audio`'s callback until the receive thread takes it into its `Callbacks`. Never held while a
    /// callback runs or the engine is locked, except by `enable_audio` around the engine's own step.
    audio: Mutex<Option<AudioCallback>>,
}

fn take_output(engine: &mut ViewerEngine, deliver: bool) -> ViewerOutput {
    let mut out = ViewerOutput {
        datagrams: std::mem::take(&mut engine.out.datagrams),
        socket: engine.out.socket.take(),
        close_socket: std::mem::take(&mut engine.out.close_socket),
        open: std::mem::take(&mut engine.out.open),
        probes: std::mem::take(&mut engine.out.probes),
        adopt: engine.out.adopt.take(),
        close: std::mem::take(&mut engine.out.close),
        ..Default::default()
    };
    if deliver {
        out.events = std::mem::take(&mut engine.out.events);
        out.frames = std::mem::take(&mut engine.out.frames);
        out.audio = std::mem::take(&mut engine.out.audio);
    }
    out
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, ViewerEngine> {
        self.engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_lane(&self) -> MutexGuard<'_, LaneSender> {
        self.lane
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_impair_active_flag(&self) -> bool {
        #[cfg(any(test, feature = "impair"))]
        {
            self.impair_armed.load(Ordering::Acquire)
        }
        #[cfg(not(any(test, feature = "impair")))]
        {
            false
        }
    }

    fn has_pending_retry(&self) -> bool {
        !self
            .retry_queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    }

    fn enqueue_retry(&self, datagram: Vec<u8>, first_error: Option<SendErrorClass>) {
        let mut queue = self
            .retry_queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue.len() >= RETRY_QUEUE_MAX {
            queue.pop_front();
        }
        queue.push_back((datagram, first_error));
    }

    /// Sends one `MIC_AUDIO` (0x31) datagram without locking `Shared::engine`, using the shared
    /// atomic viewer `PnCounter` and Tier 1 send-token reserve.
    fn send_mic_audio(&self, body: &[u8]) -> Result<(), MicSendError> {
        if self.send_handle.version() != crate::DmVersion::V2 {
            return Err(MicSendError::Unsupported);
        }
        if !(crate::v2::MIC_AUDIO_BODY_MIN_LEN..=crate::v2::MIC_AUDIO_BODY_MAX_LEN)
            .contains(&body.len())
        {
            return Err(MicSendError::Malformed);
        }
        let Some(socket) = self.sockets().main.clone() else {
            return Err(MicSendError::NoSession);
        };
        let now = now_us();
        let datagram =
            match self
                .send_handle
                .seal_packet(now, crate::wire::MIC_AUDIO, body, body.len(), false)
            {
                SealResult::Sealed(datagram) => datagram,
                SealResult::RateLimited => return Err(MicSendError::RateLimited),
                SealResult::NoSession => return Err(MicSendError::NoSession),
                SealResult::PnExhausted => {
                    self.run(|engine| engine.fail_internal(now), None);
                    return Err(MicSendError::NoSession);
                }
            };
        if self.is_impair_active_flag() {
            self.enqueue_retry(datagram, None);
            self.waker.wake();
            return Ok(());
        }
        match net::send_viewer(&socket, &datagram) {
            Ok(()) => Ok(()),
            Err(SendErrorClass::Overflow) => Err(MicSendError::WouldBlock),
            Err(_) => Err(MicSendError::SendFailed),
        }
    }

    /// Sends one `INPUT` datagram from the caller's thread without ever waiting for `SEND_RETRY_WAIT` (500 µs)
    /// or locking `Shared::engine`. Returns `true` when the packet was handed off to `retry_queue` and the
    /// receive thread must be woken.
    fn send_input_datagram(&self, datagram: Vec<u8>) -> bool {
        if self.is_impair_active_flag() || self.send_failing.load(Ordering::Acquire) {
            self.enqueue_retry(datagram, None);
            return true;
        }
        let Some(socket) = self.sockets().main.clone() else {
            self.enqueue_retry(datagram, None);
            return true;
        };
        match net::send_viewer(&socket, &datagram) {
            Ok(()) => false,
            Err(first_err) => {
                self.enqueue_retry(datagram, Some(first_err));
                true
            }
        }
    }

    /// Finishes retries, send reports, and impaired sends for packets queued by UI-thread `send_input`.
    fn drain_retry_queue(&self) {
        loop {
            let next = self
                .retry_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front();
            let Some((datagram, first_error)) = next else {
                break;
            };
            let Some(first) = first_error else {
                self.send(&[datagram]);
                continue;
            };
            let report = if first.is_retryable() {
                let Some(socket) = self.sockets().main.clone() else {
                    continue;
                };
                let mut pending = Some(first);
                net::send_with_retry(
                    || match pending.take() {
                        Some(err) => Err(err),
                        None => net::send_viewer(&socket, &datagram),
                    },
                    net::pause_us,
                )
            } else {
                SendReport {
                    errors: [Some(first), None],
                    delivered: false,
                }
            };
            let bytes_len = datagram.len();
            self.run(
                |engine| engine.on_send_report(now_us(), report, bytes_len),
                None,
            );
        }
    }

    /// Runs `step` under the lock and sends what it produced; events and frames stay queued for the receive
    /// thread unless `deliver` is given.
    fn run<R>(
        &self,
        step: impl FnOnce(&mut ViewerEngine) -> R,
        deliver: Option<&mut Callbacks>,
    ) -> R {
        let (value, out, pending_events) = {
            let mut engine = self.lock();
            let value = step(&mut engine);
            let out = take_output(&mut engine, deliver.is_some());
            let pending = !engine.out.events.is_empty();
            self.send_failing
                .store(engine.is_send_failing(), Ordering::Release);
            (value, out, pending)
        };
        self.handle(out, deliver);
        if pending_events {
            self.waker.wake();
        }
        value
    }

    fn sockets(&self) -> std::sync::RwLockReadGuard<'_, Sockets> {
        self.sockets
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sockets_mut(&self) -> std::sync::RwLockWriteGuard<'_, Sockets> {
        self.sockets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn handle(&self, out: ViewerOutput, deliver: Option<&mut Callbacks>) {
        for request in &out.open {
            self.open_probe(*request);
        }
        if let Some(request) = out.socket {
            self.open_main(request);
        }
        // The chosen address's socket is the attempt's before its CHALLENGE_ACK goes out.
        if let Some(slot) = out.adopt {
            self.adopt(slot);
        }
        for slot in &out.close {
            self.close_probe(*slot);
        }
        self.send(&out.datagrams);
        self.send_probes(&out.probes);
        if out.close_socket {
            // What the impair fault's link still holds, a CLOSE above all, leaves before the socket goes.
            #[cfg(any(test, feature = "impair"))]
            self.drain_impaired();
            self.retry_queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            self.waiter.watch(None);
            *self.sockets_mut() = Sockets::default();
        }
        if let Some(callbacks) = deliver {
            // Deliver audio before video callbacks so playout never stalls behind busy video decode/present.
            self.deliver_audio(out.audio, callbacks);
            for delivered in &out.frames {
                let frame = &delivered.frame;
                (callbacks.frame)(&DmFrame {
                    frame_id: frame.id,
                    key: frame.key,
                    recovery: frame.recovery,
                    layout_gen: frame.prefix.layout_gen,
                    codec: frame.prefix.codec,
                    data: &frame.blob[PREFIX_LEN..],
                    host_times: delivered.host_times,
                    recv_first_us: frame.recv_first_us,
                    recv_last_us: frame.recv_last_us,
                    complete_us: frame.complete_us,
                });
            }
            for (kind, detail) in out.events {
                (callbacks.event)(kind, detail);
            }
        }
    }

    /// Hands each AUDIO body to the audio callback, outside every lock. One it refuses fails the attempt, under
    /// the engine lock and after the call, and nothing after it is handed over.
    fn deliver_audio(&self, audio: Vec<(i64, Vec<u8>)>, callbacks: &mut Callbacks) {
        if audio.is_empty() {
            return;
        }
        if callbacks.audio.is_none() {
            callbacks.audio = self
                .audio
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        }
        // The engine opens AUDIO only once `enable_audio` has given the callback.
        let Some(on_audio) = callbacks.audio.as_mut() else {
            return;
        };
        let refused = audio
            .iter()
            .any(|(arrival, body)| !on_audio(*arrival, body));
        if refused {
            self.run(|engine| engine.audio_refused(now_us()), None);
        }
    }

    /// The attempt's socket: connected to the target and, for a version 2 attempt, reporting the local address
    /// its entry was found eligible for. It replaces the one before it.
    fn open_main(&self, request: engine::SocketRequest) {
        let opened = match request.local {
            Some(local) => net::connect_viewer_from(request.target, local, request.interface),
            None => net::connect_viewer(request.target),
        }
        .ok()
        .map(Arc::new);
        let ok = opened.is_some();
        {
            let mut sockets = self.sockets_mut();
            if let Some(old) = sockets.main.take() {
                self.waiter.unwatch(&old);
            }
            if let Some(socket) = &opened {
                self.waiter.watch_also(socket);
            }
            sockets.main = opened;
        }
        self.waker.wake();
        self.run(|engine| engine.socket_opened(now_us(), ok), None);
    }

    /// One probe socket. One that cannot be opened, or that would send from another local address than the
    /// caller named, is reported as not opened: its entry is skipped.
    fn open_probe(&self, request: engine::ProbeSocket) {
        let opened = net::connect_viewer_from(request.target, request.local, request.interface)
            .ok()
            .map(Arc::new);
        let ok = opened.is_some();
        if let Some(socket) = opened {
            self.waiter.watch_also(&socket);
            self.sockets_mut().probes.push((request.slot, socket));
            self.waker.wake();
        }
        self.run(
            |engine| engine.probe_opened(now_us(), request.slot, ok),
            None,
        );
    }

    /// The probe socket of the chosen address becomes the attempt's socket; every other one closes.
    fn adopt(&self, slot: u8) {
        let mut sockets = self.sockets_mut();
        for (other, socket) in std::mem::take(&mut sockets.probes) {
            if other == slot {
                if let Some(old) = sockets.main.replace(socket) {
                    self.waiter.unwatch(&old);
                }
            } else {
                self.waiter.unwatch(&socket);
            }
        }
    }

    fn close_probe(&self, slot: u8) {
        let mut sockets = self.sockets_mut();
        sockets.probes.retain(|(other, socket)| {
            let keeps = *other != slot;
            if !keeps {
                self.waiter.unwatch(socket);
            }
            keeps
        });
    }

    /// Probe datagrams, each on its own socket; the engine judges a send that failed (`on_probe_report`).
    fn send_probes(&self, probes: &[(u8, Vec<u8>)]) {
        for (slot, datagram) in probes {
            let socket = self
                .sockets()
                .probes
                .iter()
                .find(|(other, _)| other == slot)
                .map(|(_, socket)| socket.clone());
            let Some(socket) = socket else {
                continue;
            };
            let report =
                net::send_with_retry(|| net::send_viewer(&socket, datagram), net::pause_us);
            if report != net::SendReport::ok() {
                self.run(
                    |engine| engine.on_probe_report(now_us(), *slot, report),
                    None,
                );
            }
        }
    }

    fn send(&self, datagrams: &[Vec<u8>]) {
        if datagrams.is_empty() {
            return;
        }
        #[cfg(any(test, feature = "impair"))]
        if self.impair_send(now_us(), datagrams) {
            return;
        }
        self.send_to_socket(datagrams);
    }

    /// Writes datagrams to the attempt's socket.
    fn send_to_socket(&self, datagrams: &[Vec<u8>]) {
        let Some(socket) = self.sockets().main.clone() else {
            return;
        };
        for datagram in datagrams {
            let report =
                net::send_with_retry(|| net::send_viewer(&socket, datagram), net::pause_us);
            if report != net::SendReport::ok() || self.send_failing.load(Ordering::Acquire) {
                let bytes_len = datagram.len();
                self.run(
                    |engine| engine.on_send_report(now_us(), report, bytes_len),
                    None,
                );
            }
        }
    }
}

/// Cloneable handle for the viewer's audio capture thread to seal and send `MIC_AUDIO` (0x31)
/// datagrams without acquiring `Mutex<ViewerEngine>`.
#[derive(Clone)]
pub struct MicSendHandle {
    shared: Arc<Shared>,
}

const _: () = {
    const fn holds<T: Send + Sync>() {}
    holds::<MicSendHandle>()
};

impl MicSendHandle {
    /// True when this is a Direct v2 endpoint with an active seal and connected main socket.
    /// Never locks `Mutex<ViewerEngine>`.
    pub fn is_ready(&self) -> bool {
        self.shared.send_handle.version() == crate::DmVersion::V2
            && self.shared.send_handle.has_seal()
            && self.shared.sockets().main.is_some()
    }

    /// Seals and sends one `MIC_AUDIO` (0x31) body on the attempt's main socket without locking
    /// `Mutex<ViewerEngine>`. Shares the viewer `PnCounter` and uses the Tier 1 token reserve.
    pub fn send_mic_audio(&self, body: &[u8]) -> Result<(), MicSendError> {
        self.shared.send_mic_audio(body)
    }
}

/// The viewer endpoint. Drop stops it, joins its thread and zeroizes its keys; no callback runs after that.
///
/// Calling rules for a version 2 endpoint (a session without a WebRTC peer). Its owner, the viewer's session
/// core, must keep all of them:
///
/// - An endpoint is one attempt. A retry, and the attempt after an upgrade, is a new endpoint.
/// - Hand over the host's DM messages strictly in the order they arrived: a DM_PATHS
///   ([`crate::is_dm_paths`]) to [`Self::paths`], everything else to [`Self::control`]. The attempt's keys are
///   bound to the newest list the endpoint holds when the answer arrives, which is the list the host bound
///   its own to only if nothing was reordered.
/// - Give every new endpoint the session's newest list, with [`Self::paths`], before its answer can arrive:
///   in practice before [`Self::offer_standalone`]. An answer that finds no list fails `invalid_answer`.
/// - Do not offer while the newest list has no entry this viewer may send to. Such an attempt fails
///   `socket_error` without sending, and each accepted offer still spends one of the host's 12 offer tokens,
///   which come back one per 5 s.
/// - An attempt that ends STOPPED with `superseded`, or FAILED with `closed_by_peer` and the host's reason
///   `superseded` (`ViewerStats::host_reason`), was moved, not lost: offer again at once with a new endpoint
///   and count no failure.
/// - Call [`Self::upgraded_at`] on each new endpoint with the time the session last moved for an upgrade, so
///   the 60 s between two upgrades holds across endpoints.
/// - [`ALLOW_LOOPBACK`], and `allow_loopback` of [`crate::decode_paths`], are for harnesses. The session core
///   never passes them: they would let a host's list name loopback addresses.
/// - Never log a list's bytes or its entries' addresses. What may be shown of a path is its class
///   ([`Self::selected_path`]).
/// - Input has one lane, and its grants arrive as GRANT packets: on [`EVENT_GRANT`] call
///   [`Self::take_grant`] and give the bytes to the session's `rdx_input::viewer::Scheduler`
///   (`parse_grant`, then `granted`). Do that only between INPUT ready and the attempt's end: the scheduler
///   answers a grant with a Reset, and [`Self::send_input`] refuses it (LIMIT) while the lane is not ready,
///   after which the host never arms that epoch. A grant that waits meanwhile is replaced by a newer one,
///   and every kept one is announced, so the grant to take at INPUT ready is the one waiting then.
/// - When the attempt ends (STATE failed or stopped), call the scheduler's `revoked` before the next
///   endpoint's first grant is given to it. Nothing crosses from one attempt to the next: an ended endpoint
///   hands out no grant, holds no unacknowledged input ([`Self::take_unacked_input`] is INVALID_STATE), and
///   input the scheduler had made and not sent is the scheduler's to discard, which `revoked` does.
/// - A lane failure ends the attempt, FAILED with `input_stalled` or `input_limit`: there is no INPUT
///   fenced, no re-arm and no other lane to move to. INPUT failed is given once, as the attempt ends.
pub struct ViewerEndpoint {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl ViewerEndpoint {
    pub fn new(flags: u32, on_frame: FrameCallback, on_event: EventCallback) -> io::Result<Self> {
        Self::new_for(crate::DmVersion::V1, flags, on_frame, on_event)
    }

    /// [`Self::new`] for one Direct version, which the endpoint then speaks for as long as it
    /// lives: version 1 beside a WebRTC peer, offered with [`Self::offer`], and version 2 in a
    /// session without one, offered with [`Self::offer_standalone`]. Each call is
    /// INVALID_STATE on an endpoint of the other version, and an answer of the other version
    /// counts as `unsupported`, so no host and nobody between can move an attempt from one
    /// to the other.
    pub fn new_for(
        version: crate::DmVersion,
        flags: u32,
        on_frame: FrameCallback,
        on_event: EventCallback,
    ) -> io::Result<Self> {
        if flags & !(WANT_INPUT_LANE | ALLOW_LOOPBACK) != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown flags"));
        }
        let waiter = Waiter::new()?;
        let waker = waiter.waker();
        let (want_input, allow_loopback) =
            (flags & WANT_INPUT_LANE != 0, flags & ALLOW_LOOPBACK != 0);
        let engine = match version {
            crate::DmVersion::V1 => ViewerEngine::new(want_input, allow_loopback),
            crate::DmVersion::V2 => ViewerEngine::standalone(want_input, allow_loopback),
        };
        let lane = engine.shared_lane();
        let send_handle = engine.send_handle();
        let shared = Arc::new(Shared {
            engine: Mutex::new(engine),
            lane,
            send_handle,
            retry_queue: Mutex::new(VecDeque::new()),
            sleep_deadline: AtomicI64::new(i64::MIN),
            sockets: RwLock::new(Sockets::default()),
            waiter,
            waker,
            stop: AtomicBool::new(false),
            send_failing: AtomicBool::new(false),
            #[cfg(any(test, feature = "impair"))]
            impair: Mutex::new(None),
            #[cfg(any(test, feature = "impair"))]
            impair_armed: AtomicBool::new(false),
            audio: Mutex::new(None),
        });
        let callbacks = Callbacks {
            frame: on_frame,
            event: on_event,
            audio: None,
        };
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("rdx-dm-viewer".into())
                .spawn(move || receive_loop(shared, callbacks))?
        };
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    fn call<R>(&self, step: impl FnOnce(&mut ViewerEngine, i64) -> R) -> R {
        self.shared.run(|engine| step(engine, now_us()), None)
    }

    /// The codecs the endpoint decodes and the one its user asks for, which its offer names
    /// (§3.3); H.264 alone and Automatic unless set. Call it before the offer: INVALID_STATE
    /// once one was made, INVALID_ARGUMENT for an empty set. The host answers with one of
    /// `decoders` ([`crate::choose_codec`]), and [`Self::codec`] then says which.
    pub fn set_codecs(
        &self,
        decoders: crate::CodecSet,
        preference: crate::CodecPreference,
    ) -> Result<(), DmError> {
        self.call(|engine, _| engine.set_codecs(decoders, preference))
            .map_err(DmError::from)
    }

    /// The codec the host's answer named, which every frame of the attempt is in; None
    /// before an accepted answer.
    pub fn codec(&self) -> Option<crate::VideoCodec> {
        self.call(|engine, _| engine.codec())
    }

    /// DM_OFFER bytes toward `address`; `ice_rtt_us` 0 when unknown. Once per endpoint.
    pub fn offer(&self, address: IpAddr, ice_rtt_us: u32) -> Result<Vec<u8>, DmError> {
        let bytes = self.call(|engine, now| engine.offer(now, address, ice_rtt_us))?;
        self.shared.waker.wake();
        Ok(bytes.to_vec())
    }

    /// DM_OFFER bytes of a version 2 attempt, which names no target: the host's DM_PATHS
    /// says where to probe. `binding` is what the admitted session gives for this connection
    /// (`rdx_session::Session::direct_binding`), 32 bytes this crate does not look into;
    /// `datagram_cap` is the largest datagram the attempt may use, 1200 or 1400. Once per
    /// endpoint. The attempt's keys are bound to `binding` and to the host's address list, so
    /// a host that holds another connection's binding or another list completes no handshake.
    ///
    /// INVALID_STATE on an endpoint that was not made for version 2: an endpoint speaks one
    /// version and cannot be moved to another.
    pub fn offer_standalone(
        &self,
        binding: [u8; 32],
        datagram_cap: u16,
    ) -> Result<Vec<u8>, DmError> {
        let bytes = self.call(|engine, now| engine.offer_standalone(now, binding, datagram_cap))?;
        self.shared.waker.wake();
        Ok(bytes.to_vec())
    }

    /// A DM_PATHS exactly as received (a message for which [`crate::is_dm_paths`] is true),
    /// with one item of `eligible` per entry, in the list's order: the local address the
    /// viewer would send from when the entry may be probed (it is on-link through an
    /// interface that is no tunnel, a tailnet address, or the address signaling is
    /// connected to), None when the entry is skipped. [`crate::decode_paths`] gives the
    /// entries to decide that for. Give the endpoint the session's newest list before its
    /// answer arrives, and every later one as it arrives.
    ///
    /// From this call on the endpoint sends to no address outside this list and to no
    /// skipped entry. A probe socket that would send from another local address than the
    /// one given is not used either: the entry then counts as skipped.
    ///
    /// After the answer the endpoint probes every eligible entry and uses the cheapest
    /// that answers; with no eligible entry it sends nothing and fails with `socket_error`.
    ///
    /// By the attempt's state:
    /// - IDLE, OFFERED: the list is kept, and the answer binds the attempt's keys to it.
    /// - VALIDATING: entries the list no longer offers, that are now skipped, or that are
    ///   given another local address are no longer probed, and none is added; with none
    ///   left the attempt stops `superseded`.
    /// - ACTIVE, PRESENTING: the attempt stops `superseded` when its address is no longer
    ///   offered, is now skipped, or is given another local address than its socket sends
    ///   from; otherwise it goes on and probes the list's cheaper entries for an upgrade.
    /// - FAILED, STOPPED: INVALID_STATE; the list is for the next endpoint.
    ///
    /// A stop with `superseded` is not a failure: offer again at once, with a new endpoint.
    ///
    /// INVALID_ARGUMENT for a list outside the rules, which also fails the attempt with
    /// `invalid_answer`, and for an `eligible` that does not fit the list (another count, a
    /// local address of another family), which leaves the list in place with every entry
    /// skipped. INVALID_STATE on an endpoint that was not made for version 2.
    pub fn paths(&self, bytes: &[u8], eligible: &[Option<IpAddr>]) -> Result<(), DmError> {
        let result = self.call(|engine, now| engine.paths(now, bytes, eligible));
        self.shared.waker.wake();
        result.map_err(DmError::from)
    }

    /// [`Self::paths`] with a fuller word on each entry: the local address, and for an
    /// entry a router stands before, the interface the system routes it through
    /// ([`crate::Via`]). An entry called routed is probed like any other and used only when
    /// the host answers on it. Its socket is bound to that interface before it is
    /// connected (`IP_BOUND_IF`, `IPV6_BOUND_IF`), so nothing it sends leaves by another,
    /// whatever the routes become; where a socket cannot be bound so (every platform but
    /// Apple's), the entry counts as skipped. In the choice and in the upgrade it costs
    /// [`crate::ROUTED_PENALTY`] more than its class, so an entry of its class without a
    /// router always wins over it, and it still wins over a tailnet entry. One that never
    /// answers gets the handshake's HELLOs (at most 10) and two upgrade HELLOs, and then
    /// nothing more from this endpoint by that interface, however often a list names it
    /// ([`Self::silent_routed`]). The same address by another interface, or with no router
    /// before it, is another route. `paths` is this call with no entry routed.
    ///
    /// Only an address of a local network ([`crate::is_local_network`]) may be called
    /// routed: a word that says it of another address does not fit the list, as a wrong
    /// count does not. A word that names another interface for an entry, or one where
    /// there was none, is another route, as another local address is: the attempt on it
    /// stops `superseded`.
    pub fn paths_via(&self, bytes: &[u8], eligible: &[Option<crate::Via>]) -> Result<(), DmError> {
        let result = self.call(|engine, now| engine.paths_via(now, bytes, eligible));
        self.shared.waker.wake();
        result.map_err(DmError::from)
    }

    /// Whether a router stands between this viewer and the address the attempt chose.
    /// False before the choice.
    pub fn selected_is_routed(&self) -> bool {
        self.call(|engine, _| engine.selected_is_routed())
    }

    /// The routed routes this attempt found silent, each an address and the interface it was
    /// tried through: while it runs, those that answered no HELLO of the handshake and none
    /// of two upgrade HELLOs; once it has ended, every one it sent a HELLO to that never
    /// answered. The session's owner names none of them again, in this attempt's later
    /// lists and in later attempts, so that a viewer away from the host's site stops
    /// sending into a network that is not the host's. The addresses are the caller's own
    /// (it named them) and go to no log.
    pub fn silent_routed(&self) -> Vec<(IpAddr, u32)> {
        self.call(|engine, _| engine.silent_routed())
    }

    /// When the session last moved to a cheaper address, on [`crate::now_us`]'s clock. An
    /// endpoint is one attempt, so it learns this from its owner: tell every new endpoint
    /// the time at which an earlier one stopped with `superseded` for an upgrade. An
    /// endpoint moves again no sooner than 60 s after it. INVALID_STATE on an endpoint that
    /// was not made for version 2.
    pub fn upgraded_at(&self, at_us: i64) -> Result<(), DmError> {
        self.call(|engine, _| engine.upgraded_at(at_us))
            .map_err(DmError::from)
    }

    /// The newest GRANT body not yet taken, the 24 bytes of `rdx_input::Grant::encode`, as
    /// `rdx_input::viewer::parse_grant` reads them. Latest wins: a GRANT is kept only when
    /// its packet number exceeds that of the last one kept, so one that was overtaken on
    /// the path never replaces a newer one, and none is handed out twice. [`EVENT_GRANT`]
    /// is given for every GRANT kept, also for one that replaces a grant not yet taken.
    /// None when there is none: always on a version 1 endpoint, and from the attempt's end
    /// on.
    pub fn take_grant(&self) -> Option<[u8; 24]> {
        self.call(|engine, _| engine.take_grant())
    }

    /// Version 2: the session settled `audio`, and its AUDIO goes to `on_audio`. Before this,
    /// and on an endpoint whose session did not settle the feature, a packet of type 0x30 is
    /// dropped before AEAD like any type the endpoint does not know. A setter, so the endpoint
    /// is made as before; called once, before the first offer. INVALID_STATE on a version 1
    /// endpoint, a second time and after the offer; the callback is then dropped unused.
    ///
    /// AUDIO is opened from ACTIVE on and handed over on the receive thread, outside every
    /// lock. A body `on_audio` refuses fails the attempt with `internal_error`, and nothing
    /// after it is handed over.
    pub fn enable_audio(&self, on_audio: AudioCallback) -> Result<(), DmError> {
        let mut slot = self
            .shared
            .audio
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.shared.lock().enable_audio()?;
        *slot = Some(on_audio);
        Ok(())
    }

    /// Version 2: the session settled `ecn` (RFC 9331 L4S), so authenticated VIDEO / VIDEO_RETX
    /// ECN markings are counted and echoed in FEEDBACK. Call before the offer. Ignored on v1.
    pub fn enable_ecn(&self) {
        self.call(|engine, _| engine.enable_ecn());
    }

    /// Version 2: the session settled compact PING/PONG (~64 B keepalive with periodic full-MTU PMTUD).
    /// Call before the offer. Ignored on v1.
    pub fn enable_compact_ping(&self) {
        self.call(|engine, _| engine.enable_compact_ping());
    }

    /// Version 2: the session settled adaptive zero/low FEC on clean NACK paths. Call before the offer.
    /// Ignored on v1.
    pub fn enable_adaptive_fec(&self) {
        self.call(|engine, _| engine.enable_adaptive_fec());
    }

    /// Version 2: the session settled unpadded single/last data shards. Call before the offer. Ignored on v1.
    pub fn enable_unpadded_shards(&self) {
        self.call(|engine, _| engine.enable_unpadded_shards());
    }

    /// Version 2: the session settled 20 ms low-data Opus mode for metered/low-rate links. Call before
    /// the offer. Ignored on v1.
    pub fn enable_audio_low_data(&self) {
        self.call(|engine, _| engine.enable_audio_low_data());
    }

    /// Whether 20 ms low-data Opus mode has been negotiated for this endpoint.
    pub fn audio_low_data_enabled(&self) -> bool {
        self.call(|engine, _| engine.audio_low_data_enabled())
    }

    /// The class of the address the attempt chose, for stats and for what the person is
    /// shown. None before the choice, and always on a version 1 endpoint, whose one target
    /// comes from ICE with no class.
    pub fn selected_path(&self) -> Option<crate::PathClass> {
        self.call(|engine, _| engine.selected_path())
    }

    /// The attempt's datagram size in bytes. None while the attempt has none: a version 2
    /// attempt takes the size of the address it chooses (1400 on a private or unique-local
    /// address, 1200 on any other, and never above the offer's cap).
    pub fn datagram_size(&self) -> Option<u32> {
        Some(self.call(|engine, _| engine.datagram_size())).filter(|size| *size != 0)
    }

    /// A DM_ANSWER or DM_HOST_STATE exactly as received.
    pub fn control(&self, message: &[u8]) -> Result<(), DmError> {
        self.call(|engine, now| engine.control(now, message))
            .map_err(DmError::from)
    }

    pub fn take_control(&self) -> Option<Vec<u8>> {
        self.call(|engine, _| engine.take_control())
    }

    /// The next DM_STATE if it fits `capacity`: EMPTY when none, BUFFER_TOO_SMALL (kept) when it does not fit.
    pub fn take_control_bounded(&self, capacity: usize) -> Result<Vec<u8>, DmError> {
        self.call(|engine, _| match engine.peek_control_len() {
            Some(length) if length > capacity => Err(DmError::BufferTooSmall),
            _ => engine.take_control().ok_or(DmError::Empty),
        })
    }

    pub fn decoded(&self, frame_id: u32, _decoded_us: i64, hidden: bool) -> Result<(), DmError> {
        self.call(|engine, now| engine.decoded(now, frame_id, hidden))
            .map_err(DmError::from)
    }

    pub fn presented(
        &self,
        _frame_id: u32,
        _presented_us: i64,
        _glass_us: i64,
    ) -> Result<(), DmError> {
        self.call(|engine, now| engine.presented(now))
            .map_err(DmError::from)
    }

    pub fn decode_failed(&self, frame_id: u32) -> Result<(), DmError> {
        self.call(|engine, now| engine.decode_failed(now, frame_id))
            .map_err(DmError::from)
    }

    pub fn decode_stalled(&self) -> Result<(), DmError> {
        self.call(|engine, now| engine.decode_stalled(now))
            .map_err(DmError::from)
    }

    pub fn request_keyframe(&self, frame_id: u32, recover_reason: u32) -> Result<(), DmError> {
        self.call(|engine, now| engine.request_keyframe(now, frame_id, recover_reason))
            .map_err(DmError::from)
    }

    /// Holds the key-frame wait's limit (KEY_WAIT_TIMEOUT, 700 ms, §7.6) while `held`: the
    /// caller knows the host is switching its display, and a loss just before or during the
    /// switch must not fail the attempt `no_video` before the new display's key frame can land
    /// (the display-switch design, section 6). A hold keeps the limit from running for at most
    /// 2 s from its start, then the limit runs as usual; holding again while held changes
    /// nothing, and `false` releases it, after which a running wait goes on with the held time
    /// left out. No other timer is held. Any state; an endpoint is one attempt, so a new one
    /// starts without a hold.
    pub fn hold_key_wait(&self, held: bool) {
        self.call(|engine, now| engine.hold_key_wait(now, held));
        // A release can bring the deadline the receive thread waits for nearer.
        self.shared.waker.wake();
    }

    /// One RDXI input packet onto the lane. LIMIT while the lane is not ready, and when 64
    /// reliable packets wait unsent, which fails the lane with `input_limit`. On a version 2
    /// endpoint a lane failure fails the attempt.
    ///
    /// Never locks `Shared::engine` on the hot path and never blocks on `SEND_RETRY_WAIT` (500 µs):
    /// validation is lock-free, `LaneSender` has its own lightweight mutex, sealing uses `SendHandle`
    /// (`Arc<PacketKey>` + atomic `PnCounter`), and send errors / active impair hand off to `rdx-dm-viewer`.
    pub fn send_input(&self, packet: &[u8]) -> Result<(), DmError> {
        if crate::rdxi::input_class(packet).is_none() {
            return Err(DmError::InvalidArgument);
        }
        let now = now_us();
        let (srtt, rtt_var) = self.shared.send_handle.rtt();
        let (result, was_ready, after_deadline) = {
            let mut lane = self.shared.lock_lane();
            let was_ready = lane.state == LaneState::Ready;
            let result = lane.send(now, packet, srtt, rtt_var);
            let after_deadline = result.is_ok().then(|| lane.next_deadline()).flatten();
            (result, was_ready, after_deadline)
        };
        let body = match result {
            Ok(body) => body,
            Err(SendRefusal::Invalid) => return Err(DmError::InvalidArgument),
            Err(SendRefusal::Limit) => {
                if was_ready {
                    self.shared
                        .run(|engine| engine.lane_failed(now, Reason::InputLimit), None);
                }
                return Err(DmError::Limit);
            }
        };
        let mut wake = false;
        if let Some(body) = body {
            match self.shared.send_handle.seal_packet(
                now,
                crate::wire::INPUT,
                &body,
                body.len(),
                false,
            ) {
                SealResult::Sealed(datagram) => {
                    wake |= self.shared.send_input_datagram(datagram);
                }
                SealResult::PnExhausted => {
                    self.shared.run(|engine| engine.fail_internal(now), None);
                }
                SealResult::RateLimited | SealResult::NoSession => {}
            }
        }
        if let Some(deadline) = after_deadline {
            let sleep_until = self.shared.sleep_deadline.load(Ordering::SeqCst);
            if deadline < sleep_until {
                wake = true;
            }
        }
        if wake {
            self.shared.waker.wake();
        }
        Ok(())
    }

    /// Seals and sends one `MIC_AUDIO` (0x31) body on a Direct v2 attempt without acquiring
    /// `Mutex<ViewerEngine>`.
    pub fn send_mic_audio(&self, body: &[u8]) -> Result<(), MicSendError> {
        self.shared.send_mic_audio(body)
    }

    /// Cloneable lock-free handle for the viewer's microphone capture thread.
    pub fn mic_sender(&self) -> MicSendHandle {
        MicSendHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Snapshot of the input lane's in-flight and waiting reliable queue pressure plus current
    /// smoothed RTT. Never acquires `Shared::engine`.
    pub fn input_lane_pressure(&self) -> InputLanePressure {
        let path_srtt = self.shared.send_handle.srtt();
        let mut pressure = self.shared.lock_lane().pressure();
        if let Some(srtt) = path_srtt {
            pressure.srtt_us = srtt.max(0) as u64;
        }
        pressure
    }

    /// After INPUT FENCED: the next held item the host did not forward, for the replay on
    /// the other lane. INVALID_STATE on a version 2 endpoint, always: it has no other lane,
    /// is never fenced, and drops its unacknowledged input when its attempt ends.
    pub fn take_unacked_input(&self) -> Result<Option<(u32, Vec<u8>)>, DmError> {
        self.call(|engine, _| engine.take_unacked_input())
            .map_err(DmError::from)
    }

    /// As `take_unacked_input`, keeping the item when it does not fit `capacity`.
    pub fn take_unacked_bounded(&self, capacity: usize) -> Result<(u32, Vec<u8>), DmError> {
        self.call(|engine, _| match engine.take_unacked_input() {
            Err(error) => Err(DmError::from(error)),
            Ok(None) => Err(DmError::Empty),
            Ok(Some((order, packet))) if packet.len() > capacity => {
                engine.untake_unacked_input(order, packet);
                Err(DmError::BufferTooSmall)
            }
            Ok(Some(item)) => Ok(item),
        })
    }

    pub fn set_fault(&self, kind: u32, after_ms: u32, param: u32) -> Result<(), DmError> {
        let result = self.call(|engine, _| engine.set_fault(kind, after_ms, param));
        self.shared.waker.wake();
        result.map_err(DmError::from)
    }

    /// The `impair` fault (quality controls §14): from `after_ms` after this call on, the datagrams the
    /// attempt's socket receives and sends pass through the simulator's [`crate::sim::Link`] with the
    /// named profile (`rate8`, `ratestep`, `bursty3`; [`crate::sim::Impairment::named`] has them all), one
    /// link per direction on this endpoint's clock. A profile's own times count from that start. A second
    /// call replaces the first and drops what its links held. The version 2 probe sockets are not
    /// impaired, so a v2 attempt's handshake, and the `min_rtt_us` it measures, is that of the unimpaired path: read
    /// round trips under `relay` from a call whose `after_ms` is past the handshake.
    ///
    /// INVALID_ARGUMENT for a name that is no profile: the fault is then not set and the session is
    /// unimpaired, which the caller is told rather than left to find in its measurements.
    #[cfg(any(test, feature = "impair"))]
    pub fn set_impair(&self, after_ms: u32, profile: &str) -> Result<(), DmError> {
        self.set_impair_from(i64::from(after_ms), profile)
    }

    /// As [`Self::set_impair`], with the profile's start `start_in_ms` from this call, or, when negative, that
    /// long ago: a link made late for a profile already under way, so that a profile clocked once for a session
    /// (the viewer core's `impair:..:session`) is where its time has taken it when a later attempt starts, not
    /// at its beginning. Everything else is as for `set_impair`.
    #[cfg(any(test, feature = "impair"))]
    pub fn set_impair_from(&self, start_in_ms: i64, profile: &str) -> Result<(), DmError> {
        let impairment = crate::sim::Impairment::named(profile).ok_or(DmError::InvalidArgument)?;
        let start_us = now_us() + start_in_ms * MS;
        self.shared
            .arm_impair(impair::Impair::new(start_us, impairment));
        self.shared.waker.wake();
        Ok(())
    }

    /// Orderly stop: CLOSE and DM_STATE stopped. Idempotent.
    pub fn stop(&self, reason: Reason) {
        self.call(|engine, now| engine.stop(now, reason));
        self.shared.waker.wake();
    }

    pub fn stats(&self) -> ViewerStats {
        let engine = self.shared.lock();
        stats_of(&engine)
    }

    pub fn state(&self) -> u32 {
        self.shared.lock().state as u32
    }
}

fn clamp_u32(value: Option<i64>) -> u32 {
    value.map_or(0, |value| value.clamp(0, u32::MAX as i64) as u32)
}

fn stats_of(engine: &ViewerEngine) -> ViewerStats {
    let counters = &engine.counters;
    let reassembly = engine.reassembly();
    let lane = engine.lane();
    let (clock_offset_us, clock_error_us) =
        engine.clock().map_or((0, u32::MAX), |(offset, error)| {
            (offset, error.clamp(0, u32::MAX as i64 - 1) as u32)
        });
    ViewerStats {
        state: engine.state as u32,
        reason: engine.reason.code() as u32,
        host_reason: engine.host_reason.code() as u32,
        datagram_size: engine.datagram_size(),
        srtt_us: clamp_u32(engine.srtt_us()),
        min_rtt_us: clamp_u32(engine.min_rtt_us()),
        rtt_gate_us: clamp_u32(Some(engine.rtt_gate_us())),
        clock_offset_us,
        clock_error_us,
        input_srtt_us: clamp_u32(lane.input_srtt_us()),
        packets_received: counters.packets_received,
        packets_rejected: counters.packets_rejected,
        frames_complete: reassembly.map_or(0, |r| r.frames_complete),
        frames_recovered: reassembly.map_or(0, |r| r.frames_recovered),
        loss_events: counters.loss_events,
        frames_dropped_waiting: counters.frames_dropped_waiting,
        recover_requests: counters.recover_requests,
        bytes_received: counters.bytes_received,
        send_errors: counters.send_errors,
        input_items_sent: lane.items_sent,
        input_retransmits: lane.retransmits,
        input_acked: lane.acked,
        input_lane_offs: counters.input_lane_offs,
        fault_onset_us: engine.fault_onset_us,
        terminal_us: engine.terminal_us,
        shards_received: reassembly.map_or(0, |r| r.shards_received),
        shards_expected: reassembly.map_or(0, |r| r.shards_expected),
        audio_packets_received: counters.audio_packets,
        audio_bytes_received: counters.audio_bytes,
        nacks_sent: counters.nacks_sent,
        nack_recovered: counters.nack_recovered,
        nack_expired: counters.nack_expired,
        ecn_ect1: counters.ecn_ect1,
        ecn_ce: counters.ecn_ce,
    }
}

impl Drop for ViewerEndpoint {
    fn drop(&mut self) {
        self.shared
            .run(|engine| engine.stop(now_us(), Reason::UserStopped), None);
        self.shared.stop.store(true, Ordering::Release);
        self.shared.waker.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The longest the receive thread sleeps without re-checking its stop flag.
const MAX_WAIT_US: i64 = 50 * MS;

fn receive_loop(shared: Arc<Shared>, mut callbacks: Callbacks) {
    net::raise_thread_priority();
    #[cfg(any(test, feature = "sim"))]
    let _cpu = crate::sim::bench::ExitRecord::start();
    let mut recv_batch = RecvBatch::new(DATAGRAM_LAN as usize + 1);
    let mut buffer = vec![0u8; DATAGRAM_LAN as usize + 1];
    let mut rs_decoder = RsDecoder::new();
    while !shared.stop.load(Ordering::Acquire) {
        let deadline = shared.lock().next_timer();
        #[cfg(any(test, feature = "impair"))]
        let deadline = [deadline, shared.impair_next_due()]
            .into_iter()
            .flatten()
            .min();
        let sleep_until = deadline.unwrap_or(i64::MAX);
        shared.sleep_deadline.store(sleep_until, Ordering::SeqCst);
        // Re-check input timers and retry_queue after publishing `sleep_deadline` (SeqCst) so a concurrent
        // `send_input()` that ran before the store cannot miss a wake.
        let lane_deadline = shared.lock_lane().next_deadline();
        let has_retry = shared.has_pending_retry();
        let effective = match (deadline, lane_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let effective_until = effective.unwrap_or(i64::MAX);
        if effective_until != sleep_until {
            shared
                .sleep_deadline
                .store(effective_until, Ordering::SeqCst);
        }
        let timeout = if has_retry {
            0
        } else {
            effective.map_or(MAX_WAIT_US, |at| (at - now_us()).clamp(0, MAX_WAIT_US))
        };
        if timeout > 0 {
            shared.waiter.wait(Some(timeout));
        }
        shared.sleep_deadline.store(i64::MIN, Ordering::SeqCst);
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        shared.drain_retry_queue();
        drain_socket(&shared, &mut recv_batch, &mut rs_decoder, &mut callbacks);
        drain_probes(&shared, &mut buffer, &mut callbacks);
        #[cfg(any(test, feature = "impair"))]
        shared.release_impaired(&mut callbacks);
        shared.run(|engine| engine.on_timer(now_us()), Some(&mut callbacks));
        shared.drain_retry_queue();
    }
    #[cfg(any(test, feature = "impair"))]
    shared.drain_impaired();
}

/// The most datagrams read from one probe socket in a turn: it hears one CHALLENGE for each of its HELLOs.
const PROBE_READS: usize = 16;

/// Version 2: what reached the probe sockets. Each datagram goes to the engine with its socket's name; a socket
/// whose receive fails for good is one address less to probe, never the attempt's end.
///
/// A datagram read here can make its socket the attempt's own (the engine then takes what else was read from it
/// as the attempt's) or close it, so the list is asked again for each socket. No copy of it is made: this runs
/// on every wake of the receive thread.
fn drain_probes(shared: &Shared, buffer: &mut [u8], callbacks: &mut Callbacks) {
    let mut index = 0;
    // The lock is let go before a datagram is handled: handling one can open, adopt or close a socket.
    let probe_at = |index: usize| shared.sockets().probes.get(index).cloned();
    while let Some((slot, socket)) = probe_at(index) {
        let mut removed = false;
        for _ in 0..PROBE_READS {
            match net::receive(&socket, buffer) {
                Received::Datagram {
                    length, kernel_us, ..
                } => {
                    let now = now_us();
                    let arrival = net::arrival_time(kernel_us, now);
                    shared.run(
                        |engine| {
                            engine.on_probe_datagram(now, arrival, slot, &mut buffer[..length])
                        },
                        Some(callbacks),
                    );
                    if probe_at(index).is_none_or(|(cur, _)| cur != slot) {
                        removed = true;
                        break;
                    }
                }
                Received::Empty => break,
                Received::Oversize | Received::Temporary => {}
                Received::Failed => {
                    shared.run(
                        |engine| engine.probe_failed(now_us(), slot),
                        Some(callbacks),
                    );
                    removed = probe_at(index).is_none_or(|(cur, _)| cur != slot);
                    break;
                }
            }
        }
        if !removed {
            index += 1;
        }
    }
}

fn drain_socket(
    shared: &Shared,
    recv_batch: &mut RecvBatch,
    rs_decoder: &mut RsDecoder,
    callbacks: &mut Callbacks,
) {
    let Some(socket) = shared.sockets().main.clone() else {
        return;
    };
    let mut remaining = 256usize;
    while remaining > 0 {
        match net::receive_batch(&socket, recv_batch) {
            RecvBatchStep::Packets(count) => {
                if count == 0 {
                    break;
                }
                debug_assert!(count <= 64);
                remaining = remaining.saturating_sub(count);
                let now = now_us();
                // Pre-filter impaired datagrams outside `Shared::engine` so `impair` is never locked under `engine`.
                #[cfg(any(test, feature = "impair"))]
                let mut skipped_mask: u64 = if shared.is_impair_active_flag() {
                    let ds = shared.lock().datagram_size() as usize;
                    let mut mask = 0u64;
                    for (index, item) in recv_batch.items().iter().enumerate() {
                        if item.oversize || (ds != 0 && item.length > ds) {
                            continue;
                        }
                        if shared.impair_receive(now, recv_batch.payload(item)) {
                            mask |= 1u64 << index;
                        }
                    }
                    mask
                } else {
                    0
                };
                #[cfg(not(any(test, feature = "impair")))]
                let mut skipped_mask: u64 = 0;

                let mut index = 0usize;
                while index < count {
                    let (out, pending, socket_changed) = {
                        let mut engine = shared.lock();
                        let ds = engine.datagram_size() as usize;
                        let mut pending_fec = None;
                        while index < count {
                            let item = recv_batch.items()[index];
                            let bit = 1u64 << index;
                            index += 1;
                            if item.oversize || (skipped_mask & bit) != 0 {
                                continue;
                            }
                            if ds != 0 && item.length > ds {
                                continue;
                            }
                            let arrival = net::arrival_time(item.kernel_us, now);
                            #[cfg(any(test, feature = "sim"))]
                            crate::sim::bench::record_receive_delay(item.kernel_us, now);
                            if let Some(pending) = engine.on_datagram_async(
                                now,
                                arrival,
                                recv_batch.payload_mut(item),
                                item.ecn,
                            ) {
                                pending_fec = Some(pending);
                                // Flush any AUDIO datagrams queued later in this receive batch before
                                // dropping the lock for off-lock video RS-FEC reconstruction.
                                for audio_idx in index..count {
                                    let audio_bit = 1u64 << audio_idx;
                                    let audio_item = recv_batch.items()[audio_idx];
                                    if audio_item.oversize
                                        || (skipped_mask & audio_bit) != 0
                                        || (ds != 0 && audio_item.length > ds)
                                    {
                                        continue;
                                    }
                                    let payload = recv_batch.payload_mut(audio_item);
                                    if payload.get(1).copied() == Some(crate::wire::AUDIO) {
                                        skipped_mask |= audio_bit;
                                        let audio_arrival =
                                            net::arrival_time(audio_item.kernel_us, now);
                                        let _ = engine.on_datagram_async(
                                            now,
                                            audio_arrival,
                                            payload,
                                            audio_item.ecn,
                                        );
                                    }
                                }
                                break;
                            }
                        }
                        let out = take_output(&mut engine, true);
                        shared
                            .send_failing
                            .store(engine.is_send_failing(), Ordering::Release);
                        let socket_changed = out.socket.is_some() || out.close_socket;
                        (out, pending_fec, socket_changed)
                    };
                    shared.handle(out, Some(callbacks));
                    if let Some(mut pending) = pending {
                        // Off-lock RS-FEC reconstruction: `Shared::engine` is NOT held here.
                        let ok = pending.reconstruct(rs_decoder);
                        let (out, finish_changed) = {
                            let mut engine = shared.lock();
                            engine.finish_reconstruct(now_us(), pending, ok);
                            let out = take_output(&mut engine, true);
                            shared
                                .send_failing
                                .store(engine.is_send_failing(), Ordering::Release);
                            let changed = out.socket.is_some() || out.close_socket;
                            (out, changed)
                        };
                        shared.handle(out, Some(callbacks));
                        if finish_changed {
                            return;
                        }
                    }
                    if socket_changed {
                        return;
                    }
                }
            }
            RecvBatchStep::Empty => break,
            RecvBatchStep::Temporary => {
                remaining = remaining.saturating_sub(1);
            }
            RecvBatchStep::Failed => {
                shared.run(|engine| engine.socket_failed(now_us()), Some(callbacks));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests;
