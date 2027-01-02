//! A Windows host's desktop sessions without a WebRTC peer (the Windows Direct host design,
//! §4.1-4.10; docs/direct.md): what the host answers, and the session's state that the
//! portable loop (`direct_session::run`) asks for. The session's sound is `sound.rs`'s.
//!
//! The loop runs on the session's media thread, and every method it calls here returns at
//! once, taking only brief locks. What may wait goes to the session's input pump, a thread of
//! its own: the input worker's replies (up to 500 ms each), revoking a lease, binding input to
//! a new duplication, the cursor's samples and the encoder's output size. The pump sleeps
//! until something rings for it (a dm packet, an attempt's start or end, a change of capture,
//! the session's end) or until its tick, which renews grants and samples the cursor.
//!
//! Lock order: no lock here is taken while another is held, and none is held while a thread
//! is waited on, a worker is asked or stopped, or an encoder is called or dropped. The one
//! lock held across work is the input worker's lease fence (`rdx_win_desktop::LeaseFence`),
//! which the worker holds while it applies one packet: an attempt's end takes it briefly. In a
//! session of one window, the lane's capture lock is held while the window's capture is handed
//! its encoder or lets its pictures go, which may give that encoder the newest picture
//! (`app_window.rs`); that lock is never taken under the capture's own lock or the encoder's.

use crate::audio_setting::SoundSession;
use crate::clipboard_session::HostClipboard;
use crate::cursor_session::HostCursor;
use crate::direct_latency::{bottleneck_notes, LatencyFile};
use crate::direct_media::{
    development_fault, DirectCapture, DirectReport, DirectSession, EncoderHost,
};
use crate::direct_paths::Routes;
use crate::direct_session::{self, CursorPoll, Ended, Limits, PeerlessHost, Settings, Stop};
use crate::direct_sizing::Sizing;
use crate::mic_setting::MicSession;
use crate::windows_input_log::{InputLog, LeaseCause, LeaseTotals};
use crate::windows_owned::{
    viewer_sample, PointerShape, CAPTURE_START_LIMIT, CAPTURE_STOP_LIMIT, INPUT_STOP_LIMIT,
};
use displays::{FeedOutputs, OutputWatch, WindowsDisplays};
use rdx_direct_media::host::HostInputSink;
use rdx_host::display_switch::DisplayPlatform;
use rdx_host::media_primitives::sender_wait::SenderWake;
use rdx_host::windows_capture::CAPTURE_FRAMES_PER_SECOND;
use rdx_input::input_tally::InputTally;
use rdx_input::{Action, Edge, Grant, Message, Packet, SessionEpoch};
use rdx_session::access::AccessEnd;
use rdx_session::lan::HostIdentity;
use rdx_session::{
    DesktopService, Features, Session, Transport, FEATURE_APP_WINDOW, FEATURE_CURSOR,
    FEATURE_DISPLAYS, FEATURE_ECN, FEATURE_HEVC_444, FEATURE_INPUT, FEATURE_QUALITY,
    FEATURE_V2_LOW_LATENCY, FEATURE_VIEWPORT,
};
use rdx_win_desktop::capture_size::Size;
use rdx_win_desktop::direct::DmInputQueue;
use rdx_win_desktop::direct_encoder::{Admission, Backend, DirectEncoder as NativeEncoder};
use rdx_win_desktop::{
    Capture as DesktopCapture, DesktopError, DirectFeed, DisplayBinding, Lease, LeaseFence,
    PublicInputWorker,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;

type Result<T> = std::result::Result<T, &'static str>;

/// How often the pump renews grants and samples the cursor when nothing rings for it: the
/// macOS host's input timer.
const PUMP_TICK: Duration = Duration::from_millis(20);

/// How long the media thread waits for the pump to end: the input worker's own stop limit,
/// and a little more for the pump's last turn.
const PUMP_JOIN_LIMIT: Duration = Duration::from_secs(10);

/// What the host says when the session's latency line did not reach its file. It names no
/// path.
const LATENCY_UNWRITTEN: &str = "direct media: the session's latency line could not be written";

/// How long a session's end waits for its latency line. A write still running then goes on
/// by itself; the receipt does not wait for it.
const LATENCY_WRITE_LIMIT: Duration = Duration::from_secs(1);

/// What the host says when the session's latency line was not written in that time.
const LATENCY_LATE: &str = "direct media: the session's latency line was not written within a \
    second; it may still be";

/// What the host says when its session's input line could not be written. It names no path.
const INPUT_LOG_UNWRITTEN: &str = "input log: the session's input line could not be written";

/// What the host says when its session's input line was not written in time.
const INPUT_LOG_LATE: &str =
    "input log: the session's input line was not written within a second; it may still be";

/// The stage of a session whose capture could not start and may still be running.
const START_UNCERTAIN: &str = "desktop_start_cleanup_uncertain";

/// The stage of a session whose capture ended under it: duplication could not be recreated
/// in time while the input desktop was the default one (§4.13).
const CAPTURE_FAILED: &str = "capture_failed";

/// What a Windows host answers a desktop request with (§4.1). A host that serves sessions
/// without a WebRTC peer honours what it can serve of a `direct` one: input, the viewer's
/// box, the cursor, the quality controls, switching between its displays (the display-switch
/// design, section 5) and the clipboard, sound only from a host built with the codec
/// (`direct-audio`) while it `shares` sound (§4.10), and one application's window in place of
/// the desktop, on every channel, only on a Windows that captures a window by itself (the
/// app-stream design), as a macOS host does.
/// With its identity, its key goes out signed in the acceptance of a `direct` session over
/// Tailscale; the key admits nobody. Without one, only a development host serves `direct`
/// (`direct_media::answers_direct_now`). Any other host runs no session: it answers every
/// request `Unavailable`, as it does a `webrtc` one (issue 402).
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
        FEATURE_DISPLAYS.to_owned(),
        FEATURE_ECN.to_owned(),
        FEATURE_V2_LOW_LATENCY.to_owned(),
    ];
    if crate::direct_media::encoder_codecs().contains(rdx_direct_media::VideoCodec::Hevc444) {
        honoured.push(FEATURE_HEVC_444.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_feature() {
        honoured.push(feature.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_change_feature() {
        honoured.push(feature.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_images_feature() {
        honoured.push(feature.to_owned());
    }
    if cfg!(feature = "direct-audio") && shares {
        honoured.push(rdx_session::FEATURE_AUDIO.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_microphone_feature(allows_mic) {
        honoured.push(feature.to_owned());
    }
    if app_window::shows_app_windows() {
        honoured.push(FEATURE_APP_WINDOW.to_owned());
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

// The list of applications a peer may ask for (the app-stream design).
#[cfg(feature = "direct-audio")]
use crate::direct_sound as sound;
#[cfg(test)]
use app_window::shows_app_windows;
pub(crate) use app_window::{answer_apps, lists_apps};

/// Whether `session` carries the computer's sound, so that the host's sound setting is kept
/// for it (§4.10): a `direct` session that settled `audio`, which only a host built with
/// `direct-audio` answers. One that carries none holds the host's word on sound back from nothing.
pub(crate) fn carries_sound(session: &Session) -> bool {
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    cfg!(feature = "direct-audio")
        && session.transport() == Transport::Direct
        && policy.should_enable_audio(session.features().contains(rdx_session::FEATURE_AUDIO))
}

/// Whether this host can capture the computer's sound, asked once as it starts (§4.1): only
/// a host built with the codec opens capture to find out. A host that cannot answers no
/// `audio` and does not follow the sound setting.
pub(crate) async fn can_share_sound() -> bool {
    #[cfg(feature = "direct-audio")]
    {
        sound::can_capture().await
    }
    #[cfg(not(feature = "direct-audio"))]
    {
        false
    }
}

/// How long a host that starts waits for its identity before it listens without one.
const IDENTITY_WAIT: Duration = Duration::from_secs(5);

/// What a host says once, in its own output, when it starts without its identity.
const NO_IDENTITY: &str = "RDX could not open this host's identity key, so it sends none: a \
    viewer that knows a host by its key cannot verify this host over Tailscale. It tries again \
    in the background.";

/// What a host says once, in its own output, when the pairing store turns out to hold
/// another key than the one the host started with.
pub(crate) const IDENTITY_CHANGED: &str = "RDX host fault: the pairing store holds another \
    identity key than this host started with. This host sends no key from here on.";

/// The host's identity, as a macOS host opens it (`public_host.rs`): the key the LAN path
/// pins, through the store's own narrow open, which takes no role of the store. Opened as the
/// host starts, before it listens on Tailscale. A host that cannot open it says so once and
/// goes on without a key, which admits nobody. Neither line names anything of this computer.
pub(crate) async fn open_identity() -> Option<HostIdentity> {
    let until = tokio::time::Instant::now() + IDENTITY_WAIT;
    match HostIdentity::open_installed(until).await {
        Ok(identity) => Some(identity),
        Err(_) => {
            eprintln!("{NO_IDENTITY}");
            None
        }
    }
}

/// Whether a host goes on signing with the identity it holds, given the key of the pairing
/// store that LAN hosting has open, when it has one open. Another key there is a fault of
/// the host: it would sign as an identity that its own LAN listener does not prove.
pub(crate) fn keeps_identity(held: &HostIdentity, store: Option<&[u8; 44]>) -> bool {
    store.is_none_or(|store| store == held.public_key())
}

/// How one session without a WebRTC peer ended, for the host's receipt.
pub(crate) struct Served {
    pub run: Result<()>,
    /// Why the session was ended for its peer's access, when that is what ended it.
    pub access_end: Option<AccessEnd>,
    /// Frames the session's Direct media sent.
    pub frames: u64,
    /// Capture, input, the clipboard and the session all closed as they should.
    pub is_clean: bool,
}

/// Serves one `direct` session on the media thread (§4.2): capture starts for the Direct
/// encoder alone, the pump takes input, and `direct_session::run` carries the session until
/// it ends, as a macOS host's `send_direct` does. `routes` are the host's, which the route
/// setting keeps; `stop` says that the host is stopping; `sound` is the host's sound setting
/// as this session goes by it, given for a session that carries sound ([`carries_sound`]),
/// whose sound capture then starts beside the picture's (§4.10). A session whose Direct
/// media cannot start ends here, and its viewer reads a closed connection.
pub(crate) async fn serve(
    mut session: Session,
    routes: &Arc<Routes>,
    stop: watch::Receiver<Stop>,
    sound: Option<SoundSession>,
    mic: Option<MicSession>,
    mic_active: Arc<AtomicBool>,
) -> Served {
    crate::direct_media::prefer_interactive_scheduling();
    let limits = Limits::from_now();
    let started_us = rdx_direct_media::now_us();
    let capture = match start_capture().await {
        Ok(capture) => capture,
        Err(stage) => {
            let is_closed = session.close().await.is_ok();
            return Served {
                run: Err(stage),
                access_end: None,
                frames: 0,
                is_clean: stage != START_UNCERTAIN && is_closed,
            };
        }
    };
    let feed = capture.direct_feed();
    // Nothing is copied for a WebRTC peer that is not there.
    feed.set_pixels_wanted(false);
    let direct_capture = Arc::new(DirectCapture::default());
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(&session);
    let shared = Shared::new(
        feed,
        session.features(),
        &direct_capture,
        mic_active,
        policy.allows_input(),
    );
    let host: Arc<dyn EncoderHost> = shared.clone();
    direct_capture.set_encoder_host(Arc::downgrade(&host));
    let pump = Pump::spawn(&shared);
    let wake = SenderWake::default();
    let started = pump
        .as_ref()
        .ok()
        .and_then(|_| start_direct(&shared, &direct_capture, &session, wake.clone()));
    let mut ended = match started {
        Some(direct) => {
            let offer = routes.open(session.lan_approval().is_some());
            let watcher = tokio::spawn(stop_on(stop, Arc::clone(&shared)));
            let settings = Settings { offer, sound, mic };
            let clipboard = HostClipboard::new();
            let ended = direct_session::run(
                &mut session,
                &shared,
                settings,
                direct,
                clipboard,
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
    let access_end = run.is_err().then(|| session.access_end()).flatten();
    shared.stop();
    let is_input_clean = match pump {
        Ok(pump) => join_pump(pump).await,
        Err(_) => true,
    };
    let input_tally = shared.input_tally();
    let mut lease_totals = shared
        .input
        .as_ref()
        .map(|input| input.lease_totals())
        .unwrap_or_default();
    lease_totals.grants = ended
        .as_ref()
        .and_then(|ended| ended.report.peerless)
        .map_or(0, |peerless| peerless.grants_sent);
    let input_refused = shared.input.is_some().then(|| input_tally.refused_total());
    if let Some(ended) = &mut ended {
        ended.report.input_refused = input_refused;
    }
    if let Some(refused) = input_refused.filter(|refused| *refused > 0) {
        crate::direct_media::log_note(&rdx_words::host::input_refused(refused));
    }
    let is_capture_stopped = stop_capture(capture).await;
    #[cfg(feature = "direct-audio")]
    if let Some(sound_capture) = shared.take_sound_capture() {
        sound_capture.stop().await;
    }
    let (frames, is_clipboard_clean) = ended.as_ref().map_or((0, true), |ended| {
        (ended.report.host.frames, ended.cleanup_confirmed)
    });
    // Media and input have stopped. Closing waits for the word the session itself writes
    // when it ended for access.
    let is_closed = session.close().await.is_ok();
    // Both lines are written together, so the session's end waits one limit for them, not two.
    match &ended {
        Some(ended) => {
            tokio::join!(
                write_latency(&ended.report, started_us),
                write_input_log(input_tally, lease_totals)
            );
        }
        None => write_input_log(input_tally, lease_totals).await,
    }
    Served {
        run,
        access_end,
        frames,
        is_clean: is_input_clean && is_capture_stopped && is_clipboard_clean && is_closed,
    }
}

/// What a session ended with: the loop's own end first, then a fault of capture that made the
/// host end it, and a session whose Direct media never started is `direct_unavailable`.
fn outcome(ended: Option<&Ended>, fault: Option<&'static str>) -> Result<()> {
    let ended = ended.ok_or("direct_unavailable")?;
    ended.result?;
    fault.map_or(Ok(()), Err)
}

/// The session's Direct media: a version 2 controller bound to the admitted connection, with
/// input only when the session settled it, and the Media Foundation encoder attached to
/// capture. None when the binding cannot be computed or the encoder cannot be made.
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
        session.features().contains(FEATURE_HEVC_444),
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

/// Starts Desktop Duplication away from the media thread.
async fn start_capture() -> Result<DesktopCapture> {
    let mut start =
        tokio::task::spawn_blocking(|| DesktopCapture::start(CAPTURE_FRAMES_PER_SECOND));
    match tokio::time::timeout(CAPTURE_START_LIMIT, &mut start).await {
        Ok(Ok(Ok(capture))) => Ok(capture),
        Ok(Ok(Err(DesktopError::CleanupUncertain))) | Ok(Err(_)) | Err(_) => Err(START_UNCERTAIN),
        Ok(Ok(Err(_))) => Err("desktop_start"),
    }
}

/// Stops capture away from the media thread; whether it stopped in time.
async fn stop_capture(mut capture: DesktopCapture) -> bool {
    let mut stop = tokio::task::spawn_blocking(move || capture.stop());
    matches!(
        tokio::time::timeout(CAPTURE_STOP_LIMIT, &mut stop).await,
        Ok(Ok(Ok(())))
    )
}

/// Waits for the pump away from the media thread; whether its input closed as it should.
async fn join_pump(pump: std::thread::JoinHandle<bool>) -> bool {
    let mut join = tokio::task::spawn_blocking(move || pump.join());
    matches!(
        tokio::time::timeout(PUMP_JOIN_LIMIT, &mut join).await,
        Ok(Ok(Ok(true)))
    )
}

/// Writes a session's `dm_` lines to the host's latency file (§4.11), away from the media
/// thread and after the session closed, then notes each bottleneck cut in the host's output.
/// A write that fails, or one that has not ended within [`LATENCY_WRITE_LIMIT`], is said
/// there once and ends nothing; a host without a latency file writes and says nothing of it.
async fn write_latency(direct: &DirectReport, started_us: i64) {
    let report = direct.clone();
    let write = tokio::task::spawn_blocking(move || {
        // A host that keeps no latency file (a release host, an elevated one) has nothing to
        // write and says nothing.
        let Some(mut file) = LatencyFile::installed() else {
            return;
        };
        file.write_report(rdx_direct_media::now_us(), &report);
        if file.failed_writes() > 0 {
            crate::direct_media::log_note(LATENCY_UNWRITTEN);
        }
    });
    if tokio::time::timeout(LATENCY_WRITE_LIMIT, write)
        .await
        .is_err()
    {
        crate::direct_media::log_note(LATENCY_LATE);
    }
    // As a macOS host notes each bottleneck cut in its log, after the latency lines.
    for note in bottleneck_notes(direct, started_us) {
        crate::direct_media::log_note(&note);
    }
}

/// Writes the session's one input line to the host's input log (issue 215), away from the
/// media thread and after the session closed. A write that fails, or one that has not ended
/// within [`LATENCY_WRITE_LIMIT`], is said once and ends nothing. A host that finds no safe
/// log folder writes nothing and says nothing.
async fn write_input_log(tally: InputTally, lease: LeaseTotals) {
    let write = tokio::task::spawn_blocking(move || {
        let Some(mut log) = InputLog::installed() else {
            return;
        };
        log.write_session(rdx_direct_media::now_us(), &tally, &lease);
        if log.failed_writes() > 0 {
            crate::direct_media::log_note(INPUT_LOG_UNWRITTEN);
        }
    });
    if tokio::time::timeout(LATENCY_WRITE_LIMIT, write)
        .await
        .is_err()
    {
        crate::direct_media::log_note(INPUT_LOG_LATE);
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

/// The session's state, which the loop, the pump, capture and the encoder share.
pub(crate) struct Shared {
    feed: DirectFeed,
    bell: Arc<Bell>,
    /// The loop's wake, once it runs.
    wake: OnceLock<SenderWake>,
    stopping: AtomicBool,
    host_stopping: AtomicBool,
    /// Why the host ended the session, when a fault of capture did.
    fault: OnceLock<&'static str>,
    /// What each input worker did with its input, added when the worker is retired: the
    /// session's one line of counts for its input log.
    input_tally: Mutex<InputTally>,
    /// None in a session that shares the desktop for viewing only: it has no input lane and
    /// no lease.
    input: Option<Arc<Input>>,
    /// The host's displays, in a session that settled `displays`; the others show the primary.
    displays: Option<WindowsDisplays<FeedOutputs>>,
    /// One application's window, in a session that settled `app-window`.
    app: Option<Arc<app_window::AppLane>>,
    sizing: Mutex<Sizing>,
    cursor: Mutex<HostCursor>,
    /// The encoder attached to capture, with the output size it was last given.
    encoder: Mutex<Option<Attached>>,
    /// The encoder this host's sessions use, chosen once per process; None for none.
    backend: Option<Backend>,
    #[cfg(feature = "direct-audio")]
    audio: Arc<crate::audio_feed::AudioFeed>,
    #[cfg(feature = "direct-audio")]
    sound_capture: Mutex<Option<sound::SessionSound>>,
    mic_active: Arc<AtomicBool>,
}

struct Attached {
    encoder: Arc<NativeEncoder>,
    size: Option<Size>,
}

impl Shared {
    fn new(
        feed: DirectFeed,
        features: &Features,
        direct: &Arc<DirectCapture>,
        mic_active: Arc<AtomicBool>,
        allow_control: bool,
    ) -> Arc<Self> {
        let bell = Arc::new(Bell::default());
        let ring = Arc::clone(&bell);
        feed.on_change(Arc::new(move || ring.ring()));
        let input = (features.contains(FEATURE_INPUT) && allow_control)
            .then(|| Arc::new(Input::new(&bell)));
        let app = features
            .contains(FEATURE_APP_WINDOW)
            .then(|| Arc::new(app_window::AppLane::new(&bell)));
        if app.is_some() {
            feed.hold_output();
        }
        let displays = features.contains(FEATURE_DISPLAYS).then(|| {
            WindowsDisplays::new(
                FeedOutputs::new(feed.clone(), app.is_some()),
                Arc::clone(direct),
                input.clone(),
                Arc::clone(&bell),
            )
        });
        let backend = crate::direct_media::encoder_backend();
        let sizing = Sizing {
            negotiated: features.contains(FEATURE_VIEWPORT),
            quality: features.contains(FEATURE_QUALITY),
            long_edge_ceiling: crate::direct_media::long_edge_ceiling(backend),
            ..Sizing::default()
        };
        Arc::new(Self {
            feed,
            bell,
            wake: OnceLock::new(),
            stopping: AtomicBool::new(false),
            host_stopping: AtomicBool::new(false),
            fault: OnceLock::new(),
            input_tally: Mutex::new(InputTally::default()),
            input,
            displays,
            app,
            sizing: Mutex::new(sizing),
            cursor: Mutex::new(HostCursor::default()),
            encoder: Mutex::new(None),
            backend,
            #[cfg(feature = "direct-audio")]
            audio: Arc::default(),
            #[cfg(feature = "direct-audio")]
            sound_capture: Mutex::new(None),
            mic_active,
        })
    }

    #[cfg(feature = "direct-audio")]
    fn take_sound_capture(&self) -> Option<sound::SessionSound> {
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

    /// Ends the session from the host's side: the loop begins its shutdown, the pump ends.
    fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.mic_active.store(false, Ordering::Release);
        self.bell.ring();
        self.wake_loop();
    }

    /// Capture failed under the session, which ends with `stage`.
    fn fail(&self, stage: &'static str) {
        let _ = self.fault.set(stage);
        self.stop();
    }

    fn sizing(&self) -> MutexGuard<'_, Sizing> {
        self.sizing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds one retired input worker's counts to the session's.
    fn add_input_tally(&self, tally: InputTally) {
        self.input_tally
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .add(tally);
    }

    /// The session's input counts so far.
    fn input_tally(&self) -> InputTally {
        *self
            .input_tally
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Capture's sampling rate, held within what the session's encoder encodes (the software
    /// encoder's ceiling), where capture samples no faster.
    fn sampling_rate(&self) -> u32 {
        crate::direct_media::bounded_rate(self.backend, self.feed.sampling_fps())
    }

    fn attached(&self) -> MutexGuard<'_, Option<Attached>> {
        self.encoder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The output size the encoder is to have now: the display, or in a session of one window
    /// the window, fitted into the box in force; none before the window is found.
    fn target(&self) -> Option<Size> {
        let native = match &self.app {
            Some(app) => app.native_size()?,
            None => {
                let geometry = self.feed.display().geometry;
                Size {
                    width: geometry.width,
                    height: geometry.height,
                }
            }
        };
        self.sizing().target(native)
    }

    /// Gives `encoder`, which has the output size `had`, the size the session wants unless
    /// it has it; a key frame of the new size follows at once while the encoder runs (unit 4
    /// review: a refresh that is not forced is busy within the cap's interval). Returns the
    /// size the encoder has now, None after a size it refused, which is given again later.
    fn push_size(&self, encoder: &NativeEncoder, had: Option<Size>) -> Option<Size> {
        let Some(target) = self.target().filter(|target| had != Some(*target)) else {
            return had;
        };
        encoder.set_output_size(target.width, target.height).ok()?;
        if encoder.is_running() {
            let _ = encoder.refresh(true);
        }
        if let Some(input) = &self.input {
            input.gate().aim(target);
        }
        Some(target)
    }

    /// Gives capture `encoder`: in a session of one window the window's own capture, which
    /// alone feeds it, else Desktop Duplication.
    fn feed_encoder(&self, encoder: Option<Arc<NativeEncoder>>) {
        match &self.app {
            Some(app) => app.attach(encoder),
            None => self.feed.attach_encoder(encoder),
        }
    }

    /// Records the output size `encoder` has, unless another encoder was attached since.
    fn record_size(&self, encoder: &Arc<NativeEncoder>, size: Option<Size>) {
        if let Some(attached) = self
            .attached()
            .as_mut()
            .filter(|attached| Arc::ptr_eq(&attached.encoder, encoder))
        {
            attached.size = size;
        }
    }
}

impl EncoderHost for Shared {
    fn attach(&self, encoder: Option<Arc<NativeEncoder>>) {
        let Some(encoder) = encoder else {
            let detached = self.attached().take();
            self.feed_encoder(None);
            drop(detached);
            return;
        };
        // The output size is set before the first frame reaches the encoder, native included
        // (unit 4 review: 0 x 0 would encode the texture's size with no level clamp).
        let size = self.push_size(&encoder, None);
        // Capture takes the new encoder first: the one it held is then still held here, so
        // it is never dropped under capture's own lock.
        self.feed_encoder(Some(Arc::clone(&encoder)));
        let replaced = self.attached().replace(Attached { encoder, size });
        drop(replaced);
        self.bell.ring();
    }

    fn accepted(&self, is_key: bool, width: u32, height: u32, capture_us: i64) {
        if let Some(app) = &self.app {
            app.frame_accepted();
        }
        let Some(input) = &self.input else {
            return;
        };
        let wants_key = input
            .gate()
            .accepted(is_key, Size { width, height }, capture_us);
        if wants_key {
            self.bell.ring();
        }
    }

    fn inject_starve(&self) {
        let encoder = self
            .attached()
            .as_ref()
            .map(|attached| Arc::clone(&attached.encoder));
        if let Some(encoder) = encoder {
            encoder.inject_starve();
        }
    }

    fn inject_access_lost(&self) {
        self.feed.inject_access_lost();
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
            *capture = Some(sound::SessionSound::start(&self.audio));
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
            rate_hz: self.sampling_fps(),
            ..report
        })
    }

    /// Capture samples at the output's refresh, up to the highest `max_fps`, while the
    /// encoder runs (§4.3, §8.6); the quality cap is not counted, so the controller's rungs
    /// can climb back above it. The software encoder's ceiling, which never lifts, is.
    fn sampling_fps(&self) -> u32 {
        self.sampling_rate()
    }

    fn set_quality_scale(&self, long_edge_permille: u16) {
        self.sizing().set_scale(long_edge_permille);
        self.bell.ring();
    }

    fn direct_attempt_started(&self) {
        if let Some(input) = &self.input {
            input.is_live.store(true, Ordering::Release);
            self.bell.ring();
        }
    }

    /// Input is no longer taken, what waits is dropped, the grant that waits is never sent,
    /// and the pump revokes the lease before it hands the worker anything more.
    fn direct_attempt_ended(&self) {
        if let Some(input) = &self.input {
            input.end_attempt();
            self.bell.ring();
        }
    }

    fn take_direct_grant(&self) -> Option<[u8; 24]> {
        self.input.as_ref()?.take_grant()
    }

    /// The pump samples with the cursor's lock held; the loop never waits for it.
    fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>> {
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

    fn displays(&self) -> Option<&dyn DisplayPlatform> {
        self.displays
            .as_ref()
            .map(|displays| displays as &dyn DisplayPlatform)
    }

    fn app_window(&self) -> Option<&dyn rdx_host::app_window::AppWindowPlatform> {
        self.app
            .as_deref()
            .map(|app| app as &dyn rdx_host::app_window::AppWindowPlatform)
    }
}

/// The Direct media input sink (docs/direct.md §10.4): queues a dm-lane packet for the pump.
/// Returns false only at the queue's limit, and never ends the session; once the session
/// stops, a packet is accepted and dropped.
struct DmSink(Arc<Shared>);

impl HostInputSink for DmSink {
    fn forward(&self, rdxi: &[u8], latest: bool) -> bool {
        match &self.0.input {
            Some(input) if !self.0.stopping.load(Ordering::Acquire) => {
                input.queue.push(rdxi, latest)
            }
            _ => true,
        }
    }
}

/// The input of a session that settled `input`.
struct Input {
    queue: DmInputQueue,
    /// An attempt validated its source and has not ended: input is taken.
    is_live: AtomicBool,
    /// Counts the attempts that had validated and have ended; each ends the lease. The
    /// worker applies a packet only while no end came since the turn handed it on.
    fence: LeaseFence,
    /// The grant the pump made, with the count of ended attempts it was made after.
    grant: Mutex<Option<(u64, [u8; 24])>>,
    /// The highest epoch a worker of the session granted; 0 before the first grant.
    granted_epoch: AtomicU64,
    /// Whether a grant of the current lease was kept for the loop: the lease a revocation
    /// ends, so an attempt with no grant counts none.
    has_grant: AtomicBool,
    /// The leases the host ended, with the cause each was attributed to, for the input log.
    lease_totals: Mutex<LeaseTotals>,
    gate: Mutex<PositionalGate>,
}

impl Input {
    fn new(bell: &Arc<Bell>) -> Self {
        let ring = Arc::clone(bell);
        Self {
            queue: DmInputQueue::new(Box::new(move || ring.ring())),
            is_live: AtomicBool::new(false),
            fence: LeaseFence::default(),
            grant: Mutex::new(None),
            granted_epoch: AtomicU64::new(0),
            has_grant: AtomicBool::new(false),
            lease_totals: Mutex::new(LeaseTotals::default()),
            gate: Mutex::new(PositionalGate::open()),
        }
    }

    fn gate(&self) -> MutexGuard<'_, PositionalGate> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn grant_slot(&self) -> MutexGuard<'_, Option<(u64, [u8; 24])>> {
        self.grant.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_live(&self) -> bool {
        self.is_live.load(Ordering::Acquire)
    }

    /// The attempt ended (unit 6 review): once this returns, nothing of it is applied. It
    /// waits only for a packet the worker applies at this moment.
    fn end_attempt(&self) {
        self.is_live.store(false, Ordering::Release);
        self.end_lease(LeaseCause::AttemptEnded);
    }

    /// The lease ends, as at an attempt's end, while the attempt may go on (a display switch):
    /// once this returns nothing handed on under it is applied, what waits is dropped and the
    /// grant made under it is never sent. The pump revokes it at its next turn.
    fn end_lease(&self, cause: LeaseCause) {
        self.queue.clear();
        self.fence.end();
        // After the end: a grant offered meanwhile was either refused or is cleared here.
        *self.grant_slot() = None;
        self.note_lease_end(cause);
    }

    /// Records a lease end the worker made without ending the fence, such as the worker bound
    /// to a display whose identity changed. Counted once per actual end, and only while a
    /// grant of it was kept for the loop: an attempt that never granted holds no lease.
    fn note_lease_end(&self, cause: LeaseCause) {
        if self.has_grant.swap(false, Ordering::AcqRel) {
            self.lease_totals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ended(cause);
        }
    }

    /// The leases the host ended so far, with their causes.
    fn lease_totals(&self) -> LeaseTotals {
        *self
            .lease_totals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The epoch the input worker bound now starts at: `random` for the session's first grant,
    /// and after one, the epoch above every epoch a worker of the session granted (issue 214).
    /// Epochs only rise within a session: the viewer takes no grant at or below an epoch it gave
    /// up, which it does as a display switch begins, and Direct media sends none at or below one
    /// an ended attempt was granted. None when there is none to start at.
    fn next_epoch(&self, random: u64) -> Option<SessionEpoch> {
        match self.granted_epoch.load(Ordering::Acquire) {
            0 => SessionEpoch::new(random),
            granted => granted.checked_add(1).and_then(SessionEpoch::new),
        }
    }

    fn take_grant(&self) -> Option<[u8; 24]> {
        let (lease, grant) = self.grant_slot().take()?;
        if lease != self.fence.ends() {
            return None;
        }
        self.has_grant.store(true, Ordering::Release);
        Some(grant)
    }

    /// Keeps `grant`, made after `lease` attempts had ended, for the loop: unless an attempt
    /// ended since or none runs. Whether it was kept.
    fn offer(&self, lease: u64, grant: [u8; 24]) -> bool {
        let mut slot = self.grant_slot();
        if !self.is_live() || self.fence.ends() != lease {
            return false;
        }
        *slot = Some((lease, grant));
        true
    }

    /// The pump's turn on input with `worker`, which holds the lease when there is one:
    /// first a lease whose attempt ended is revoked, then what waits is handed on under the
    /// lease that follows while an attempt runs, then the grant that is due is kept for the
    /// loop. `revoked` is the count of ended attempts whose lease was revoked. Returns what
    /// the turn did.
    fn turn<W: LeasedWorker>(&self, worker: Option<&W>, revoked: &mut u64) -> Turn {
        let ends = self.fence.ends();
        if ends != *revoked {
            // A worker that cannot revoke is stopping, and its end releases what it held.
            let is_revoked = worker.is_none_or(|worker| worker.revoke_lease().is_ok());
            *revoked = ends;
            if !is_revoked {
                return Turn::WorkerStopped;
            }
        }
        if !self.is_live() {
            return Turn::Idle;
        }
        let Some(worker) = worker else {
            // No desktop to send input to: the lock screen or a duplication being recreated.
            self.queue.clear();
            return Turn::Idle;
        };
        // An attempt that ends from here on ends this lease: the worker then applies none
        // of what it is handed, also what was handed on just before the end.
        let lease = self.fence.lease(*revoked);
        while self.is_live() && !lease.has_ended() {
            let Some(packet) = self.queue.pop() else {
                break;
            };
            if !self.gate().passes(&packet) {
                continue;
            }
            if worker.enqueue_under(&packet, &lease).is_err() {
                return Turn::WorkerStopped;
            }
        }
        match worker.take_grant() {
            Ok(Some(grant)) => {
                self.granted_epoch
                    .fetch_max(grant.epoch.get(), Ordering::AcqRel);
                if self.offer(*revoked, grant.encode()) {
                    Turn::Granted
                } else {
                    Turn::Idle
                }
            }
            Ok(None) => Turn::Idle,
            Err(_) => Turn::WorkerStopped,
        }
    }

    /// The display took a new generation (unit 3 review): positions wait for a key frame of
    /// `target` captured since `since_us`, and the lease `worker` holds ends, so nothing
    /// pressed on the old picture stays held.
    fn display_changed<W: LeasedWorker>(
        &self,
        target: Option<Size>,
        since_us: i64,
        worker: Option<&W>,
    ) {
        if let Some(target) = target {
            self.gate().close(target, since_us);
        }
        if let Some(worker) = worker {
            // A worker that cannot revoke is stopping; it is replaced at the next binding.
            let _ = worker.revoke_lease();
        }
    }
}

/// What the pump asks of the input worker that holds the session's lease.
trait LeasedWorker {
    /// Ends the lease from the host's side: every held key and button is released before
    /// this returns, waiting up to 500 ms, and a new epoch starts. `Err` means the worker
    /// is stopping, and its end releases what it held.
    fn revoke_lease(&self) -> std::result::Result<(), DesktopError>;
    /// Applies one RDXI packet, waiting up to 500 ms for the worker's reply, unless `lease`
    /// has ended by the time the worker applies it.
    fn enqueue_under(&self, packet: &[u8], lease: &Lease) -> std::result::Result<(), DesktopError>;
    /// A pending input grant.
    fn take_grant(&self) -> std::result::Result<Option<Grant>, DesktopError>;
}

impl LeasedWorker for PublicInputWorker {
    fn revoke_lease(&self) -> std::result::Result<(), DesktopError> {
        PublicInputWorker::revoke_lease(self)
    }

    fn enqueue_under(&self, packet: &[u8], lease: &Lease) -> std::result::Result<(), DesktopError> {
        PublicInputWorker::enqueue_under(self, packet, lease).map(|_| ())
    }

    fn take_grant(&self) -> std::result::Result<Option<Grant>, DesktopError> {
        PublicInputWorker::take_grant(self)
    }
}

/// What one turn of the pump on input did.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Idle,
    /// A grant waits for the loop.
    Granted,
    /// The worker no longer takes input; a new one is bound at the next turn.
    WorkerStopped,
}

/// Whether input with a position reaches the desktop (unit 3 review): after the display
/// changed, the viewer's coordinates are of the picture it shows, so moves, presses and
/// wheel steps wait until a key frame of the new picture, at the new size, was accepted.
/// Releases and keys pass.
struct PositionalGate {
    /// What opens the gate; None while open.
    awaited: Option<Awaited>,
}

#[derive(Clone, Copy)]
struct Awaited {
    /// The output size of the key frame that opens the gate.
    size: Size,
    /// When the new display's generation began: a picture captured before it is the old one,
    /// which a key frame the encoder makes of its newest texture can still show (unit 6
    /// review).
    since_us: i64,
    /// A frame of the new picture was accepted, but not a key frame: one is to be asked for.
    wants_key: bool,
}

impl PositionalGate {
    fn open() -> Self {
        Self { awaited: None }
    }

    /// The display changed at `since_us`: closed until a key frame of `size`, captured since
    /// then, is accepted.
    fn close(&mut self, size: Size, since_us: i64) {
        self.awaited = Some(Awaited {
            size,
            since_us,
            wants_key: false,
        });
    }

    /// The encoder was given `size` since: a closed gate now waits for that.
    fn aim(&mut self, size: Size) {
        if let Some(awaited) = &mut self.awaited {
            awaited.size = size;
        }
    }

    /// The controller accepted a frame of `size` of a picture captured at `capture_us`.
    /// Returns whether a key frame is now wanted: a frame of the new picture came, but not
    /// as a key frame.
    fn accepted(&mut self, is_key: bool, size: Size, capture_us: i64) -> bool {
        let Some(awaited) = &mut self.awaited else {
            return false;
        };
        if size != awaited.size || capture_us < awaited.since_us {
            return false;
        }
        if is_key {
            self.awaited = None;
            return false;
        }
        awaited.wants_key = true;
        true
    }

    /// Whether a key frame of the new picture is to be asked for.
    fn wants_key(&self) -> bool {
        self.awaited.is_some_and(|awaited| awaited.wants_key)
    }

    /// The encoder took a request for a key frame.
    fn key_asked(&mut self) {
        if let Some(awaited) = &mut self.awaited {
            awaited.wants_key = false;
        }
    }

    fn passes(&self, packet: &[u8]) -> bool {
        self.awaited.is_none() || !is_positional(packet)
    }
}

/// A move, a button press or a wheel step: input that lands where the viewer's picture says.
fn is_positional(packet: &[u8]) -> bool {
    matches!(
        Packet::decode(packet).map(|packet| packet.message()),
        Ok(Message::Input(
            Action::Move(_)
                | Action::Button {
                    edge: Edge::Down,
                    ..
                }
                | Action::Wheel { .. }
        ))
    )
}

/// Whether the worker bound to the duplication of `serial`, which `has_failed` or not, is
/// to be replaced, given the serial of the binding capture publishes now: one of another
/// duplication, or none while there is no desktop (then the worker's own check ends it).
fn is_stale(serial: u64, has_failed: bool, published: Option<u64>) -> bool {
    has_failed || published.is_some_and(|published| published != serial)
}

/// The display's generation as the pump last saw it.
#[derive(Default)]
struct Generation(Option<u64>);

impl Generation {
    /// Takes `generation` as seen; whether it is another than one seen before.
    fn is_new(&mut self, generation: u64) -> bool {
        self.0
            .replace(generation)
            .is_some_and(|seen| seen != generation)
    }
}

/// The input worker that holds the session's lease, bound to one duplication.
struct Bound {
    worker: PublicInputWorker,
    serial: u64,
    /// Whether the lease this worker held was already counted in the input log, so a display
    /// change followed by its replacement is one revocation, not two.
    counted_revocation: bool,
}

/// The session's input pump, on a thread of its own.
struct Pump {
    shared: Arc<Shared>,
    worker: Option<Bound>,
    /// The count of ended attempts whose lease was revoked.
    revoked: u64,
    generation: Generation,
    pointer: PointerSampler,
    /// Bindings whose worker could not start, said once.
    has_said_unbound: bool,
    outputs: OutputWatch,
    /// The application window the pump follows, in a session that settled `app-window`.
    app: Option<app_window::AppFollow>,
}

impl Pump {
    fn spawn(shared: &Arc<Shared>) -> std::io::Result<std::thread::JoinHandle<bool>> {
        let pump = Self {
            shared: Arc::clone(shared),
            worker: None,
            revoked: 0,
            generation: Generation::default(),
            pointer: PointerSampler::default(),
            has_said_unbound: false,
            outputs: OutputWatch::default(),
            app: shared.app.as_ref().map(app_window::AppFollow::new),
        };
        std::thread::Builder::new()
            .name("rdx-win-direct-input".into())
            .spawn(move || pump.run())
    }

    /// Runs until the session stops; whether its input closed as it should.
    fn run(mut self) -> bool {
        while !self.shared.is_stopping() {
            self.turn();
            self.shared.bell.wait(PUMP_TICK);
        }
        self.finish()
    }

    fn turn(&mut self) {
        if self.shared.feed.has_ended() {
            self.shared.fail(CAPTURE_FAILED);
            return;
        }
        let looked = self
            .shared
            .displays
            .as_ref()
            .and_then(|displays| self.outputs.look(displays));
        self.follow_display();
        let attached = self
            .shared
            .attached()
            .as_ref()
            .map(|attached| (Arc::clone(&attached.encoder), attached.size));
        // Before the encoder's size: that is the window's size as it is now.
        if let Some(app) = &mut self.app {
            if app.turn(&self.shared.feed) {
                self.shared.wake_loop();
            }
        }
        if let Some((encoder, had)) = attached {
            let size = self.shared.push_size(&encoder, had);
            if size != had {
                self.shared.record_size(&encoder, size);
            }
            self.ask_key(&encoder);
        }
        // After the encoder's size, so no picture of the window is encoded at another.
        if let Some(app) = &self.app {
            app.apply_hold();
        }
        if self.shared.input.is_some() {
            self.follow_input();
        }
        // After input: a switch is handed to capture once the lease it ended was revoked.
        if let Some(displays) = &self.shared.displays {
            let now = Instant::now();
            if self.outputs.turn(displays, looked, self.revoked, now) {
                self.shared.wake_loop();
            }
        }
        self.tick_cursor();
    }

    /// Follows the display and the viewer's box (unit 3 review): a new generation is a new
    /// size, so the viewer's positions wait for its first key frame and the lease ends.
    fn follow_display(&mut self) {
        let display = self.shared.feed.display();
        // What is captured: the display, or in a session of one window the window.
        let native = match &self.shared.app {
            Some(app) => app.native_size(),
            None => Some(Size {
                width: display.geometry.width,
                height: display.geometry.height,
            }),
        };
        let is_new = self.generation.is_new(display.generation);
        let rate_hz = self.shared.sampling_rate();
        let has_report = {
            let mut sizing = self.shared.sizing();
            let noted = native.is_some_and(|native| sizing.note_display(native));
            noted | sizing.note_rate(rate_hz) | sizing.due()
        };
        if has_report {
            self.shared.wake_loop();
        }
        if !is_new {
            return;
        }
        // In a session of one window a new duplication changes input's binding, not the
        // picture, which is the window's own capture: the lease ends, and positions need no
        // new key frame.
        let is_window = self.shared.app.is_some();
        if let Some(input) = &self.shared.input {
            // A new generation is another display identity. The worker bound to the old one
            // ends its lease even when the host's fence has not: count it once, before the
            // replacement worker is bound.
            if let Some(bound) = &mut self.worker {
                if !bound.counted_revocation && self.revoked == input.fence.ends() {
                    input.note_lease_end(LeaseCause::IdentityChanged);
                    bound.counted_revocation = true;
                }
            }
            let worker = self.worker.as_ref().map(|bound| &bound.worker);
            let target = self.shared.target().filter(|_| !is_window);
            input.display_changed(target, display.since_us, worker);
        }
        if is_window {
            return;
        }
        // The gate opens on a key frame, which a new picture of the same output size would
        // not otherwise bring. One of the old picture opens nothing, and a frame of the new
        // one then asks for another (`ask_key`).
        let encoder = self
            .shared
            .attached()
            .as_ref()
            .map(|attached| Arc::clone(&attached.encoder));
        if let Some(encoder) = encoder.filter(|encoder| encoder.is_running()) {
            let _ = encoder.refresh(true);
        }
    }

    /// Asks `encoder` for a key frame while the gate waits for one of the new picture.
    fn ask_key(&self, encoder: &NativeEncoder) {
        let Some(input) = &self.shared.input else {
            return;
        };
        if !input.gate().wants_key() || !encoder.is_running() {
            return;
        }
        if encoder.refresh(true) == Admission::Accepted {
            input.gate().key_asked();
        }
    }

    fn follow_input(&mut self) {
        self.follow_binding();
        let Some(input) = &self.shared.input else {
            return;
        };
        let ends = input.fence.ends();
        let worker = self.worker.as_ref().map(|bound| &bound.worker);
        let turn = input.turn(worker, &mut self.revoked);
        if input.fence.ends() != ends {
            // The lease this bound worker held was counted by the end that ended it; its
            // replacement must not count the same end again.
            if let Some(bound) = &mut self.worker {
                bound.counted_revocation = true;
            }
        }
        match turn {
            Turn::Granted => self.shared.wake_loop(),
            Turn::Idle => {}
            Turn::WorkerStopped => self.retire(),
        }
    }

    /// Binds input to the duplication capture has now (unit 3 review): a worker bound to one
    /// that was lost has ended, also without a new display generation, and a new one is
    /// started once capture publishes the binding of its successor. While there is none (the
    /// lock screen), nothing is bound and input is dropped; that never ends the session.
    fn follow_binding(&mut self) {
        let binding = self.shared.feed.binding();
        let published = binding.as_ref().map(|binding| binding.serial);
        let is_stale = self.worker.as_ref().is_some_and(|bound| {
            is_stale(bound.serial, bound.worker.failure().is_some(), published)
        });
        if is_stale {
            self.retire();
        }
        if self.worker.is_none() {
            if let Some(binding) = binding {
                self.bind(binding);
            }
        }
    }

    /// Counts the lease a worker ends with, once, when the host's fence did not already count
    /// it: a display whose identity changed, or a desktop that is no longer there to inject
    /// into. The worker is about to be retired either way.
    fn note_retired_lease(&mut self, bound: &mut Bound) {
        if bound.counted_revocation {
            return;
        }
        let Some(input) = &self.shared.input else {
            return;
        };
        if input.fence.ends() != self.revoked {
            // The host ended this lease already, and counted it then.
            bound.counted_revocation = true;
            return;
        }
        let published = self.shared.feed.binding().map(|binding| binding.serial);
        let cause = if !rdx_win_desktop::is_desktop_shared() {
            LeaseCause::DesktopNotReady
        } else if published.is_none_or(|serial| serial != bound.serial) {
            LeaseCause::IdentityChanged
        } else {
            // A worker failure with no identity or desktop change: no cause this log names.
            return;
        };
        input.note_lease_end(cause);
        bound.counted_revocation = true;
    }

    fn bind(&mut self, binding: DisplayBinding) {
        let Some(input) = &self.shared.input else {
            return;
        };
        let mut epoch = [0u8; 8];
        let started = getrandom::getrandom(&mut epoch)
            .ok()
            .and_then(|()| input.next_epoch(u64::from_ne_bytes(epoch)))
            .and_then(|epoch| match &self.shared.app {
                // Input of a session of one window lands only on that window.
                Some(app) => PublicInputWorker::start_aimed(binding.binding, epoch, app.aim()).ok(),
                None => PublicInputWorker::start(binding.binding, epoch).ok(),
            })
            .filter(|worker| worker.connected(true).is_ok());
        match started {
            Some(worker) => {
                self.worker = Some(Bound {
                    worker,
                    serial: binding.serial,
                    counted_revocation: false,
                });
                self.has_said_unbound = false;
            }
            None if !self.has_said_unbound => {
                self.has_said_unbound = true;
                crate::direct_media::log_note(
                    "direct media: input could not be bound to the desktop; retrying",
                );
            }
            None => {}
        }
    }

    /// Ends the worker that held the lease. One bound to a duplication that was lost may not
    /// confirm its releases: that is said, and is no fault of the host's.
    fn retire(&mut self) {
        let Some(mut bound) = self.worker.take() else {
            return;
        };
        self.note_retired_lease(&mut bound);
        let stopped = bound.worker.stop(INPUT_STOP_LIMIT);
        self.tally(&bound);
        if stopped.is_err() {
            crate::direct_media::log_note(
                "direct media: input bound to a lost desktop ended without confirming its releases",
            );
        }
    }

    /// Adds what a stopped worker counted to the session's totals.
    fn tally(&self, bound: &Bound) {
        self.shared.add_input_tally(bound.worker.input_tally());
    }

    /// Samples the pointer and has capture draw it while the viewer does not (§4.8).
    fn tick_cursor(&mut self) {
        let is_visible = self.pointer.sample();
        let shape = self.pointer.shape.as_ref();
        let mut has_changed = false;
        let draws = {
            let mut cursor = self
                .shared
                .cursor
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            cursor.tick(|known| {
                let sampled = viewer_sample(known, is_visible, shape);
                has_changed = sampled.is_some();
                sampled
            })
        };
        match &self.shared.app {
            Some(app) => app.set_draws_cursor(draws),
            None => self.shared.feed.set_draw_pointer(draws),
        }
        if has_changed {
            self.shared.wake_loop();
        }
    }

    /// The session ended: the worker stops and releases what it held. Whether it confirmed
    /// that, unless it had already ended by itself.
    fn finish(mut self) -> bool {
        if let Some(input) = &self.shared.input {
            input.queue.clear();
        }
        let Some(mut bound) = self.worker.take() else {
            return true;
        };
        let had_ended = bound.worker.failure().is_some();
        let stopped = bound.worker.stop(INPUT_STOP_LIMIT);
        self.tally(&bound);
        if stopped.is_err() && had_ended {
            crate::direct_media::log_note(
                "direct media: input bound to a lost desktop ended without confirming its releases",
            );
        }
        stopped.is_ok() || had_ended
    }
}

/// The system pointer and its image, rendered once per change of cursor.
#[derive(Default)]
struct PointerSampler {
    handle: Option<u64>,
    shape: Option<PointerShape>,
}

impl PointerSampler {
    /// Reads the pointer; whether it is visible.
    fn sample(&mut self) -> bool {
        let pointer = rdx_win_desktop::cursor::pointer();
        if let Some(pointer) = pointer.filter(|pointer| self.handle != Some(pointer.handle)) {
            self.handle = Some(pointer.handle);
            self.shape = rdx_win_desktop::cursor::shape(pointer.handle).map(PointerShape::new);
        }
        pointer.is_some_and(|pointer| pointer.visible)
    }
}

mod app_window;
mod displays;
#[cfg(test)]
mod tests;
