//! A Linux X11 host's desktop sessions without a WebRTC peer (docs/direct.md §23): what the
//! host answers, and the session's state that the portable loop (`direct_session::run`) asks
//! for.
//!
//! A session runs on a media thread of its own, as on Windows, with a runtime the loop alone
//! uses. The host's one X11 desktop (`rdx-x11`), which the loop that serves connections
//! started, gives the pictures and takes the input. The session's pump, a thread of its own,
//! takes each new picture from it, scales it to the size the viewer's box and the quality
//! scale give (§23.4), and hands it to the encoder; while an attempt runs it hands the
//! viewer's input to the desktop and the desktop's input grants to the loop.
//!
//! An attempt's end retires the desktop's input link and opens a new one (§23.1): every held
//! key and button is released, what waits is dropped, and the next grant is of a higher epoch.
//!
//! Lock order: no lock here is taken while another is held, and none is held while the
//! desktop or the encoder is called.

use crate::audio_setting::SoundSession;
use crate::clipboard_session::HostClipboard;
use crate::cursor_session::HostCursor;
use crate::direct_latency::{bottleneck_notes, lines};
use crate::direct_media::{
    development_fault, log_note, DirectCapture, DirectReport, DirectSession, Picture,
};
use crate::direct_paths::Routes;
use crate::direct_session::{self, CursorPoll, Ended, Limits, PeerlessHost, Settings, Stop};
use crate::direct_sizing::Sizing;
use crate::linux_desktop::{DesktopHandle, Refused};
use crate::mic_setting::MicSession;
use rdx_direct_media::host::HostInputSink;
use rdx_host::capture_size::Size;
use rdx_host::media_primitives::sender_wait::SenderWake;
use rdx_session::lan::HostIdentity;
use rdx_session::{
    DesktopService, Features, Session, FEATURE_CURSOR, FEATURE_INPUT, FEATURE_QUALITY,
    FEATURE_VIEWPORT,
};
use rdx_x11::CursorSample;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

type Result<T> = std::result::Result<T, &'static str>;

/// Safety fallback wait on the pump when idle; active frames, grants, input, sizing, cursor mode
/// changes, and shutdown all ring [`Bell`] directly so normal frames wake immediately.
const PUMP_TICK: Duration = Duration::from_millis(50);

/// How long a session's end waits for its pump, whose turns never wait for long.
const PUMP_JOIN_LIMIT: Duration = Duration::from_secs(2);

/// How often a host stopping is looked for while a session runs on its media thread.
const STOP_POLL: Duration = Duration::from_millis(20);

/// Fallback capture rate when the desktop has not reported an output refresh rate yet.
const CAPTURE_FPS: u32 = 60;

/// Queued dm-lane packets at which the sink applies backpressure (docs/direct.md §10.4), as
/// on Windows; the lane resends what it refused.
const DM_QUEUE_LIMIT: usize = 24;
/// Larger packets are no RDXI input; they are accepted and dropped.
const MAX_INPUT_PACKET_BYTES: usize = 256;
const RDXI_TYPE_OFFSET: usize = 5;
const RDXI_TYPE_HEARTBEAT: u8 = 2;

/// The most packets the pump lets wait in the desktop's own queue. The desktop fails at 32,
/// which would stop the host; what is beyond this waits in the session's queue, coalesced.
const DESKTOP_QUEUE_ROOM: usize = 16;

/// What a Linux host answers a desktop request with (§23.1). A host that serves sessions
/// without a WebRTC peer honours what it can serve of a `direct` one: input, the viewer's box,
/// the cursor (§23.7), the quality controls and the clipboard, and the computer's sound
/// (`direct-audio`) while it `shares` sound (§23.10). It answers no display switching. With
/// its identity, its key goes out signed in
/// the acceptance of a `direct` session over Tailscale; the key admits nobody. Without one,
/// only a development host serves `direct` (`direct_media::answers_direct_now`). Any other
/// host runs no session: it answers every request `Unavailable`, as it does a `webrtc` one
/// (issue 402).
pub(crate) fn desktop_service(
    serves_direct: bool,
    identity: Option<&HostIdentity>,
    shares: bool,
    allows_mic: bool,
) -> DesktopService {
    if !serves_direct || !crate::direct_media::answers_direct_now(identity.is_some()) {
        return DesktopService::unavailable();
    }
    let mut honoured = vec![
        FEATURE_INPUT.to_owned(),
        FEATURE_VIEWPORT.to_owned(),
        FEATURE_CURSOR.to_owned(),
        FEATURE_QUALITY.to_owned(),
        rdx_session::FEATURE_ECN.to_owned(),
        rdx_session::FEATURE_V2_LOW_LATENCY.to_owned(),
    ];
    if crate::direct_media::encoder_codecs().contains(rdx_direct_media::VideoCodec::Hevc444) {
        honoured.push(rdx_session::FEATURE_HEVC_444.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_feature() {
        honoured.push(feature.to_owned());
    }
    if cfg!(feature = "direct-audio") && shares {
        honoured.push(rdx_session::FEATURE_AUDIO.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_microphone_feature(allows_mic) {
        honoured.push(feature.to_owned());
    }
    let Ok(features) = Features::new(honoured) else {
        return DesktopService::unavailable();
    };
    let service = DesktopService::with_direct(features);
    match identity {
        Some(identity) => service.signed_by(identity.clone()),
        None => service,
    }
}

/// Whether `session` carries the computer's sound, so that the host's sound setting is kept
/// for it (§23.10): a `direct` session that settled `audio`, which only a host built with
/// `direct-audio` answers.
pub(crate) fn carries_sound(session: &Session) -> bool {
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    cfg!(feature = "direct-audio")
        && session.transport() == rdx_session::Transport::Direct
        && policy.should_enable_audio(session.features().contains(rdx_session::FEATURE_AUDIO))
}

/// Whether `session` settled `microphone` so its host setting session stays tracked.
pub(crate) fn carries_mic(session: &Session) -> bool {
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    cfg!(feature = "direct-audio")
        && session.transport() == rdx_session::Transport::Direct
        && policy.should_enable_mic(session.features().contains(rdx_session::FEATURE_MICROPHONE))
}

/// Whether this host can capture the computer's sound, asked once as it starts: only a host
/// built with the codec opens capture to find out. A host that cannot answers no `audio` and
/// does not follow the sound setting.
pub(crate) async fn can_share_sound() -> bool {
    #[cfg(feature = "direct-audio")]
    {
        crate::direct_sound::can_capture().await
    }
    #[cfg(not(feature = "direct-audio"))]
    {
        false
    }
}

/// Serves one `direct` session on a media thread of its own until it ends, and says how it
/// ended: Ok, the stage that failed, or `session_cleanup` when anything of it may not have
/// closed (its connection, its pump or its clipboard), which the host takes as an uncertain
/// cleanup. `asked` is asked while it runs; once it says the host stops, or that the person at
/// the host ended this session, the session ends, and its viewer is told which. `sound` is the
/// host's sound setting as this session goes by it, given for a session that carries sound
/// ([`carries_sound`]), whose sound capture then starts beside the picture's.
pub(crate) async fn serve_on_thread(
    session: Session,
    desktop: DesktopHandle,
    routes: Arc<Routes>,
    sound: Option<SoundSession>,
    mic: Option<MicSession>,
    mic_active: Arc<AtomicBool>,
    asked: impl Fn() -> Stop,
) -> Result<()> {
    let (stop, stopped) = watch::channel(Stop::Running);
    let (finished, mut completed) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("rdx-linux-media".into())
        .spawn(move || {
            let served = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    let served = runtime.block_on(serve(
                        session, desktop, routes, stopped, sound, mic, mic_active,
                    ));
                    // `join_pump` and `SessionSound::stop` bound blocking joins with timeouts;
                    // detach any timed-out blocking worker so `Runtime::drop` never deadlocks
                    // `rdx-linux-media` and stalls the Linux host loop.
                    runtime.shutdown_background();
                    served
                }
                // The session was dropped unclosed.
                Err(_) => Served {
                    run: Err("runtime"),
                    is_clean: false,
                },
            };
            let _ = finished.send(served);
        });
    // The session went with the closure that could not run, unclosed.
    let thread = thread.map_err(|_| "session_cleanup")?;
    let served = loop {
        tokio::select! {
            served = &mut completed => break served.ok(),
            () = tokio::time::sleep(STOP_POLL) => {
                let asked = asked();
                if asked != Stop::Running && *stop.borrow() == Stop::Running {
                    let _ = stop.send(asked);
                }
            }
        }
    };
    let joined = tokio::task::spawn_blocking(move || thread.join()).await;
    let is_joined = matches!(joined, Ok(Ok(())));
    match served {
        Some(served) if served.is_clean && is_joined => served.run,
        _ => Err("session_cleanup"),
    }
}

/// How one session without a WebRTC peer ended.
struct Served {
    run: Result<()>,
    /// The pump, the clipboard and the session all closed as they should.
    is_clean: bool,
}

/// Serves one `direct` session (§23.1): the desktop's link opens for it, the pump feeds the
/// encoder and takes input, and `direct_session::run` carries the session until it ends. A
/// session whose Direct media cannot start ends here, and its viewer reads a closed
/// connection. The link closes as the session ends, and the host waits for it to retire.
async fn serve(
    mut session: Session,
    desktop: DesktopHandle,
    routes: Arc<Routes>,
    stop: watch::Receiver<Stop>,
    sound: Option<SoundSession>,
    mic: Option<MicSession>,
    mic_active: Arc<AtomicBool>,
) -> Served {
    crate::direct_media::prefer_interactive_scheduling();
    let limits = Limits::from_now();
    let started_us = rdx_direct_media::now_us();
    let capture = Arc::new(DirectCapture::default());
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(&session);
    let shared = Shared::new(
        desktop,
        session.features(),
        &capture,
        mic_active,
        policy.allows_input(),
    );
    shared.desktop.channel_changed(true);
    let pump = Pump::spawn(&shared);
    let wake = SenderWake::default();
    let started = pump
        .as_ref()
        .ok()
        .and_then(|_| start_direct(&shared, &capture, &session, wake.clone()));
    let ended = match started {
        Some(direct) => {
            let offer = routes.open(session.lan_approval().is_some());
            let watcher = tokio::spawn(stop_on(stop, Arc::clone(&shared)));
            let settings = Settings { offer, sound, mic };
            let ended = direct_session::run(
                &mut session,
                &shared,
                settings,
                direct,
                HostClipboard::new(),
                wake,
                limits,
            )
            .await;
            watcher.abort();
            Some(ended)
        }
        None => None,
    };
    let run = outcome(ended.as_ref(), shared.fault.get().copied());
    shared.stop();
    let is_pump_clean = match pump {
        Ok(pump) => join_pump(pump).await,
        Err(_) => true,
    };
    shared.desktop.channel_changed(false);
    #[cfg(feature = "direct-audio")]
    if let Some(sound_capture) = shared.take_sound_capture() {
        sound_capture.stop().await;
    }
    let is_clipboard_clean = ended.as_ref().is_none_or(|ended| ended.cleanup_confirmed);
    let is_closed = session.close().await.is_ok();
    if let Some(ended) = &ended {
        write_latency(&ended.report, started_us);
    }
    Served {
        run,
        is_clean: is_pump_clean && is_clipboard_clean && is_closed,
    }
}

/// What a session ended with: the loop's own end first, then a fault of the desktop that made
/// the host end it, and a session whose Direct media never started is `direct_unavailable`.
fn outcome(ended: Option<&Ended>, fault: Option<&'static str>) -> Result<()> {
    let ended = ended.ok_or("direct_unavailable")?;
    ended.result?;
    fault.map_or(Ok(()), Err)
}

/// The session's Direct media: a version 2 controller bound to the admitted connection, with
/// input only when the session settled it, and the encoder installed for the pump's pictures.
/// None when the binding cannot be computed or the encoder cannot be made.
fn start_direct(
    shared: &Arc<Shared>,
    capture: &Arc<DirectCapture>,
    session: &Session,
    wake: SenderWake,
) -> Option<DirectSession> {
    let binding = session.direct_binding()?;
    let input = shared
        .input
        .is_some()
        .then(|| Arc::new(DmSink(Arc::clone(shared))) as Arc<dyn HostInputSink>);
    let fault = development_fault();
    DirectSession::start_standalone(
        capture,
        wake,
        input,
        fault,
        *binding.as_bytes(),
        session.features().contains(rdx_session::FEATURE_HEVC_444),
    )
}

/// Stops the session once the host says it is stopping, or once nobody can say so any more,
/// or once the person at the host ended this session alone (which is no stop of the host).
async fn stop_on(mut stop: watch::Receiver<Stop>, shared: Arc<Shared>) {
    if direct_session::asked_to_end(&mut stop).await == Stop::Host {
        shared.host_stopping.store(true, Ordering::Release);
    }
    shared.stop();
}

/// Waits for the pump away from the loop; whether it ended in time.
async fn join_pump(pump: std::thread::JoinHandle<()>) -> bool {
    let mut join = tokio::task::spawn_blocking(move || pump.join());
    matches!(
        tokio::time::timeout(PUMP_JOIN_LIMIT, &mut join).await,
        Ok(Ok(Ok(())))
    )
}

/// Writes a session's `dm_` lines (§11.4) and its bottleneck notes to the host's output, which
/// a host started by `rdx host` keeps in its log: numbers only, never an address or a name.
fn write_latency(direct: &DirectReport, started_us: i64) {
    for line in lines(direct) {
        log_note(&line);
    }
    for note in bottleneck_notes(direct, started_us) {
        log_note(&note);
    }
}

/// Rings the pump awake.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    ringing: Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.ringing.notify_one();
    }

    /// Waits until rung or for `limit`, whichever comes first.
    fn wait(&self, limit: Duration) {
        let rung = self.rung.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut rung, _) = self
            .ringing
            .wait_timeout_while(rung, limit, |rung| !*rung)
            .unwrap_or_else(PoisonError::into_inner);
        *rung = false;
    }
}

/// The session's state, which the loop, the pump and the encoder share.
struct Shared {
    desktop: DesktopHandle,
    capture: Arc<DirectCapture>,
    bell: Bell,
    /// The loop's wake, once it runs.
    wake: OnceLock<SenderWake>,
    stopping: AtomicBool,
    host_stopping: AtomicBool,
    /// Why the host ended the session, when a fault of the desktop did.
    fault: OnceLock<&'static str>,
    /// None in a session that did not settle `input`.
    input: Option<Input>,
    sizing: Mutex<Sizing>,
    /// Capture's rate, held within what the session's encoder encodes.
    sampling_fps: u32,
    /// The session settled `cursor`: the viewer draws its own pointer while it asks for the
    /// local one. Without it the host draws the pointer into every picture.
    cursor_settled: bool,
    /// The cursor relay; the pump samples it and the loop asks it for messages, each only
    /// briefly, and the loop never waits for it.
    cursor: Mutex<HostCursor>,
    #[cfg(feature = "direct-audio")]
    audio: Arc<crate::audio_feed::AudioFeed>,
    #[cfg(feature = "direct-audio")]
    sound_capture: Mutex<Option<crate::direct_sound::SessionSound>>,
    mic_active: Arc<AtomicBool>,
}

impl Shared {
    fn new(
        desktop: DesktopHandle,
        features: &Features,
        capture: &Arc<DirectCapture>,
        mic_active: Arc<AtomicBool>,
        allow_control: bool,
    ) -> Arc<Self> {
        let backend = crate::direct_media::encoder_backend();
        let sizing = Sizing {
            negotiated: features.contains(FEATURE_VIEWPORT),
            quality: features.contains(FEATURE_QUALITY),
            long_edge_ceiling: crate::direct_media::long_edge_ceiling(backend),
            ..Sizing::default()
        };
        let capture_fps = match desktop.capture_fps() {
            0 => CAPTURE_FPS,
            fps => fps,
        };
        Arc::new(Self {
            desktop,
            capture: Arc::clone(capture),
            bell: Bell::default(),
            wake: OnceLock::new(),
            stopping: AtomicBool::new(false),
            host_stopping: AtomicBool::new(false),
            fault: OnceLock::new(),
            input: (features.contains(FEATURE_INPUT) && allow_control).then(Input::default),
            sizing: Mutex::new(sizing),
            sampling_fps: crate::direct_media::bounded_rate(backend, capture_fps),
            cursor_settled: features.contains(FEATURE_CURSOR),
            cursor: Mutex::new(HostCursor::default()),
            #[cfg(feature = "direct-audio")]
            audio: Arc::default(),
            #[cfg(feature = "direct-audio")]
            sound_capture: Mutex::new(None),
            mic_active,
        })
    }

    #[cfg(feature = "direct-audio")]
    fn take_sound_capture(&self) -> Option<crate::direct_sound::SessionSound> {
        self.sound_capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn wake_loop(&self) {
        if let Some(wake) = self.wake.get() {
            wake.wake();
        }
    }

    fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.mic_active.store(false, Ordering::Release);
        self.bell.ring();
        self.wake_loop();
    }

    fn fail(&self, stage: &'static str) {
        let _ = self.fault.set(stage);
        self.stop();
    }

    fn sizing(&self) -> MutexGuard<'_, Sizing> {
        self.sizing.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PeerlessHost for Shared {
    fn attach_direct_wake(&self, wake: SenderWake) {
        let _ = self.wake.set(wake);
    }

    #[cfg(feature = "direct-audio")]
    fn audio_feed(&self) -> Arc<crate::audio_feed::AudioFeed> {
        Arc::clone(&self.audio)
    }

    #[cfg(feature = "direct-audio")]
    fn ensure_sound_capture(&self) {
        if self.is_stopping() {
            return;
        }
        let mut capture = self
            .sound_capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if capture.is_none() {
            *capture = Some(crate::direct_sound::SessionSound::start(&self.audio));
        }
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn is_host_stopping(&self) -> bool {
        self.host_stopping.load(Ordering::Acquire)
    }

    fn set_mic_active(&self, active: bool) {
        self.mic_active.store(active, Ordering::Release);
    }

    fn take_quality_capture(&self) -> Option<rdx_direct_media::host::Capture> {
        let report = self.sizing().report.take()?;
        Some(rdx_direct_media::host::Capture {
            rate_hz: self.sampling_fps,
            ..report
        })
    }

    /// The desktop captures at a fixed rate, held within the software encoder's ceiling.
    fn sampling_fps(&self) -> u32 {
        self.sampling_fps
    }

    fn set_quality_scale(&self, long_edge_permille: u16) {
        self.sizing().set_scale(long_edge_permille);
        self.bell.ring();
    }

    fn direct_attempt_started(&self) {
        if let Some(input) = &self.input {
            input.start_attempt();
            self.bell.ring();
        }
    }

    /// Input is no longer taken, what waits is dropped, the grant that waits is never sent,
    /// and the desktop's link retires before a new one of a higher epoch opens: once this
    /// returns, nothing of the attempt is applied. Retiring the link drops what waits in its
    /// queue and the grant it made, waits for a packet it applies at this moment, and releases
    /// every held key and button.
    fn direct_attempt_ended(&self) {
        if let Some(input) = &self.input {
            input.stop_taking();
            self.desktop.channel_changed(false);
            input.count_end();
            self.desktop.channel_changed(true);
            self.bell.ring();
        }
    }

    fn take_direct_grant(&self) -> Option<[u8; 24]> {
        self.input.as_ref()?.take_grant()
    }

    /// The cursor relay's next message (§23.7). The pump samples with the relay's lock held;
    /// the loop never waits for it. A session that did not settle `cursor` takes no mode.
    fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>> {
        if !self.cursor_settled {
            if mode.is_some() {
                return Err("control_unexpected");
            }
            return Ok(Some(CursorPoll {
                message: None,
                within: None,
            }));
        }
        let mut cursor = match self.cursor.try_lock() {
            Ok(cursor) => cursor,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
        };
        cursor.viewer_support(true);
        cursor.connection_changed(true);
        if let Some(mode) = mode {
            if !cursor.intercept(mode)? {
                return Err("control_unexpected");
            }
            // The picture follows the new mode at the pump's next turn.
            self.bell.ring();
        }
        Ok(Some(CursorPoll {
            message: cursor.next_message(),
            within: cursor.poll_within(),
        }))
    }

    fn receive_direct_control(&self, message: &[u8]) -> Result<()> {
        let is_viewport = self.sizing().intercept(message)?;
        if !is_viewport {
            return Err("control_unexpected");
        }
        self.bell.ring();
        Ok(())
    }
}

/// The Direct media input sink (docs/direct.md §10.4): queues a dm-lane packet for the pump.
/// Returns false only at the queue's limit, and never ends the session; once the session
/// stops, a packet is accepted and dropped.
struct DmSink(Arc<Shared>);

impl HostInputSink for DmSink {
    fn forward(&self, rdxi: &[u8], latest: bool) -> bool {
        match &self.0.input {
            Some(input) if !self.0.is_stopping() => {
                let is_queued = input.queue.push(rdxi, latest);
                self.0.bell.ring();
                is_queued
            }
            _ => true,
        }
    }
}

struct QueuedInput {
    bytes: Vec<u8>,
    latest: bool,
}

/// The session's own queue of dm-lane packets, as the Windows host's (`DmInputQueue`): a
/// latest packet (a move or a heartbeat) that comes while the tail is one coalesces, a move
/// replacing the tail and a heartbeat dropped, and the queue's limit refuses packets.
#[derive(Default)]
struct DmQueue(Mutex<VecDeque<QueuedInput>>);

impl DmQueue {
    fn entries(&self) -> MutexGuard<'_, VecDeque<QueuedInput>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the packet was taken; false, queuing nothing, at the limit.
    fn push(&self, rdxi: &[u8], latest: bool) -> bool {
        if rdxi.len() > MAX_INPUT_PACKET_BYTES {
            return true;
        }
        let mut entries = self.entries();
        let is_full = entries.len() == DM_QUEUE_LIMIT;
        match entries.back_mut() {
            Some(tail) if latest && tail.latest => {
                if rdxi.get(RDXI_TYPE_OFFSET) != Some(&RDXI_TYPE_HEARTBEAT) {
                    tail.bytes.clear();
                    tail.bytes.extend_from_slice(rdxi);
                }
            }
            _ if is_full => return false,
            _ => entries.push_back(QueuedInput {
                bytes: rdxi.to_vec(),
                latest,
            }),
        }
        true
    }

    fn pop(&self) -> Option<Vec<u8>> {
        self.entries().pop_front().map(|entry| entry.bytes)
    }

    fn clear(&self) {
        self.entries().clear();
    }
}

/// The input of a session that settled `input`.
#[derive(Default)]
struct Input {
    queue: DmQueue,
    /// An attempt validated its source and has not ended: input is taken.
    is_live: AtomicBool,
    /// How many attempts that had validated have ended; each ended the desktop's link.
    ends: AtomicU64,
    /// The grant the pump took, with the count of ended attempts it was taken after.
    grant: Mutex<Option<(u64, [u8; 24])>>,
}

impl Input {
    fn slot(&self) -> MutexGuard<'_, Option<(u64, [u8; 24])>> {
        self.grant.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_live(&self) -> bool {
        self.is_live.load(Ordering::Acquire)
    }

    /// An attempt validated its source: input is taken.
    fn start_attempt(&self) {
        self.is_live.store(true, Ordering::Release);
    }

    /// The attempt ended: no more input is taken, and what waits is dropped.
    fn stop_taking(&self) {
        self.is_live.store(false, Ordering::Release);
        self.queue.clear();
    }

    /// The desktop's link of the ended attempt retired: a grant taken before this is never
    /// kept, and the one kept is dropped.
    fn count_end(&self) {
        self.ends.fetch_add(1, Ordering::AcqRel);
        *self.slot() = None;
    }

    fn take_grant(&self) -> Option<[u8; 24]> {
        let (lease, grant) = self.slot().take()?;
        (self.is_live() && lease == self.ends.load(Ordering::Acquire)).then_some(grant)
    }

    /// Keeps `grant`, taken after `lease` attempts had ended, for the loop: unless an attempt
    /// ended since or none runs. Whether it was kept.
    fn offer(&self, lease: u64, grant: [u8; 24]) -> bool {
        let mut slot = self.slot();
        if !self.is_live() || self.ends.load(Ordering::Acquire) != lease {
            return false;
        }
        *slot = Some((lease, grant));
        true
    }
}

/// The newest picture the desktop gave, as it gave it, with the pointer it saw, optional
/// zero-copy Wayland DMA-BUF handle, and damage tracking metadata.
struct Raw {
    pixels: Arc<Vec<u8>>,
    dmabuf: Option<Arc<rdx_wayland::DmabufExport>>,
    size: Size,
    cursor: Option<CursorSample>,
    draws_cursor: bool,
    /// True when the capture backend tracks pixel damage (XDamage / Wayland screencopy damage)
    /// so `pixels_damaged` is authoritative without a full-frame `memcmp`.
    damage_tracked: bool,
    /// True when pixel contents may differ from the previous frame.
    pixels_damaged: bool,
}

impl Raw {
    /// The picture as the encoder takes it at native size: the pointer drawn in when it is.
    #[cfg(test)]
    fn composed(&self) -> std::borrow::Cow<'_, [u8]> {
        match (&self.cursor, self.draws_cursor) {
            (Some(cursor), true) => {
                let mut pixels = (*self.pixels).clone();
                crate::linux_cursor::composite(
                    &mut pixels,
                    self.size.width,
                    self.size.height,
                    cursor,
                );
                std::borrow::Cow::Owned(pixels)
            }
            _ => std::borrow::Cow::Borrowed(self.pixels.as_slice()),
        }
    }

    /// Returns native-size BGRA pixels with the cursor composited into `scratch` when needed,
    /// reusing `scratch`'s allocation across frames.
    fn compose_into<'a>(&'a self, scratch: &'a mut Vec<u8>) -> &'a [u8] {
        match (&self.cursor, self.draws_cursor) {
            (Some(cursor), true) => {
                scratch.clear();
                scratch.extend_from_slice(&self.pixels);
                crate::linux_cursor::composite(scratch, self.size.width, self.size.height, cursor);
                scratch.as_slice()
            }
            _ => &self.pixels,
        }
    }
}

/// The newest picture, the size an encoder was last handed it at, and reusable scratch buffers
/// for cursor compositing and downscaling.
#[derive(Default)]
struct Feed {
    raw: Option<Raw>,
    /// The size of the picture the encoder was last handed; None while no encoder took one.
    submitted: Option<Size>,
    compose_scratch: Vec<u8>,
    scaler: Scaler,
}

impl Feed {
    fn native(&self) -> Option<Size> {
        self.raw.as_ref().map(|raw| raw.size)
    }

    /// Whether `raw` would encode the same picture as the newest one: trusts capture damage
    /// tracking (XDamage / Wayland screencopy) instead of comparing 33 MB of pixels every frame,
    /// falling back to byte comparison only when the capture server cannot track damage.
    fn is_newest(&self, raw: &Raw) -> bool {
        self.raw.as_ref().is_some_and(|newest| {
            if newest.size != raw.size
                || newest.draws_cursor != raw.draws_cursor
                || (raw.draws_cursor && newest.cursor != raw.cursor)
            {
                return false;
            }
            if raw.damage_tracked {
                !raw.pixels_damaged
            } else if raw.dmabuf.is_some() && raw.pixels.is_empty() {
                false
            } else {
                newest.pixels == raw.pixels
            }
        })
    }

    /// Keeps a new picture and hands it to the encoder at `target`.
    fn replace(
        &mut self,
        raw: Raw,
        capture: &DirectCapture,
        target: Option<Size>,
        capture_us: i64,
    ) -> bool {
        self.raw = Some(raw);
        self.hand(capture, target, capture_us)
    }

    /// Updates the newest cached frame's drawn-cursor state when the viewer toggles cursor mode
    /// on a still screen. Returns true when an X11 frame with a composited cursor must be re-sent.
    fn set_draws_cursor(&mut self, draws_cursor: bool) -> bool {
        let Some(raw) = self.raw.as_mut() else {
            return false;
        };
        if raw.draws_cursor == draws_cursor {
            return false;
        }
        raw.draws_cursor = draws_cursor;
        raw.cursor.is_some()
    }

    /// Hands the newest picture again when the size the session wants is not the one the
    /// encoder was handed last.
    fn follow(&mut self, capture: &DirectCapture, target: Option<Size>, now_us: i64) -> bool {
        target.is_some() && target != self.submitted && self.hand(capture, target, now_us)
    }

    /// Hands the newest picture to the encoder at `target`; whether the loop wants a wake.
    /// Before the session's encoder is installed nothing takes it, so it is not counted as
    /// handed, and [`Self::follow`] hands it once the encoder is there: the desktop gives a
    /// still screen once.
    fn hand(&mut self, capture: &DirectCapture, target: Option<Size>, capture_us: i64) -> bool {
        let (Some(raw), Some(target)) = (&self.raw, target) else {
            return false;
        };
        if capture.encoder().is_none() {
            return false;
        }
        let (bgra, dmabuf) = if let (Some(dmabuf), true) = (&raw.dmabuf, raw.pixels.is_empty()) {
            (Arc::new(Vec::new()), Some(Arc::clone(dmabuf)))
        } else if raw.size == target {
            if let (Some(cursor), true) = (&raw.cursor, raw.draws_cursor) {
                let mut out = (*raw.pixels).clone();
                crate::linux_cursor::composite(&mut out, raw.size.width, raw.size.height, cursor);
                (Arc::new(out), None)
            } else {
                (Arc::clone(&raw.pixels), None)
            }
        } else {
            let src = raw.compose_into(&mut self.compose_scratch);
            (Arc::new(self.scaler.scale(src, raw.size, target)), None)
        };
        let picture = Arc::new(Picture {
            bgra,
            dmabuf,
            width: target.width,
            height: target.height,
            capture_us,
        });
        self.submitted = Some(target);
        capture.sample_picture(picture)
    }
}

/// The session's pump, on a thread of its own.
struct Pump {
    shared: Arc<Shared>,
    feed: Feed,
}

impl Pump {
    fn spawn(shared: &Arc<Shared>) -> std::io::Result<std::thread::JoinHandle<()>> {
        let pump = Self {
            shared: Arc::clone(shared),
            feed: Feed::default(),
        };
        std::thread::Builder::new()
            .name("rdx-linux-direct-pump".into())
            .spawn(move || pump.run())
    }

    fn run(mut self) {
        let weak = Arc::downgrade(&self.shared);
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.bell.ring();
            }
        });
        let mut prefer_dmabuf = crate::direct_media::encoder_backend()
            == Some(crate::direct_media::Backend::Vaapi)
            && crate::direct_media::dmabuf_vpp_available();
        match &self.shared.desktop {
            DesktopHandle::X11(handle) => handle.set_notify(Some(notify)),
            DesktopHandle::Wayland(handle) => {
                handle.set_notify(Some(notify));
                handle.set_prefer_dmabuf(prefer_dmabuf);
            }
        }
        while !self.shared.is_stopping() {
            if prefer_dmabuf && !crate::direct_media::dmabuf_vpp_available() {
                prefer_dmabuf = false;
                if let DesktopHandle::Wayland(handle) = &self.shared.desktop {
                    handle.set_prefer_dmabuf(false);
                }
            }
            self.turn();
            self.shared.bell.wait(PUMP_TICK);
        }
        match &self.shared.desktop {
            DesktopHandle::X11(handle) => handle.set_notify(None),
            DesktopHandle::Wayland(handle) => {
                handle.set_notify(None);
                handle.set_prefer_dmabuf(false);
            }
        }
        if let Some(input) = &self.shared.input {
            input.queue.clear();
        }
    }

    fn turn(&mut self) {
        if self.shared.desktop.has_failed() {
            self.shared.fail("desktop_failed");
            return;
        }
        self.follow_cursor();
        self.take_picture();
        self.follow_sizing();
        self.follow_input();
    }

    /// Applies cursor-mode changes immediately even on a still screen where `take_frame()`
    /// returns `None`: tells Wayland whether to draw the pointer and re-composites X11's newest
    /// picture if its drawn-cursor state flipped.
    fn follow_cursor(&mut self) {
        let draws_cursor = if !self.shared.cursor_settled {
            true
        } else {
            self.shared
                .cursor
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .draws_cursor()
        };
        self.shared.desktop.set_draws_cursor(draws_cursor);
        if self.feed.set_draws_cursor(draws_cursor) {
            let target = self
                .feed
                .native()
                .and_then(|native| self.shared.sizing().target(native));
            if self
                .feed
                .hand(&self.shared.capture, target, rdx_direct_media::now_us())
            {
                self.shared.wake_loop();
            }
        }
    }

    /// Takes the desktop's new picture, unless it encodes the same as the one taken before: a
    /// still screen is kept fresh by the refresh schedule (§8.3), not by encoding it again. The
    /// cursor relay samples the pointer the capture saw, and says whether it is drawn in.
    fn take_picture(&mut self) {
        let (size, timestamp_us, pixels, dmabuf, cursor, damage_tracked, pixels_damaged) =
            match &self.shared.desktop {
                DesktopHandle::X11(desktop) => match desktop.take_frame() {
                    Ok(Some(frame)) => {
                        let (width, height) = frame.geometry().dimensions();
                        let size = Size {
                            width: u32::from(width),
                            height: u32::from(height),
                        };
                        let timestamp_us = frame.timestamp_us();
                        let damage_tracked = frame.is_damage_tracked();
                        let pixels_damaged = frame.pixels_damaged();
                        let pixels_omitted = frame.pixels_omitted();
                        let (pixels, cursor) = frame.into_parts();
                        let pixels = if pixels_omitted {
                            match self.feed.raw.as_ref().filter(|prev| prev.size == size) {
                                Some(prev) => Arc::clone(&prev.pixels),
                                None => return,
                            }
                        } else {
                            Arc::new(pixels)
                        };
                        (
                            size,
                            timestamp_us,
                            pixels,
                            None,
                            cursor,
                            damage_tracked,
                            pixels_damaged,
                        )
                    }
                    Ok(None) => return,
                    Err(_) => return self.shared.fail("desktop_frame"),
                },
                DesktopHandle::Wayland(desktop) => match desktop.take_frame() {
                    Ok(Some(frame)) => (
                        Size {
                            width: frame.width,
                            height: frame.height,
                        },
                        frame.timestamp_us,
                        Arc::new(frame.bgra),
                        frame.dmabuf.map(Arc::new),
                        None,
                        true,
                        frame.damaged,
                    ),
                    Ok(None) => return,
                    Err(_) => return self.shared.fail("desktop_frame"),
                },
            };
        let Ok(capture_us) = i64::try_from(timestamp_us) else {
            return self.shared.fail("frame_timestamp");
        };
        let draws_cursor = self.draws_cursor(cursor.as_ref());
        // A Wayland compositor draws the pointer into the next pictures, or leaves it out.
        self.shared.desktop.set_draws_cursor(draws_cursor);
        let raw = Raw {
            pixels,
            dmabuf,
            size,
            cursor,
            draws_cursor,
            damage_tracked,
            pixels_damaged,
        };
        if self.feed.is_newest(&raw) {
            return;
        }
        let target = self.shared.sizing().target(size);
        if self
            .feed
            .replace(raw, &self.shared.capture, target, capture_us)
        {
            self.shared.wake_loop();
        }
    }

    /// Samples the pointer for the cursor relay; whether the picture carries it. A session
    /// that did not settle `cursor` always has it drawn in.
    fn draws_cursor(&self, cursor: Option<&CursorSample>) -> bool {
        if !self.shared.cursor_settled {
            return true;
        }
        let mut relay = self
            .shared
            .cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        relay.tick(|known| crate::linux_cursor::sample(known, cursor))
    }

    /// Follows the viewer's box and the quality scale: a new size has the newest picture
    /// encoded again at it, which opens the encoder's session of that size with a key frame.
    fn follow_sizing(&mut self) {
        let native = self.feed.native();
        let (has_report, target) = {
            let mut sizing = self.shared.sizing();
            let noted = native.is_some_and(|native| sizing.note_display(native));
            let noted = noted | sizing.note_rate(self.shared.sampling_fps);
            let has_report = noted | sizing.due();
            (has_report, native.and_then(|native| sizing.target(native)))
        };
        if has_report {
            self.shared.wake_loop();
        }
        let now_us = rdx_direct_media::now_us();
        if self.feed.follow(&self.shared.capture, target, now_us) {
            self.shared.wake_loop();
        }
    }

    /// While an attempt runs, hands what waits to the desktop, never more than its room, and
    /// keeps the desktop's newest grant for the loop.
    fn follow_input(&mut self) {
        let Some(input) = &self.shared.input else {
            return;
        };
        if !input.is_live() {
            input.queue.clear();
        }
        while input.is_live() && self.shared.desktop.queued_input() < DESKTOP_QUEUE_ROOM {
            let Some(packet) = input.queue.pop() else {
                break;
            };
            match self.shared.desktop.enqueue(&packet) {
                // A link that is not ready (one an attempt's end retired) takes nothing.
                Ok(()) | Err(Refused::NotReady) => {}
                Err(_) => return self.shared.fail("input_enqueue"),
            }
        }
        // Read before the grant is taken: a grant of a link an attempt's end retired was
        // taken before that end counted, so it is never kept.
        let lease = input.ends.load(Ordering::Acquire);
        if let Some(grant) = self.shared.desktop.take_grant() {
            if input.offer(lease, grant) {
                self.shared.wake_loop();
            }
        }
    }
}

/// Reusable box-filter BGRA downscaler: caches column/row spans and row accumulator scratch
/// across frames, takes a fast shift-only 2x2 path for exact half-size downscales, and uses
/// exact fixed-point reciprocals in the general loop to eliminate per-channel integer divisions.
#[derive(Default)]
struct Scaler {
    cached: Option<(Size, Size)>,
    columns: Vec<std::ops::Range<usize>>,
    rows: Vec<std::ops::Range<usize>>,
    sums: Vec<[u32; 4]>,
}

impl Scaler {
    fn ensure_plan(&mut self, from: Size, to: Size) {
        if self.cached == Some((from, to)) {
            return;
        }
        self.columns = spans(to.width, from.width);
        self.rows = spans(to.height, from.height);
        self.sums.resize(to.width as usize, [0; 4]);
        self.cached = Some((from, to));
    }

    fn scale(&mut self, pixels: &[u8], from: Size, to: Size) -> Vec<u8> {
        if from == to {
            return pixels.to_vec();
        }
        if from.width == to.width.saturating_mul(2) && from.height == to.height.saturating_mul(2) {
            return scale_2x2(
                pixels,
                from.width as usize,
                to.width as usize,
                to.height as usize,
            );
        }
        self.ensure_plan(from, to);
        let row_bytes = from.width as usize * 4;
        let out_row_bytes = to.width as usize * 4;
        let mut out = vec![0u8; out_row_bytes * to.height as usize];
        for (dst_row, rows) in out.chunks_exact_mut(out_row_bytes).zip(&self.rows) {
            let row_count = rows.len();
            self.sums.fill([0; 4]);
            for row in rows.clone() {
                let line = &pixels[row * row_bytes..][..row_bytes];
                for (sum, span) in self.sums.iter_mut().zip(&self.columns) {
                    let mut s0 = sum[0];
                    let mut s1 = sum[1];
                    let mut s2 = sum[2];
                    let mut s3 = sum[3];
                    for px in line[span.start * 4..span.end * 4].as_chunks::<4>().0 {
                        s0 += u32::from(px[0]);
                        s1 += u32::from(px[1]);
                        s2 += u32::from(px[2]);
                        s3 += u32::from(px[3]);
                    }
                    *sum = [s0, s1, s2, s3];
                }
            }
            for ((dst_px, sum), span) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(&self.sums)
                .zip(&self.columns)
            {
                let count = (row_count * span.len()) as u32;
                if count <= 4095 {
                    let inv = ((1u64 << 32) + u64::from(count) - 1) / u64::from(count);
                    dst_px[0] = ((u64::from(sum[0]) * inv) >> 32) as u8;
                    dst_px[1] = ((u64::from(sum[1]) * inv) >> 32) as u8;
                    dst_px[2] = ((u64::from(sum[2]) * inv) >> 32) as u8;
                    dst_px[3] = ((u64::from(sum[3]) * inv) >> 32) as u8;
                } else {
                    dst_px[0] = (sum[0] / count) as u8;
                    dst_px[1] = (sum[1] / count) as u8;
                    dst_px[2] = (sum[2] / count) as u8;
                    dst_px[3] = (sum[3] / count) as u8;
                }
            }
        }
        out
    }
}

/// Exact 2x2 BGRA box downscale (shift-only, streaming two source rows at once for auto-vectorization).
fn scale_2x2(pixels: &[u8], src_w: usize, dst_w: usize, dst_h: usize) -> Vec<u8> {
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    let mut out = vec![0u8; dst_stride * dst_h];
    for (y, dst_row) in out.chunks_exact_mut(dst_stride).enumerate() {
        let row0 = &pixels[(y * 2) * src_stride..][..src_stride];
        let row1 = &pixels[(y * 2 + 1) * src_stride..][..src_stride];
        for ((dst_px, top), bot) in dst_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row0.as_chunks::<8>().0)
            .zip(row1.as_chunks::<8>().0)
        {
            dst_px[0] =
                ((u16::from(top[0]) + u16::from(top[4]) + u16::from(bot[0]) + u16::from(bot[4]))
                    >> 2) as u8;
            dst_px[1] =
                ((u16::from(top[1]) + u16::from(top[5]) + u16::from(bot[1]) + u16::from(bot[5]))
                    >> 2) as u8;
            dst_px[2] =
                ((u16::from(top[2]) + u16::from(top[6]) + u16::from(bot[2]) + u16::from(bot[6]))
                    >> 2) as u8;
            dst_px[3] =
                ((u16::from(top[3]) + u16::from(top[7]) + u16::from(bot[3]) + u16::from(bot[7]))
                    >> 2) as u8;
        }
    }
    out
}

/// `pixels`, tightly packed BGRA of `from`, averaged down to `to`: each output pixel is the
/// mean of the source pixels it covers, which keeps thin text legible where picking pixels
/// would drop it. A picture of its own size is copied as it is.
#[cfg(test)]
fn scaled(pixels: &[u8], from: Size, to: Size) -> Vec<u8> {
    Scaler::default().scale(pixels, from, to)
}

/// The source pixels each of `out` output pixels covers along a side of `length` pixels: never
/// empty, and together they cover the side once.
fn spans(out: u32, length: u32) -> Vec<std::ops::Range<usize>> {
    (0..out)
        .map(|index| {
            let start = u64::from(index) * u64::from(length) / u64::from(out);
            let end = (u64::from(index + 1) * u64::from(length) / u64::from(out)).max(start + 1);
            start as usize..end as usize
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan_runtime::tests::{
        create_private, new_store, soon, Removed, DEVELOPMENT, STORES,
    };
    use rdx_session::lan::{ExperimentalLanHelper, ExperimentalLanHost, LanIngress, PairingCode};
    use rdx_session::peer_name::Sharing;
    use rdx_session::{
        AuthenticatedIntent, DesktopRequest, Error as SessionError, Features, HostInstance,
        Session, Transport, FEATURE_AUDIO, FEATURE_CLIPBOARD, FEATURE_CURSOR, FEATURE_DISPLAYS,
        FEATURE_INPUT, FEATURE_QUALITY, FEATURE_VIEWPORT,
    };
    use std::future::Future;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::sync::PoisonError;

    /// Runs one test on a loop of its own, with a pairing store of its own.
    fn with_store<T: Future<Output = ()>>(test: impl FnOnce(PathBuf) -> T) {
        let _one_at_a_time = STORES.lock().unwrap_or_else(PoisonError::into_inner);
        let name = format!("rdx-host-ldirect-{}", &rdx_control::nonce().unwrap()[..24]);
        let (store, owned) = new_store(&name);
        let _removed = Removed(owned);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(test(store));
    }

    /// What a viewer that paired over LAN and asked a `direct` session of every feature was
    /// answered by a host that does what `service` says, at the host's end and the viewer's.
    async fn answered(
        store: PathBuf,
        service: &DesktopService,
    ) -> (
        std::result::Result<Session, SessionError>,
        std::result::Result<Session, SessionError>,
    ) {
        let asked = [
            FEATURE_INPUT,
            FEATURE_VIEWPORT,
            FEATURE_CURSOR,
            FEATURE_CLIPBOARD,
            FEATURE_QUALITY,
            FEATURE_AUDIO,
            FEATURE_DISPLAYS,
            rdx_session::FEATURE_ECN,
            rdx_session::FEATURE_V2_LOW_LATENCY,
            rdx_session::FEATURE_HEVC_444,
        ];
        let asked = DesktopRequest {
            transport: Transport::Direct,
            features: Features::new(asked.iter().map(|name| (*name).to_owned()).collect()).unwrap(),
        };
        let viewer_store = store.with_extension("viewer");
        create_private(&viewer_store);
        let host = ExperimentalLanHost::open(store, DEVELOPMENT, soon())
            .await
            .unwrap();
        let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let route = socket.local_addr().unwrap();
        let code = PairingCode::generate().unwrap();
        let typed = PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let viewer = ExperimentalLanHelper::open(viewer_store, DEVELOPMENT, soon())
            .await
            .unwrap();
        let joining = async {
            let paired = viewer.pair(route, typed, soon()).await.unwrap();
            viewer
                .connect_desktop_with(
                    paired.handle(),
                    route,
                    None,
                    &Sharing::Unavailable,
                    asked,
                    soon(),
                )
                .await
        };
        let letting_in = async {
            let instance: HostInstance = "a".repeat(64).parse().unwrap();
            loop {
                let (connection, _) = socket.accept().await.unwrap();
                let ingress = host.ingress(connection, &instance, soon()).await;
                if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(request))) =
                    ingress
                {
                    return request.desktop(service).await;
                }
            }
        };
        tokio::join!(letting_in, joining)
    }

    /// §23.1 and §23.10: a Linux host that serves sessions without a WebRTC peer answers
    /// exactly what it honours of the ask, in the ask's order: input, the box, the cursor, the
    /// clipboard and quality, sound only while it shares it and only when built with the
    /// codec, and never displays. Only a session that settled sound carries it.
    #[test]
    fn a_linux_host_answers_what_it_honours_and_sound_only_while_it_shares_it() {
        for shares in [false, true] {
            with_store(|store| async move {
                let service = desktop_service(true, None, shares, false);
                let (host_end, viewer_end) = answered(store, &service).await;
                let (mut host_end, mut viewer_end) = (host_end.unwrap(), viewer_end.unwrap());
                let mut honoured = vec![
                    FEATURE_INPUT,
                    FEATURE_VIEWPORT,
                    FEATURE_CURSOR,
                    FEATURE_CLIPBOARD,
                    FEATURE_QUALITY,
                ];
                let has_sound = shares && cfg!(feature = "direct-audio");
                if has_sound {
                    honoured.push(FEATURE_AUDIO);
                }
                honoured.push(rdx_session::FEATURE_ECN);
                honoured.push(rdx_session::FEATURE_V2_LOW_LATENCY);
                if crate::direct_media::encoder_codecs()
                    .contains(rdx_direct_media::VideoCodec::Hevc444)
                {
                    honoured.push(rdx_session::FEATURE_HEVC_444);
                }
                assert_eq!(viewer_end.transport(), Transport::Direct);
                assert_eq!(viewer_end.features().names(), honoured, "{shares}");
                assert_eq!(host_end.features().names(), honoured, "{shares}");
                assert_eq!(carries_sound(&host_end), has_sound, "{shares}");
                let _ = viewer_end.close().await;
                let _ = host_end.close().await;
            });
        }
    }

    /// The pump hands the encoder the picture at the size the session wants: each pixel the
    /// mean of those it covers, every channel alike, and a picture of its own size untouched.
    #[test]
    fn a_picture_is_averaged_down_to_the_size_the_session_wants() {
        let size = |width, height| Size { width, height };
        // Two columns of two pixels each, over two rows: the left pair averages to 20, the
        // right pair to 200, in every channel.
        let row = |left: u8, right: u8| [[left; 4], [left + 20; 4], [right; 4], [right + 20; 4]];
        let pixels: Vec<u8> = [row(0, 180), row(20, 200)].concat().concat();
        assert_eq!(
            scaled(&pixels, size(4, 2), size(2, 1)),
            [[20u8; 4], [200; 4]].concat()
        );
        assert_eq!(scaled(&pixels, size(4, 2), size(4, 2)), pixels);
    }

    /// The dm lane's packets wait in order; a move that comes behind a move replaces it, a
    /// heartbeat behind one is dropped, and at the limit a packet is refused, for the lane to
    /// send again.
    #[test]
    fn input_waits_in_order_with_moves_coalesced_up_to_the_limit() {
        let packet = |kind: u8, tag: u8| vec![b'R', b'D', b'X', b'I', 1, kind, tag];
        const MOVE: u8 = 3;
        const KEY: u8 = 4;
        let queue = DmQueue::default();
        assert!(queue.push(&packet(KEY, 1), false));
        assert!(queue.push(&packet(MOVE, 2), true));
        assert!(queue.push(&packet(MOVE, 3), true));
        assert!(queue.push(&packet(RDXI_TYPE_HEARTBEAT, 4), true));
        assert_eq!(queue.pop(), Some(packet(KEY, 1)));
        assert_eq!(queue.pop(), Some(packet(MOVE, 3)));
        assert_eq!(queue.pop(), None);
        for tag in 0..DM_QUEUE_LIMIT as u8 {
            assert!(queue.push(&packet(KEY, tag), false));
        }
        assert!(!queue.push(&packet(KEY, 99), false), "refused at the limit");
    }

    /// Records the pictures it is handed, as the session's encoder would take them.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<(u32, u32, i64)>>);

    impl Recorder {
        fn handed(&self) -> Vec<(u32, u32, i64)> {
            self.0.lock().unwrap().clone()
        }
    }

    impl crate::direct_media::Encoder for Recorder {
        fn submit_picture(&self, picture: Arc<Picture>) {
            let handed = (picture.width, picture.height, picture.capture_us);
            self.0.lock().unwrap().push(handed);
        }
        fn kick(&self) {}
        fn set_running(&self, _running: bool) {}
        fn set_codec(&self, _codec: rdx_direct_media::VideoCodec) -> bool {
            true
        }
        fn refresh(&self, _force_key: bool) -> bool {
            true
        }
        fn set_rate(&self, _bitrate_bps: u32, _expected_fps: u32, _max_qp: u8) {}
        fn set_max_fps(&self, _max_fps: u32) {}
        fn inject_stall(&self) {}
    }

    /// The desktop gives a still screen once. A picture that came before the session's encoder
    /// was installed is handed to it once it is, or a still screen would stay blank; one an
    /// encoder took is not handed again at the same size.
    #[test]
    fn a_picture_no_encoder_took_is_handed_once_one_is_installed() {
        let size = Size {
            width: 4,
            height: 2,
        };
        let capture = DirectCapture::default();
        let mut feed = Feed::default();
        let raw = Raw {
            pixels: Arc::new(vec![7; 4 * 2 * 4]),
            dmabuf: None,
            size,
            cursor: None,
            draws_cursor: true,
            damage_tracked: false,
            pixels_damaged: true,
        };
        assert!(!feed.replace(raw, &capture, Some(size), 1));
        let encoder = Arc::new(Recorder::default());
        capture.install(encoder.clone());
        feed.follow(&capture, Some(size), 2);
        assert_eq!(encoder.handed(), [(4, 2, 2)]);
        feed.follow(&capture, Some(size), 3);
        assert_eq!(
            encoder.handed().len(),
            1,
            "a taken picture is not handed again"
        );
    }

    #[test]
    fn native_size_handoff_shares_pixel_arc_when_cursor_is_not_drawn() {
        #[derive(Default)]
        struct CapturePtr(Mutex<Option<Arc<Vec<u8>>>>);
        impl crate::direct_media::Encoder for CapturePtr {
            fn submit_picture(&self, picture: Arc<Picture>) {
                *self.0.lock().unwrap() = Some(Arc::clone(&picture.bgra));
            }
            fn kick(&self) {}
            fn set_running(&self, _running: bool) {}
            fn set_codec(&self, _codec: rdx_direct_media::VideoCodec) -> bool {
                true
            }
            fn refresh(&self, _force_key: bool) -> bool {
                true
            }
            fn set_rate(&self, _bitrate_bps: u32, _expected_fps: u32, _max_qp: u8) {}
            fn set_max_fps(&self, _max_fps: u32) {}
            fn inject_stall(&self) {}
        }

        let size = Size {
            width: 4,
            height: 2,
        };
        let pixels = Arc::new(vec![7; 4 * 2 * 4]);
        let cursor = CursorSample::from_bgra(1, (0, 0), 1, 1, (0, 0), vec![0, 0, 255, 255]);
        let capture = DirectCapture::default();
        let encoder = Arc::new(CapturePtr::default());
        capture.install(encoder.clone());
        let mut feed = Feed::default();
        let raw = Raw {
            pixels: Arc::clone(&pixels),
            dmabuf: None,
            size,
            cursor,
            draws_cursor: false,
            damage_tracked: true,
            pixels_damaged: true,
        };
        let _ = feed.replace(raw, &capture, Some(size), 1);
        let submitted = encoder.0.lock().unwrap().clone().unwrap();
        assert!(Arc::ptr_eq(&pixels, &submitted));
    }

    /// A picture whose pixels did not change is a new one when the pointer drawn into it moved
    /// or changed, or when it starts or stops being drawn; a pointer not drawn changes nothing.
    /// The pointer is drawn into what the encoder is handed only while it is drawn.
    #[test]
    fn a_moved_pointer_makes_a_new_picture_only_while_it_is_drawn() {
        let size = Size {
            width: 4,
            height: 2,
        };
        let pointer = |serial, x| {
            let bgra = [0u8, 0, 255, 255].to_vec();
            CursorSample::from_bgra(serial, (x, 0), 1, 1, (0, 0), bgra)
        };
        let raw = |cursor, draws_cursor| Raw {
            pixels: Arc::new(vec![7; 4 * 2 * 4]),
            dmabuf: None,
            size,
            cursor,
            draws_cursor,
            damage_tracked: false,
            pixels_damaged: true,
        };
        let capture = DirectCapture::default();
        let mut feed = Feed::default();
        let _ = feed.replace(raw(pointer(1, 0), true), &capture, Some(size), 1);
        assert!(feed.is_newest(&raw(pointer(1, 0), true)));
        assert!(!feed.is_newest(&raw(pointer(1, 1), true)), "moved");
        assert!(!feed.is_newest(&raw(pointer(2, 0), true)), "changed");
        assert!(
            !feed.is_newest(&raw(pointer(1, 0), false)),
            "no longer drawn"
        );
        let _ = feed.replace(raw(pointer(1, 0), false), &capture, Some(size), 2);
        assert!(
            feed.is_newest(&raw(pointer(1, 3), false)),
            "moved, not drawn"
        );
        let drawn = raw(pointer(1, 2), true).composed().into_owned();
        assert_eq!(&drawn[8..12], [0, 0, 255, 7]);
        assert_eq!(&drawn[..4], [7, 7, 7, 7]);
        assert_eq!(raw(pointer(1, 2), false).composed().as_ref(), &[7; 32][..]);
    }

    /// A grant reaches the loop only from the attempt that is live when the pump keeps it and
    /// when the loop takes it: the pump reads the count of ended attempts (its lease) before
    /// it takes the desktop's grant, so a grant of a link an attempt's end retired is never
    /// sent.
    #[test]
    fn a_grant_reaches_the_loop_only_from_the_live_attempt_it_was_taken_in() {
        fn end(input: &Input) {
            input.stop_taking();
            input.count_end();
        }
        fn next(input: &Input) {
            end(input);
            input.start_attempt();
        }
        fn nothing(_: &Input) {}
        const GRANT: [u8; 24] = [7; 24];
        // (case, between the lease and the offer, between the offer and the take): kept, taken
        type Case = (&'static str, fn(&Input), fn(&Input), bool, bool);
        let cases: [Case; 6] = [
            ("the live attempt's", nothing, nothing, true, true),
            (
                "offered once the attempt stopped taking input",
                Input::stop_taking,
                nothing,
                false,
                false,
            ),
            (
                "offered after the attempt ended",
                end,
                nothing,
                false,
                false,
            ),
            ("offered on a stale lease", next, nothing, false, false),
            (
                "taken once the attempt stopped taking input",
                nothing,
                Input::stop_taking,
                true,
                false,
            ),
            ("taken in the next attempt", nothing, next, true, false),
        ];
        for (case, before_offer, before_take, is_kept, is_taken) in cases {
            let input = Input::default();
            input.start_attempt();
            let lease = input.ends.load(Ordering::Acquire);
            before_offer(&input);
            assert_eq!(input.offer(lease, GRANT), is_kept, "{case}: kept");
            before_take(&input);
            assert_eq!(
                input.take_grant(),
                is_taken.then_some(GRANT),
                "{case}: taken"
            );
        }
    }

    /// A host that serves no session without a WebRTC peer answers a `direct` ask as before:
    /// `Unavailable`, at both ends.
    #[test]
    fn a_linux_host_that_serves_no_direct_session_tells_a_direct_viewer_so() {
        with_store(|store| async move {
            let (host_end, viewer_end) =
                answered(store, &desktop_service(false, None, false, false)).await;
            assert!(matches!(host_end, Err(SessionError::DirectUnavailable)));
            assert!(matches!(viewer_end, Err(SessionError::DirectUnavailable)));
        });
    }

    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_session_started_with_sound_and_mic_off_opts_in_mid_session() {
        use crate::audio_setting::Sharing as SoundSharing;
        use crate::direct_session::{self, Limits, PeerlessHost, Settings};
        use crate::mic_setting::Allowing as MicAllowing;
        use crate::virtual_mic::{
            MicRenderSource, VirtualMicAvailability, VirtualMicBackend, VirtualMicError,
            VirtualMicHandle, VirtualMicKind, VirtualMicProbe, VirtualMicTelemetry,
        };
        use rdx_direct_media::{
            host::{HostConfig, HostController},
            DmVersion,
        };
        use rdx_input::audio::{decode_state, HostAudioState};
        use rdx_input::mic::{decode_state as decode_mic_state, MicHostState};
        use rdx_session::{
            access::{HostAudio, HostMic},
            Signal, FEATURE_MICROPHONE,
        };
        use std::sync::atomic::AtomicUsize;

        struct ReadyMicHandle;
        impl VirtualMicHandle for ReadyMicHandle {
            fn set_active(&self, _active: bool) -> std::result::Result<(), VirtualMicError> {
                Ok(())
            }
            fn sink_telemetry(&self) -> VirtualMicTelemetry {
                VirtualMicTelemetry::default()
            }
            fn close(self: Box<Self>) {}
        }

        struct ReadyMicBackend;
        impl VirtualMicBackend for ReadyMicBackend {
            fn probe(&self) -> VirtualMicProbe {
                VirtualMicProbe {
                    availability: VirtualMicAvailability::Ready,
                    kind: VirtualMicKind::PipeWire,
                    driver_version: Some("0.3.0".into()),
                }
            }
            fn open(
                &self,
                _source: MicRenderSource,
            ) -> std::result::Result<Box<dyn VirtualMicHandle>, VirtualMicError> {
                Ok(Box::new(ReadyMicHandle))
            }
        }

        struct MidSessionHost {
            stopping: AtomicBool,
            audio: Arc<crate::audio_feed::AudioFeed>,
            sound_starts: AtomicUsize,
            wake: OnceLock<SenderWake>,
        }

        impl MidSessionHost {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    stopping: AtomicBool::new(false),
                    audio: Arc::default(),
                    sound_starts: AtomicUsize::new(0),
                    wake: OnceLock::new(),
                })
            }

            fn stop(&self) {
                self.stopping.store(true, Ordering::Release);
                if let Some(wake) = self.wake.get() {
                    wake.wake();
                }
            }
        }

        impl PeerlessHost for MidSessionHost {
            fn attach_direct_wake(&self, wake: SenderWake) {
                let _ = self.wake.set(wake);
            }

            fn audio_feed(&self) -> Arc<crate::audio_feed::AudioFeed> {
                Arc::clone(&self.audio)
            }

            fn ensure_sound_capture(&self) {
                self.sound_starts.fetch_add(1, Ordering::AcqRel);
            }

            fn is_stopping(&self) -> bool {
                self.stopping.load(Ordering::Acquire)
            }

            fn is_host_stopping(&self) -> bool {
                false
            }

            fn take_quality_capture(&self) -> Option<rdx_direct_media::host::Capture> {
                None
            }

            fn sampling_fps(&self) -> u32 {
                60
            }

            fn set_quality_scale(&self, _long_edge_permille: u16) {}
            fn direct_attempt_started(&self) {}
            fn direct_attempt_ended(&self) {}

            fn take_direct_grant(&self) -> Option<[u8; 24]> {
                None
            }

            fn direct_cursor(
                &self,
                _mode: Option<&[u8]>,
            ) -> std::result::Result<Option<direct_session::CursorPoll>, &'static str> {
                Ok(None)
            }

            fn receive_direct_control(
                &self,
                _message: &[u8],
            ) -> std::result::Result<(), &'static str> {
                Ok(())
            }

            fn virtual_mic_backend(&self) -> Arc<dyn VirtualMicBackend> {
                Arc::new(ReadyMicBackend)
            }
        }

        with_store(|store| async move {
            let service = desktop_service(true, None, true, true);
            let asked = DesktopRequest {
                transport: Transport::Direct,
                features: Features::new(vec![
                    FEATURE_INPUT.to_owned(),
                    FEATURE_AUDIO.to_owned(),
                    FEATURE_MICROPHONE.to_owned(),
                ])
                .unwrap(),
            };
            let viewer_store = store.with_extension("viewer");
            create_private(&viewer_store);
            let host_lan = ExperimentalLanHost::open(store, DEVELOPMENT, soon())
                .await
                .unwrap();
            let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let route = socket.local_addr().unwrap();
            let code = PairingCode::generate().unwrap();
            let typed = PairingCode::parse(&code.expose(|c| *c)).unwrap();
            host_lan.open_invitation(code).await.unwrap();
            let viewer_lan = ExperimentalLanHelper::open(viewer_store, DEVELOPMENT, soon())
                .await
                .unwrap();
            let joining = async {
                let paired = viewer_lan.pair(route, typed, soon()).await.unwrap();
                viewer_lan
                    .connect_desktop_with(
                        paired.handle(),
                        route,
                        None,
                        &Sharing::Unavailable,
                        asked,
                        soon(),
                    )
                    .await
                    .unwrap()
            };
            let letting_in = async {
                let instance: HostInstance = "a".repeat(64).parse().unwrap();
                loop {
                    let (connection, _) = socket.accept().await.unwrap();
                    let ingress = host_lan.ingress(connection, &instance, soon()).await;
                    if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(
                        request,
                    ))) = ingress
                    {
                        break request.desktop(&service).await.unwrap();
                    }
                }
            };
            let (mut host_end, mut viewer_end) = tokio::join!(letting_in, joining);
            assert!(host_end.features().contains(FEATURE_AUDIO));
            assert!(host_end.features().contains(FEATURE_MICROPHONE));

            let shared = MidSessionHost::new();
            let wake = SenderWake::default();
            let controller_wake = wake.clone();
            let config = HostConfig {
                enabled: true,
                preferred_port: 0,
                ephemeral_fallback: true,
                wake: Arc::new(move || controller_wake.wake()),
                admission: Arc::new(|| {}),
                input: None,
                encoders: rdx_direct_media::CodecSet::H264_ONLY,
            };
            let mut controller = HostController::new_for(DmVersion::V2, config).unwrap();
            controller.set_allow_loopback(true);
            let binding = host_end.direct_binding().unwrap();
            controller.set_binding(*binding.as_bytes()).unwrap();
            let capture = Arc::new(DirectCapture::default());
            let direct = DirectSession::new(controller, capture, None, None);

            let sharing = SoundSharing::new();
            let mic_allowing = MicAllowing::new();
            let routes = Routes::new();
            let settings = Settings {
                offer: routes.open(true),
                sound: Some(sharing.open()),
                mic: Some(mic_allowing.open()),
            };
            let run_shared = Arc::clone(&shared);
            let runner = tokio::task::spawn_local(async move {
                let ended = direct_session::run(
                    &mut host_end,
                    &run_shared,
                    settings,
                    direct,
                    HostClipboard::new(),
                    wake,
                    Limits::from_now(),
                )
                .await;
                let _ = host_end.close().await;
                ended
            });

            let mut audio_states = Vec::new();
            let mut mic_states = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while audio_states.is_empty() || mic_states.is_empty() {
                assert!(tokio::time::Instant::now() < deadline);
                if let Some(Signal::Control { message }) =
                    viewer_end.receive(Duration::from_millis(20)).await.unwrap()
                {
                    if let Ok(state) = decode_state(&message) {
                        audio_states.push(state);
                    } else if let Ok(state) = decode_mic_state(&message) {
                        mic_states.push(state.state);
                    }
                }
            }
            assert_eq!(audio_states, [HostAudioState::Off]);
            assert_eq!(mic_states, [MicHostState::HostOff]);
            assert_eq!(shared.sound_starts.load(Ordering::Acquire), 0);
            assert_eq!(sharing.word(), HostAudio::Off);
            assert_eq!(mic_allowing.word(), HostMic::Off);

            sharing.set_shares(true);
            mic_allowing.set_allows(true);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while audio_states.len() < 2 || mic_states.len() < 2 {
                assert!(tokio::time::Instant::now() < deadline);
                if let Some(Signal::Control { message }) =
                    viewer_end.receive(Duration::from_millis(20)).await.unwrap()
                {
                    if let Ok(state) = decode_state(&message) {
                        audio_states.push(state);
                    } else if let Ok(state) = decode_mic_state(&message) {
                        mic_states.push(state.state);
                    }
                }
            }
            assert_eq!(audio_states, [HostAudioState::Off, HostAudioState::Sending]);
            assert_eq!(mic_states, [MicHostState::HostOff, MicHostState::Ready]);
            assert_eq!(shared.sound_starts.load(Ordering::Acquire), 1);

            shared.stop();
            let _ = viewer_end.close().await;
            let _ = runner.await.unwrap();
        });
    }
}
