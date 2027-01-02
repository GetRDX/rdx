//! The loop of a desktop session without a WebRTC peer (the standalone Direct session design,
//! "Host: peerless loop and access"; docs/direct.md).
//!
//! The session was let in by the usual admission and is given to this loop, which cannot
//! make one. It carries the session's `direct` signals between the viewer and the Direct
//! media controller, carries the negotiated cursor and clipboard, sends input grants over
//! UDP, and ends when either side says
//! so, when the host stops, or when the session says that its peer may stay no longer.
//!
//! Each turn, in this order:
//!
//! 1. Signaling writes that have finished are observed.
//! 2. A disconnect that was both sent and received ends the session cleanly.
//! 3. The session is asked whether its peer may still use it. This stands below the clean end
//!    because it also fails once the transport failed, which a peer's connection may do once
//!    both sides said their disconnect.
//! 4. A session that is being stopped begins its shutdown.
//! 5. The host's sound setting is followed: a session that stops sharing sound says so
//!    with AUDIO_STATE before its lane encodes nothing more, and goes by the change once no
//!    block of its lane is on its way.
//! 6. The address list is set when it changed, and the controller's actions are drained:
//!    its DM messages go out as `direct` signals, in order, its QUALITY_STATE as `control`,
//!    newest first, the quality scale goes to the main thread's viewport and the capture it
//!    applied comes back, and the rest goes to the encoder.
//! 7. In a session that settled `displays`, the display switch turns: a new list, the switch in
//!    progress and the viewer's newest DISPLAY_SELECT (the display-switch design, section 5).
//!    In a session that settled `app-window`, its window turns: the size the viewer asked for
//!    goes to the host and the window's state is taken; a window that ended ends the session
//!    once the viewer was told why (the app-stream design).
//! 8. The newest input grant goes out over UDP, unless the switch holds input until the viewer
//!    shows the new picture.
//! 9. APP_WINDOW_STATE, then DISPLAY_STATE, go out as `control` ahead of the cursor relay and
//!    QUALITY_STATE.
//! 10. The loop waits for a signal, a wake or its next deadline.
//!
//! Whatever ends the loop, Direct media is stopped before it returns: the controller stops,
//! the encoder is released, every listener closes and the input lease ends. No video and no
//! input crosses after the answer that ended access.

#[cfg(feature = "direct-audio")]
use crate::audio_feed::AudioFeed;
#[cfg(all(test, target_os = "macos"))]
use crate::development_session::Shared;
use crate::{
    audio_setting::SoundSession,
    clipboard_session::{DirectClipboard, HostClipboard},
    direct_media::{log_note, DirectReport, DirectSession, Peerless},
    direct_mic::{DirectMic, MicStep},
    direct_paths::Offer,
    mic_setting::MicSession,
    virtual_mic::{platform_backend, VirtualMicBackend},
};
use rdx_direct_media::{host::Capture, GrantError, PathEntry};
use rdx_host::media_primitives::sender_wait::{
    EventWait, SenderWake, Woken, POLL_INTERVAL, SAFETY_CAP,
};
use rdx_host::{
    app_window::{AppWindow, AppWindowPlatform},
    display_switch::{DisplayPlatform, DisplaySwitch},
    stills::{Resolved, StillPlatform, Stills},
};
use rdx_input::{app_window, audio::HostAudioState, displays, mic::MicState};
use rdx_session::{
    clipboard::ClipboardMessage,
    still::{StillMessage, StillReason, StillTarget},
    SendReceipt, Session, Signal,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::time::Instant;

type Result<T> = std::result::Result<T, &'static str>;

/// What the loop asks of the host it runs in (the Windows Direct host design, §3): the macOS
/// development host's `development_session::Shared`, and the Windows host's own state. Every
/// method answers at once and takes brief locks only; the cursor's, which the host holds
/// while it samples, is only tried.
pub(crate) trait PeerlessHost {
    /// The wake every producer of the host's state signals from here on.
    fn attach_direct_wake(&self, wake: SenderWake);

    #[cfg(feature = "direct-audio")]
    fn audio_feed(&self) -> Arc<AudioFeed>;

    #[cfg(feature = "direct-audio")]
    fn ensure_sound_capture(&self) {}

    /// Whether this session is being stopped.
    fn is_stopping(&self) -> bool;

    /// Whether the host itself is stopping, which is why this session is being stopped.
    fn is_host_stopping(&self) -> bool;

    /// The capture as the host applied it since the last call, for
    /// `HostController::set_capture`, at the sampling rate in force.
    fn take_quality_capture(&self) -> Option<Capture>;

    /// The rate capture samples at, 0 while unknown.
    fn sampling_fps(&self) -> u32;

    /// SetQuality's long edge, in permille of native, for the host to compose with the
    /// viewer's box.
    fn set_quality_scale(&self, long_edge_permille: u16);

    /// A Direct attempt validated its source: input may be taken.
    fn direct_attempt_started(&self);

    /// A Direct attempt that had validated ended, whatever ended it: input is no longer
    /// connected and its lease ends with it, releasing every held key and button.
    fn direct_attempt_ended(&self);

    /// The grant to send over UDP: the newest the host made, unless an attempt has ended
    /// since it was made.
    fn take_direct_grant(&self) -> Option<[u8; 24]>;

    /// The cursor relay's next message after `mode`, the viewer's cursor mode message when
    /// one waits; None when the host is sampling the cursor right now, which the loop asks
    /// again for shortly.
    fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>>;

    /// One reliable RDXI message of the viewer that the loop does not read itself, as the
    /// session's `control` signal carried it. Anything the host has no use for ends the
    /// session.
    fn receive_direct_control(&self, message: &[u8]) -> Result<()>;

    /// The host's displays, for a session that settled `displays` (the display-switch design,
    /// section 5); None for a host that switches none, whose sessions show the main display.
    fn displays(&self) -> Option<&dyn DisplayPlatform> {
        None
    }

    /// The application window of a session that settled `app-window` (the app-stream design);
    /// None for a host that shows no single window, whose sessions show a display.
    fn app_window(&self) -> Option<&dyn AppWindowPlatform> {
        None
    }

    /// The host's stills, for a session that settled `stills` (the native-screenshot design);
    /// None for a host that takes none, which never offers the feature.
    fn stills(&self) -> Option<&dyn StillPlatform> {
        None
    }

    /// Updates whether a remote viewer's microphone is actively live on this session, driving
    /// the host viewing notice and menu bar status.
    fn set_mic_active(&self, _active: bool) {}

    /// Virtual microphone backend for this host. Defaults to the platform's backend.
    fn virtual_mic_backend(&self) -> Arc<dyn VirtualMicBackend> {
        platform_backend()
    }
}

/// What one ask of the cursor relay gave: a message for the `control` lane, and how soon to
/// ask again.
pub(crate) struct CursorPoll {
    pub message: Option<Vec<u8>>,
    pub within: Option<Duration>,
}

/// How long a shutdown waits for both disconnects: enough for a live viewer's reply while keeping
/// same-peer reconnect takeover fast when the old socket is half-open.
const DISCONNECT_WAIT: Duration = Duration::from_secs(2);

/// How long a session may go without a validated attempt from its acceptance (the
/// standalone Direct session design, "Host: peerless loop and access").
const STARTUP_WAIT: Duration = Duration::from_secs(30);

/// How long a session whose previous Direct media attempt ended may stay idle with no active
/// attempt and no signaling traffic before ending so a half-open dead peer cannot hold the host.
const POST_ATTEMPT_IDLE_WAIT: Duration = Duration::from_secs(20);

/// How long a session that holds a list goes on while its host has no address at all to
/// offer: the time the design gives a session without a presenting attempt before it fails
/// ("The session fails when 30 s pass without an attempt presenting").
const NO_ADDRESS_WAIT: Duration = Duration::from_secs(30);

/// The times one session is held to.
pub(crate) struct Limits {
    /// A session with no validated attempt by then ends with `startup_timeout`.
    pub startup: Instant,
    /// How long a session stays idle after its last validated attempt ended without a new attempt
    /// or signaling traffic before ending with `idle_timeout`.
    pub post_attempt_idle: Duration,
    /// How long the session keeps the list it holds while no interface of the host reports
    /// an address.
    pub without_addresses: Duration,
}

impl Limits {
    /// Of a session that was accepted now.
    pub(crate) fn from_now() -> Self {
        Self {
            startup: Instant::now() + STARTUP_WAIT,
            post_attempt_idle: POST_ATTEMPT_IDLE_WAIT,
            without_addresses: NO_ADDRESS_WAIT,
        }
    }
}

/// How long a session that stops sharing sound waits for room in its `control` lane to say
/// so before its lane stops all the same: well within the 2 s a host takes to stop sound
/// (the Direct audio design, §5.6).
const AUDIO_OFF_WAIT: Duration = Duration::from_secs(1);

/// The stage of a shutdown that the viewer neither answered nor closed on.
const DISCONNECT_TIMEOUT: &str = "disconnect_timeout";

/// The most DM messages that may wait for room in the session's `direct` lane. A viewer may
/// send 32 a second and the controller answers each with at most a few, so more than this
/// wait only behind a connection that takes nothing, and such a session ends.
const BACKLOG_LIMIT: usize = 128;

/// The RDXI header of a QUALITY_REQUEST: wire version 1, kind 0x44.
const QUALITY_REQUEST_HEADER: [u8; 6] = [
    b'R',
    b'D',
    b'X',
    b'I',
    1,
    rdx_input::quality::KIND_QUALITY_REQUEST,
];

fn is_quality_request(message: &[u8]) -> bool {
    message.starts_with(&QUALITY_REQUEST_HEADER)
}

/// The RDXI header of a MIC_REQUEST: wire version 1, kind 0x49.
const MIC_REQUEST_HEADER: [u8; 6] = [b'R', b'D', b'X', b'I', 1, rdx_input::mic::KIND_MIC_REQUEST];

fn is_mic_request(message: &[u8]) -> bool {
    message.starts_with(&MIC_REQUEST_HEADER)
}

/// The kind of a DISPLAY_SELECT or DISPLAY_READY, by its RDXI header, whose version its
/// decoder checks.
/// The kind of an APP_OPEN or APP_WINDOW_SIZE; None for any other message.
fn app_window_kind(message: &[u8]) -> Option<u8> {
    let kind = *message.get(5)?;
    let is_app = kind == app_window::KIND_APP_OPEN || kind == app_window::KIND_APP_WINDOW_SIZE;
    (message.starts_with(b"RDXI") && is_app).then_some(kind)
}

fn display_kind(message: &[u8]) -> Option<u8> {
    let kind = *message.get(5)?;
    let is_display = kind == displays::KIND_DISPLAY_SELECT || kind == displays::KIND_DISPLAY_READY;
    (message.starts_with(b"RDXI") && is_display).then_some(kind)
}

/// What became of the input grants the session's controller yielded. Only `sent` went out;
/// every other count is a grant that was not sent, which is no fault of the session.
#[derive(Default)]
struct Grants {
    sent: u64,
    /// Held back by the reply budget (docs/direct.md §6.4).
    over_budget: u64,
    paused: u64,
    /// Made under an epoch whose lease had ended with an attempt. None is expected: a grant
    /// that waited when an attempt ended is dropped before it gets here.
    epoch_ended: u64,
    no_attempt: u64,
    other: u64,
}

impl Grants {
    fn count(&mut self, sent: std::result::Result<(), GrantError>) {
        let count = match sent {
            Ok(()) => &mut self.sent,
            Err(GrantError::OverBudget) => &mut self.over_budget,
            Err(GrantError::Paused) => &mut self.paused,
            Err(GrantError::EpochEnded) => &mut self.epoch_ended,
            Err(GrantError::NoAttempt) => &mut self.no_attempt,
            Err(_) => &mut self.other,
        };
        *count += 1;
    }

    /// One note of counts for the host log's `direct_media` category.
    fn note(&self) -> String {
        format!(
            "direct media: session without a peer, grants sent={} over_budget={} paused={} \
             epoch_ended={} no_attempt={} other={}",
            self.sent, self.over_budget, self.paused, self.epoch_ended, self.no_attempt, self.other
        )
    }
}

/// How a session without a WebRTC peer ended.
pub(crate) struct Ended {
    /// `Ok` for a clean end: both sides said their disconnect, or the connection went once
    /// the session's shutdown had begun. Otherwise the stage that failed; the session says
    /// whether it was for access.
    pub result: Result<()>,
    pub report: DirectReport,
    pub cleanup_confirmed: bool,
}

/// Which write a receipt is of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Write {
    Direct,
    Control,
    /// An APP_WINDOW_STATE, on the `control` lane.
    AppState,
    Clipboard,
    /// A still signal, on the still lane, whose end of write wakes the loop.
    Still,
    Stopped,
    Disconnect,
}

impl Write {
    fn stage(self) -> &'static str {
        match self {
            Self::Direct => "send_direct",
            Self::Control | Self::AppState => "send_control",
            Self::Clipboard => "send_clipboard",
            Self::Still => "send_still",
            Self::Stopped => "send_stopped",
            Self::Disconnect => "send_disconnect",
        }
    }
}

struct Shutdown {
    deadline: Instant,
    sent: bool,
    received: bool,
}

struct Loop<'a, H: PeerlessHost> {
    session: &'a mut Session,
    shared: &'a H,
    offer: Offer,
    direct: DirectSession,
    /// The session's Direct media totals, once it was stopped.
    report: Option<DirectReport>,
    /// Writes whose completion was not observed yet. A receipt is never dropped unobserved
    /// while the session goes on: that would fail the session.
    writes: VecDeque<(SendReceipt, Write)>,
    /// DM messages the controller gave that wait for room in the `direct` lane, in order.
    backlog: VecDeque<Vec<u8>>,
    cursor_modes: VecDeque<Vec<u8>>,
    cursor_pending: Option<Vec<u8>>,
    /// The newest QUALITY_STATE, waiting for the control lane: a newer one replaces it.
    quality_pending: Option<Vec<u8>>,
    /// What the last AUDIO_STATE said, or sending before the first: what a viewer takes
    /// of a session's sound until the host says otherwise (the Direct audio design, §5.6).
    audio_said: HostAudioState,
    /// The host's sound setting as this session goes by it, when it may carry sound.
    sound: Option<SoundSession>,
    /// The session follows a change of the setting that it has not gone by yet: since
    /// when it waits to say off, or for its lane's last block to be on its way.
    sharing_since: Option<Instant>,
    /// Reverse viewer-to-host microphone state machine when `microphone` settled.
    mic: Option<DirectMic>,
    /// The newest `0x8d` MIC_STATE waiting for the `control` lane; a newer one replaces it.
    mic_pending: Option<MicState>,
    clipboard: Option<DirectClipboard>,
    clipboard_incoming: Option<ClipboardMessage>,
    clipboard_pending: Option<ClipboardMessage>,
    /// The list the controller holds.
    offered: Vec<PathEntry>,
    /// The turn of the route setting that list was made by, or was last found to go by.
    offered_turn: u64,
    /// Since when the host has had no address to offer in the place of that list.
    without_addresses: Option<Instant>,
    /// How many attempts validated and how many of those ended, as the shared state was told.
    attempts: (u64, u64),
    /// Since when no Direct media attempt has been running after a prior validated attempt ended
    /// (reset on incoming signaling traffic, cleared once a new attempt validates).
    idle_since: Option<Instant>,
    shutdown: Option<Shutdown>,
    grants: Grants,
    limits: Limits,
    /// The display switch of a session that settled `displays` on a host that has a platform
    /// for it, and the start of the clock it runs on.
    displays: Option<DisplaySwitch>,
    /// The application window of a session that settled `app-window` on a host that shows one,
    /// on the same clock.
    app_window: Option<AppWindow>,
    /// The stills of a session that settled `stills` on a host that takes them, on the same
    /// clock.
    stills: Option<Stills>,
    origin: Instant,
    policy: rdx_host::tailscale_policy::SessionPolicy,
    host_tailscale_route: Option<rdx_direct_media::host::TailscaleRoute>,
    tailscale_path_checked_at: Option<Instant>,
}

/// The host's settings as one session goes by them.
/// Why a host asks one of its sessions to end, as its loop tells the session's media thread.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Nothing asked yet.
    Running,
    /// The host stops: its viewer is told the host stopped.
    Host,
    /// The person at the host ended this session (the viewing notice's Disconnect), and
    /// hosting goes on: its viewer is told the host ended the session, not that it stopped.
    Session,
}

/// Waits until the host asks its session to end, and says why. A host that can no longer say
/// anything (its side of the channel is gone) is stopping.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) async fn asked_to_end(stop: &mut tokio::sync::watch::Receiver<Stop>) -> Stop {
    loop {
        let asked = *stop.borrow_and_update();
        if asked != Stop::Running {
            return asked;
        }
        if stop.changed().await.is_err() {
            return Stop::Host;
        }
    }
}

pub(crate) struct Settings {
    /// The lists of addresses the session may be offered, by the route setting.
    pub offer: Offer,
    /// The host's sound setting, in a session that may carry sound.
    pub sound: Option<SoundSession>,
    /// The host's reverse-microphone setting, in a session that may accept viewer mic audio.
    pub mic: Option<MicSession>,
}

/// Runs the session until it ends. `settings` give the lists it may be offered and whether
/// it shares sound, `direct` is its Direct media, already bound to the admitted connection,
/// and `clipboard` is the host broker moved to a blocking worker when negotiated. `wake` is
/// what every producer of the shared state wakes, and `limits` are the times it is held to.
///
/// When this returns, Direct media has stopped. The caller then closes the session, which
/// waits for the word the session itself writes when it ended for access.
pub(crate) async fn run<H: PeerlessHost>(
    session: &mut Session,
    shared: &Arc<H>,
    settings: Settings,
    mut direct: DirectSession,
    clipboard: HostClipboard,
    wake: SenderWake,
    limits: Limits,
) -> Ended {
    let Settings { offer, sound, mic } = settings;
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    if matches!(
        session.peer_identity(),
        rdx_session::PeerIdentity::Tailscale(_)
    ) && session.lan_approval().is_none()
    {
        if let Some(peer_ip) = session.peer_ip() {
            rdx_host::tailscale_policy::spawn_disco_ping(peer_ip);
        }
    }
    shared.attach_direct_wake(wake.clone());
    if session.transport() == rdx_session::Transport::Direct {
        if session.features().contains(rdx_session::FEATURE_ECN) {
            direct.enable_ecn();
        }
        if session
            .features()
            .contains(rdx_session::FEATURE_V2_LOW_LATENCY)
        {
            direct.enable_compact_ping();
            direct.enable_unpadded_shards();
            direct.enable_adaptive_fec();
            if policy.should_enable_audio(session.features().contains(rdx_session::FEATURE_AUDIO)) {
                direct.enable_audio_low_data();
            }
        }
    }
    let sound = if policy.allows_audio() {
        sound
    } else {
        if let Some(sound_session) = sound {
            sound_session.went_by(sound_session.now().turn);
        }
        None
    };
    #[cfg(feature = "direct-audio")]
    if session.transport() == rdx_session::Transport::Direct
        && policy.should_enable_audio(session.features().contains(rdx_session::FEATURE_AUDIO))
    {
        if let Some(sound_session) = &sound {
            let initial_sharing = sound_session.now().shares;
            if initial_sharing {
                shared.ensure_sound_capture();
            }
            let feed = shared.audio_feed();
            direct.enable_audio(initial_sharing, |sink| {
                crate::direct_audio::AudioLane::start(sink, feed, initial_sharing)
            });
        }
    }
    if session.features().contains(rdx_session::FEATURE_QUALITY) {
        direct.enable_quality();
    }
    let settled = rdx_session::clipboard::Settled::of(session.features());
    let clipboard = policy
        .should_enable_clipboard(session.features().contains(rdx_session::FEATURE_CLIPBOARD))
        .then(|| DirectClipboard::new(clipboard.settled(settled), wake.clone()));
    if clipboard.is_some() {
        let written = wake.clone();
        session.wake_on_clipboard_written(Arc::new(move || written.wake()));
    }
    let stills = (policy
        .should_enable_stills(session.features().contains(rdx_session::FEATURE_STILLS))
        && shared.stills().is_some())
    .then(Stills::new);
    if stills.is_some() {
        // The end of each still write wakes the loop, which then writes the next: a still's
        // chunks follow each other as fast as the connection takes them, with no timer.
        let written = wake.clone();
        session.wake_on_still_written(Arc::new(move || written.wake()));
    }
    // Reverse viewer-to-host microphone (feature `microphone`): starts fail-closed with
    // `takes_mic = false` and probes the virtual mic off the session loop so `DriverMissing` or
    // `Ready` is sent immediately.
    let direct_mic = if session.transport() == rdx_session::Transport::Direct
        && policy.should_enable_mic(session.features().contains(rdx_session::FEATURE_MICROPHONE))
    {
        direct.set_takes_mic(false);
        let receiver = direct.take_mic_receiver();
        let (machine, mic_wake) = DirectMic::start(
            shared.virtual_mic_backend(),
            mic,
            receiver,
            wake.clone(),
            session.lan_approval().is_some(),
        );
        direct.set_mic_wake(mic_wake);
        Some(machine)
    } else {
        direct.set_takes_mic(false);
        if let Some(mic_session) = mic {
            mic_session.went_by(mic_session.now().turn);
        }
        None
    };
    let mic_pending = (!policy.allows_mic()
        && session.transport() == rdx_session::Transport::Direct
        && session.features().contains(rdx_session::FEATURE_MICROPHONE))
    .then_some(MicState {
        state: rdx_input::mic::MicHostState::Disallowed,
        flags: rdx_input::mic::MicStateFlags::default(),
    });
    let wait = EventWait::new(None, Some(wake));
    let mut state = Loop {
        session,
        shared: &**shared,
        offer,
        direct,
        report: None,
        writes: VecDeque::new(),
        backlog: VecDeque::new(),
        cursor_modes: VecDeque::new(),
        cursor_pending: None,
        quality_pending: None,
        audio_said: HostAudioState::Sending,
        sound,
        sharing_since: None,
        mic: direct_mic,
        mic_pending,
        clipboard,
        clipboard_incoming: None,
        clipboard_pending: None,
        offered: Vec::new(),
        offered_turn: 0,
        without_addresses: None,
        attempts: (0, 0),
        idle_since: None,
        shutdown: None,
        grants: Grants::default(),
        limits,
        displays: None,
        app_window: None,
        stills,
        origin: Instant::now(),
        policy,
        host_tailscale_route: None,
        tailscale_path_checked_at: None,
    };
    if state
        .session
        .features()
        .contains(rdx_session::FEATURE_APP_WINDOW)
        && shared.app_window().is_some()
    {
        state.app_window = Some(AppWindow::new());
    }
    if state
        .session
        .features()
        .contains(rdx_session::FEATURE_DISPLAYS)
        && shared.displays().is_some()
    {
        state.displays = Some(DisplaySwitch::new());
    }
    let result = state.drive(&wait).await;
    let result = state.settle(result);
    state.stop_media();
    state.stop_stills();
    if let Some(mic) = &mut state.mic {
        mic.finish().await;
    }
    let (clipboard_finished, cleanup_confirmed) = match &mut state.clipboard {
        Some(clipboard) => clipboard.finish().await,
        None => (Ok(()), true),
    };
    let result = result.and(clipboard_finished);
    log_note(&state.grants.note());
    let mut report = state.report.take().unwrap_or_default();
    report.displays = state.displays.as_ref().map(DisplaySwitch::totals);
    report.peerless = Some(Peerless {
        paths_offered: state.offered.len() as u64,
        grants_sent: state.grants.sent,
    });
    Ended {
        result,
        report,
        cleanup_confirmed,
    }
}

impl<H: PeerlessHost> Loop<'_, H> {
    async fn drive(&mut self, wait: &EventWait) -> Result<()> {
        loop {
            tokio::task::yield_now().await;
            self.complete_writes()?;
            if self.is_over()? {
                return Ok(());
            }
            if self.shutdown.is_none() && self.shared.is_stopping() {
                self.begin_shutdown(false)?;
            }
            self.follow_sharing()?;
            self.poll_mic();
            if self.shutdown.is_none() {
                if self.attempts.0 == 0 && Instant::now() >= self.limits.startup {
                    return Err("startup_timeout");
                }
                if let Some(since) = self.idle_since {
                    if Instant::now() >= since + self.limits.post_attempt_idle {
                        return Err("idle_timeout");
                    }
                }
                self.offer_paths()?;
            }
            let direct_within = self.poll_direct();
            self.turn_displays()?;
            self.turn_app_window()?;
            self.turn_stills();
            self.send_backlog()?;
            self.send_grant();
            self.send_app_state()?;
            self.send_app_icon()?;
            self.send_display_state()?;
            let cursor_within = self.send_cursor()?;
            self.send_quality()?;
            self.send_audio_state()?;
            self.send_mic_state()?;
            self.send_clipboard()?;
            self.send_still()?;
            let within = [direct_within, cursor_within].into_iter().flatten().min();
            self.receive(wait, within).await?;
        }
    }

    /// Observes every write that has finished, in whatever order the lanes wrote them.
    fn complete_writes(&mut self) -> Result<()> {
        let mut index = 0;
        while let Some((receipt, write)) = self.writes.get_mut(index) {
            let stage = write.stage();
            if receipt.try_complete().map_err(|_| stage)?.is_none() {
                index += 1;
                continue;
            }
            let done = self.writes.remove(index).map(|(_, write)| write);
            if let (Some(Write::Disconnect), Some(shutdown)) = (done, &mut self.shutdown) {
                shutdown.sent = true;
            }
        }
        Ok(())
    }

    /// Whether both sides said their disconnect: the clean end. An error when the shutdown
    /// ran out of time, or when the session says that it may not go on: its peer's access
    /// ended, or its connection failed.
    fn is_over(&mut self) -> Result<bool> {
        if let Some(shutdown) = &self.shutdown {
            if shutdown.sent && shutdown.received {
                return Ok(true);
            }
            if Instant::now() >= shutdown.deadline {
                return Err(DISCONNECT_TIMEOUT);
            }
        }
        match self.session.check_access() {
            Ok(()) => Ok(false),
            Err(rdx_session::Error::InvalidProtocol) => Err("signal_protocol"),
            Err(_) => Err("receive_signal"),
        }
    }

    /// What the loop ended with, as the session's end. A connection that went once the
    /// shutdown had begun is a clean end: the session was ending by one side's word, and a
    /// viewer may close on its own disconnect, or on the host's, without waiting for the
    /// other. A session that ended for its peer's access is never that, and neither is a
    /// viewer that kept the connection and never answered.
    fn settle(&self, result: Result<()>) -> Result<()> {
        let is_shutting_down = self.shutdown.is_some();
        match result {
            Err(stage)
                if !matches!(
                    stage,
                    DISCONNECT_TIMEOUT
                        | "signal_protocol"
                        | "cursor_mode_invalid"
                        | "clipboard_protocol"
                        | "mic_invalid"
                ) && is_shutting_down =>
            {
                match self.session.access_end() {
                    Some(_) => Err(stage),
                    None => Ok(()),
                }
            }
            other => other,
        }
    }

    /// Stops Direct media once without blocking the Tokio session loop: immediately clears
    /// `takes_mic`, `mic_wake`, active-mic notice, flushes & mutes playout, calls `direct.finish`
    /// (stopping video, input, forward audio, and UDP listeners), and signals the mic worker to
    /// close in the background (joined off-Tokio via `mic.finish().await` at session exit).
    fn stop_media(&mut self) {
        self.mic_pending = None;
        self.direct.set_takes_mic(false);
        self.direct.set_mic_wake(None);
        self.shared.set_mic_active(false);
        if let Some(mic) = &mut self.mic {
            let step = mic.begin_stop();
            self.apply_mic_step(step);
        }
        if self.report.is_some() {
            return;
        }
        let report = self.direct.finish(rdx_direct_media::now_us());
        self.report = Some(report);
        self.follow_attempts();
    }

    /// Stops Direct media and says the session's disconnect. A host that is stopping says so
    /// first, with the session's own word for it, unless the viewer said its disconnect
    /// already. Nothing else is written after this.
    fn begin_shutdown(&mut self, received: bool) -> Result<()> {
        self.stop_media();
        self.backlog.clear();
        self.cursor_modes.clear();
        self.cursor_pending = None;
        self.quality_pending = None;
        self.clipboard_incoming = None;
        self.clipboard_pending = None;
        if let Some(clipboard) = &self.clipboard {
            clipboard.stop();
        }
        self.stop_stills();
        if !received && self.shared.is_host_stopping() {
            let receipt = self.session.enqueue_host_stopped();
            let receipt = receipt.map_err(|_| Write::Stopped.stage())?;
            self.writes.push_back((receipt, Write::Stopped));
        }
        let receipt = self.session.enqueue(Signal::Disconnect);
        let receipt = receipt.map_err(|_| Write::Disconnect.stage())?;
        self.writes.push_back((receipt, Write::Disconnect));
        self.shutdown = Some(Shutdown {
            deadline: Instant::now() + DISCONNECT_WAIT,
            sent: false,
            received,
        });
        Ok(())
    }

    /// Gives the controller the list this session may be offered when it changed, and says
    /// which setting the controller's list now goes by. The controller withdraws an address
    /// that a new list leaves out in that very call.
    ///
    /// A list cannot say that nothing is left to offer, so the controller keeps the one it
    /// holds when the session may be offered none. It may keep that list for a while in one
    /// case only: no interface of the host reported an address, as while one changes
    /// networks, under the very setting the list was made by. The session then goes on with
    /// the list it holds, whose attempt fails and is tried again by itself, and ends only
    /// when that lasts past its limit. Until then it is not said to go by a later setting
    /// than the one its list was made by.
    ///
    /// In every other case the session ends at once, because the list it holds may name an
    /// address that the setting no longer allows it: the route setting left it none, the
    /// setting changed since the list was made, whatever the interfaces say now, or the
    /// controller did not take a list that names addresses. A change of the setting ends no
    /// session that joined over LAN, whose lists it does not make.
    fn offer_paths(&mut self) -> Result<()> {
        let listed = self.offer.list();
        let lists_nothing = listed.entries.is_empty();
        let mut is_held = listed.entries == self.offered;
        if !is_held && self.direct.set_paths(&listed.entries).is_ok() {
            self.offered = listed.entries;
            is_held = true;
        }
        // A controller that holds no list offers nothing, which no setting forbids.
        if is_held || self.offered.is_empty() {
            self.without_addresses = None;
            self.offered_turn = listed.turn;
            self.offer.went_by(listed.turn);
            return Ok(());
        }
        if listed.is_narrowed_to_none {
            log_note("direct media: the route setting leaves no address; the session ends");
            return self.begin_shutdown(false);
        }
        let is_same_setting = listed.turn == self.offered_turn || !self.offer.is_routed();
        let is_only_without_addresses = lists_nothing && is_same_setting;
        if !is_only_without_addresses {
            log_note("direct media: the list in use could not be replaced; the session ends");
            return self.begin_shutdown(false);
        }
        let since = *self.without_addresses.get_or_insert_with(Instant::now);
        if since.elapsed() >= self.limits.without_addresses {
            log_note("direct media: no address is left to offer; the session ends");
            return self.begin_shutdown(false);
        }
        Ok(())
    }

    fn sync_host_tailscale_route(&mut self) {
        if !matches!(
            self.session.peer_identity(),
            rdx_session::PeerIdentity::Tailscale(_)
        ) {
            return;
        }
        let now = Instant::now();
        if let Some(checked_at) = self.tailscale_path_checked_at {
            if now.saturating_duration_since(checked_at) < Duration::from_millis(250) {
                return;
            }
        }
        self.tailscale_path_checked_at = Some(now);
        let route =
            rdx_host::tailscale_policy::map_peer_path(self.session.tailscale_path().as_ref());
        if route != self.host_tailscale_route {
            self.host_tailscale_route = route;
            self.direct.set_host_tailscale_route(route);
        }
    }

    /// Runs the controller and its timers, keeps its DM messages in order for the `direct`
    /// lane, and returns how soon it must run again. Nothing once Direct media was stopped.
    fn poll_direct(&mut self) -> Option<Duration> {
        if self.report.is_some() {
            return None;
        }
        self.sync_host_tailscale_route();
        if let Some(capture) = self.shared.take_quality_capture() {
            self.direct.set_capture(capture);
        }
        let backlog = &mut self.backlog;
        let within = self.direct.poll(
            rdx_direct_media::now_us(),
            self.shared.sampling_fps(),
            &mut |message| backlog.push_back(message),
        );
        if let Some(scale) = self.direct.take_quality_scale() {
            self.shared.set_quality_scale(scale);
        }
        if let Some(state) = self.direct.take_quality_state() {
            self.quality_pending = Some(state);
        }
        self.follow_attempts();
        within
    }

    /// Tells the shared state of every attempt that ended and of one that validated since
    /// it was last told. Every end ends the lease, and control is connected only while an
    /// attempt that validated has not ended.
    fn follow_attempts(&mut self) {
        let (started, stopped) = self.direct.captures();
        if stopped != self.attempts.1 {
            self.shared.direct_attempt_ended();
            if let Some(mic) = &mut self.mic {
                let step = mic.on_attempt_ended();
                self.apply_mic_step(step);
            }
        }
        if started != self.attempts.0 && started > stopped {
            self.shared.direct_attempt_started();
        }
        if started > stopped {
            self.idle_since = None;
        } else if started >= 1 && self.idle_since.is_none() {
            self.idle_since = Some(Instant::now());
        }
        self.attempts = (started, stopped);
    }

    /// Offers the waiting DM messages to the `direct` lane in order. A full lane keeps the
    /// rest for a later turn.
    fn send_backlog(&mut self) -> Result<()> {
        if self.backlog.len() > BACKLOG_LIMIT {
            return Err("direct_backlog");
        }
        while let Some(message) = self.backlog.front() {
            let sent = self.session.enqueue_direct(message);
            let Some(receipt) = sent.map_err(|_| Write::Direct.stage())? else {
                break;
            };
            self.writes.push_back((receipt, Write::Direct));
            self.backlog.pop_front();
        }
        Ok(())
    }

    /// The newest grant of the mailbox rides UDP, where every refusal is only counted. While
    /// a display switch holds input, the grant waits in the mailbox for DISPLAY_READY.
    fn send_grant(&mut self) {
        let is_held = self
            .displays
            .as_ref()
            .is_some_and(DisplaySwitch::is_input_held);
        if self.shutdown.is_some() || is_held || !self.policy.allows_input() {
            return;
        }
        if let Some(grant) = self
            .policy
            .should_send_grant(self.shared.take_direct_grant())
        {
            self.grants.count(self.direct.send_grant(grant));
        }
    }

    /// One turn of the display switch, once the shutdown has not begun. Its error ends the
    /// session: no display could be shown for the machine's limit.
    fn turn_displays(&mut self) -> Result<()> {
        let (Some(machine), Some(platform)) = (&mut self.displays, self.shared.displays()) else {
            return Ok(());
        };
        if self.shutdown.is_some() {
            return Ok(());
        }
        let direct = &mut self.direct;
        machine.turn(self.origin.elapsed(), platform, &mut || {
            direct.begin_layout()
        })
    }

    /// One turn of the application window, once the shutdown has not begun: a window that ended
    /// begins the shutdown once its state was written, or its wait for that ran out. Its error
    /// ends the session: the viewer named no application in time.
    fn turn_app_window(&mut self) -> Result<()> {
        let (Some(machine), Some(platform)) = (&mut self.app_window, self.shared.app_window())
        else {
            return Ok(());
        };
        if self.shutdown.is_some() {
            return Ok(());
        }
        let now = self.origin.elapsed();
        machine.turn(now, platform)?;
        let is_written = !self
            .writes
            .iter()
            .any(|(_, write)| *write == Write::AppState);
        if machine.is_ended(now, is_written) {
            log_note("app window: the window ended; the session ends");
            return self.begin_shutdown(false);
        }
        Ok(())
    }

    /// The APP_WINDOW_STATE the window owes goes out once no other `control` write is in
    /// flight, ahead of DISPLAY_STATE; one that finds no room waits, still owed.
    fn send_app_state(&mut self) -> Result<()> {
        let Some(machine) = &mut self.app_window else {
            return Ok(());
        };
        let is_lane_busy = self
            .writes
            .iter()
            .any(|(_, write)| matches!(write, Write::Control | Write::AppState));
        if self.shutdown.is_some() || is_lane_busy {
            return Ok(());
        }
        let now = self.origin.elapsed();
        let Some(state) = machine.state_due(now) else {
            return Ok(());
        };
        let sent = self.session.enqueue_control(&state);
        if let Some(receipt) = sent.map_err(|_| Write::AppState.stage())? {
            self.writes.push_back((receipt, Write::AppState));
            machine.state_sent(now);
        }
        Ok(())
    }

    /// The next APP_ICON chunk of the application's icon goes out once no other `control`
    /// write is in flight, behind APP_WINDOW_STATE and ahead of DISPLAY_STATE; one that finds
    /// no room waits, still owed. At most a few go, once a session.
    fn send_app_icon(&mut self) -> Result<()> {
        let Some(machine) = &mut self.app_window else {
            return Ok(());
        };
        let is_lane_busy = self
            .writes
            .iter()
            .any(|(_, write)| matches!(write, Write::Control | Write::AppState));
        if self.shutdown.is_some() || is_lane_busy {
            return Ok(());
        }
        let Some(chunk) = machine.icon_due() else {
            return Ok(());
        };
        let sent = self.session.enqueue_control(&chunk);
        if let Some(receipt) = sent.map_err(|_| Write::Control.stage())? {
            self.writes.push_back((receipt, Write::Control));
            machine.icon_sent();
        }
        Ok(())
    }

    /// APP_OPEN and APP_WINDOW_SIZE (the app-stream design). A session that settled
    /// `app-window` on a host that shows no single window takes neither; a malformed one, or a
    /// second APP_OPEN, ends the session; once the shutdown began, none is read.
    fn app_window_message(&mut self, kind: u8, message: &[u8]) -> Result<()> {
        let (Some(machine), Some(platform)) = (&mut self.app_window, self.shared.app_window())
        else {
            return Err("signal_protocol");
        };
        if self.shutdown.is_some() {
            return Ok(());
        }
        if kind == app_window::KIND_APP_OPEN {
            machine.open(message, platform)
        } else {
            machine.size(message, self.origin.elapsed())
        }
    }

    /// The DISPLAY_STATE the switch owes goes out once no other `control` write is in flight,
    /// ahead of the cursor relay and QUALITY_STATE; one that finds no room waits, still owed.
    fn send_display_state(&mut self) -> Result<()> {
        let Some(machine) = &mut self.displays else {
            return Ok(());
        };
        let is_lane_busy = self
            .writes
            .iter()
            .any(|(_, write)| matches!(write, Write::Control | Write::AppState));
        if self.shutdown.is_some() || is_lane_busy {
            return Ok(());
        }
        let now = self.origin.elapsed();
        let Some(state) = machine.state_due(now) else {
            return Ok(());
        };
        let sent = self.session.enqueue_control(&state);
        if let Some(receipt) = sent.map_err(|_| Write::Control.stage())? {
            self.writes.push_back((receipt, Write::Control));
            machine.state_sent(now);
        }
        Ok(())
    }

    /// DISPLAY_SELECT and DISPLAY_READY (the display-switch design, section 4). A session
    /// that settled `displays` on a host that switches none takes neither; a malformed one
    /// ends the session; once the shutdown began, none is read.
    fn display_message(&mut self, kind: u8, message: &[u8]) -> Result<()> {
        let Some(machine) = &mut self.displays else {
            return Err("signal_protocol");
        };
        if self.shutdown.is_some() {
            return Ok(());
        }
        if kind == displays::KIND_DISPLAY_SELECT {
            let select = displays::decode_select(message).map_err(|_| "display_invalid")?;
            machine.select(select);
        } else {
            let ready = displays::decode_ready(message).map_err(|_| "display_invalid")?;
            machine.ready(ready);
        }
        Ok(())
    }

    /// A relay message is held until the control lane has room; one more may wait behind
    /// its receipt. Cursor sampling stays on the host's main thread, as for WebRTC.
    fn send_cursor(&mut self) -> Result<Option<Duration>> {
        if self.shutdown.is_some()
            || !self
                .session
                .features()
                .contains(rdx_session::FEATURE_CURSOR)
        {
            return Ok(None);
        }
        let mut within = None;
        if self.cursor_pending.is_none() {
            match self
                .shared
                .direct_cursor(self.cursor_modes.front().map(Vec::as_slice))?
            {
                Some(polled) => {
                    self.cursor_modes.pop_front();
                    self.cursor_pending = polled.message;
                    within = polled.within;
                }
                None => within = Some(POLL_INTERVAL),
            }
        }
        if !self
            .writes
            .iter()
            .any(|(_, write)| *write == Write::Control)
        {
            if let Some(message) = &self.cursor_pending {
                if let Some(receipt) = self
                    .session
                    .enqueue_control(message)
                    .map_err(|_| "send_control")?
                {
                    self.writes.push_back((receipt, Write::Control));
                    self.cursor_pending = None;
                }
            }
        }
        if self.cursor_pending.is_some() || !self.cursor_modes.is_empty() {
            within = Some(POLL_INTERVAL);
        }
        Ok(within)
    }

    /// The newest QUALITY_STATE goes out once no other `control` write is in flight.
    fn send_quality(&mut self) -> Result<()> {
        if self.shutdown.is_some() {
            return Ok(());
        }
        let Some(state) = &self.quality_pending else {
            return Ok(());
        };
        if self
            .writes
            .iter()
            .any(|(_, write)| *write == Write::Control)
        {
            return Ok(());
        }
        let sent = self.session.enqueue_control(state);
        if let Some(receipt) = sent.map_err(|_| Write::Control.stage())? {
            self.writes.push_back((receipt, Write::Control));
            self.quality_pending = None;
        }
        Ok(())
    }

    /// AUDIO_STATE goes out at each change of what the host does with the session's sound,
    /// and only then, once no other `control` write is in flight (the Direct audio design,
    /// §5.6). Once the shutdown began, nothing more is said.
    fn send_audio_state(&mut self) -> Result<()> {
        if self.shutdown.is_some() {
            return Ok(());
        }
        let Some(state) = self.audio_state_pending() else {
            return Ok(());
        };
        if self
            .writes
            .iter()
            .any(|(_, write)| *write == Write::Control)
        {
            return Ok(());
        }
        let Ok(message) = rdx_input::audio::encode_state(state) else {
            log_note("direct media: an AUDIO_STATE did not encode; not sent");
            self.audio_said = state;
            return Ok(());
        };
        let sent = self.session.enqueue_control(&message);
        if let Some(receipt) = sent.map_err(|_| Write::Control.stage())? {
            self.writes.push_back((receipt, Write::Control));
            self.audio_said = state;
        }
        Ok(())
    }

    /// The host's sound setting (the Direct audio design, §5.6). A session that stops sharing
    /// sound first says off, ahead of any `control` write in flight, and only then stops its
    /// lane, so that the viewer hears why sound stops before it does; when the lane has no
    /// room to say it, it stops after [`AUDIO_OFF_WAIT`] all the same. One that shares again
    /// starts its lane, whose next block starts a new stream, and says its state as any
    /// change. The session goes by the setting's turn once no block its lane took before the
    /// change can still reach the viewer. A lane that ended by itself takes the session's
    /// sound with it here.
    fn follow_sharing(&mut self) -> Result<()> {
        let Some(sound) = &self.sound else {
            return Ok(());
        };
        let now = sound.now();
        if self.report.is_some() {
            // Direct media stopped, and its lane with it: no block is on its way.
            sound.went_by(now.turn);
            self.sharing_since = None;
            return Ok(());
        }
        self.direct.follow_lane();
        if self.direct.is_sharing() != now.shares {
            let since = *self.sharing_since.get_or_insert_with(Instant::now);
            let is_said = now.shares || self.say_audio_off()?;
            if !is_said && since.elapsed() < AUDIO_OFF_WAIT {
                return Ok(());
            }
            if !is_said {
                log_note("direct media: sound stopped before AUDIO_STATE could say so");
            }
            #[cfg(feature = "direct-audio")]
            if now.shares {
                self.shared.ensure_sound_capture();
            }
            self.direct.set_sharing(now.shares);
        }
        if self.direct.is_sound_quiet() {
            if let Some(sound) = &self.sound {
                sound.went_by(now.turn);
            }
            self.sharing_since = None;
        } else {
            self.sharing_since.get_or_insert_with(Instant::now);
        }
        Ok(())
    }

    /// Says AUDIO_STATE off now, ahead of any `control` write in flight, when the session's
    /// sound has a state to say and the shutdown has not begun. Whether nothing is left to
    /// say: false while the lane has no room for it.
    fn say_audio_off(&mut self) -> Result<bool> {
        let off = self.direct.audio_state_sharing(false);
        let Some(state) = off.filter(|state| *state != self.audio_said) else {
            return Ok(true);
        };
        if self.shutdown.is_some() {
            return Ok(true);
        }
        let Ok(message) = rdx_input::audio::encode_state(state) else {
            log_note("direct media: an AUDIO_STATE did not encode; not sent");
            self.audio_said = state;
            return Ok(true);
        };
        let sent = self.session.enqueue_control(&message);
        let Some(receipt) = sent.map_err(|_| Write::Control.stage())? else {
            return Ok(false);
        };
        self.writes.push_back((receipt, Write::Control));
        self.audio_said = state;
        Ok(true)
    }

    /// What the host does with the session's sound now, when it differs from what it said.
    fn audio_state_pending(&self) -> Option<HostAudioState> {
        if !self.policy.allows_audio()
            && self.session.features().contains(rdx_session::FEATURE_AUDIO)
        {
            return (self.audio_said != HostAudioState::Off).then_some(HostAudioState::Off);
        }
        let state = self.direct.audio_state()?;
        (state != self.audio_said).then_some(state)
    }

    fn apply_mic_step(&mut self, step: MicStep) {
        if let Some(takes_mic) = step.takes_mic {
            self.direct.set_takes_mic(takes_mic);
        }
        if let Some(active) = step.notice_active {
            self.shared.set_mic_active(active);
        }
        if let Some(state) = step.state_message {
            self.mic_pending = Some(state);
        }
    }

    fn poll_mic(&mut self) {
        if self.shutdown.is_some() {
            return;
        }
        if let Some(mic) = &mut self.mic {
            let step = mic.poll(std::time::Instant::now());
            self.apply_mic_step(step);
        }
    }

    /// Sends pending `0x8d` MIC_STATE once no other `control` write is in flight.
    fn send_mic_state(&mut self) -> Result<()> {
        if self.shutdown.is_some() {
            return Ok(());
        }
        let Some(state) = self.mic_pending else {
            return Ok(());
        };
        if self
            .writes
            .iter()
            .any(|(_, write)| matches!(write, Write::Control | Write::AppState))
        {
            return Ok(());
        }
        let Ok(message) = rdx_input::mic::encode_state(state) else {
            log_note("direct media: a MIC_STATE did not encode; not sent");
            self.mic_pending = None;
            return Ok(());
        };
        let sent = self.session.enqueue_control(&message);
        if let Some(receipt) = sent.map_err(|_| Write::Control.stage())? {
            self.writes.push_back((receipt, Write::Control));
            self.mic_pending = None;
            if let Some(mic) = &mut self.mic {
                mic.note_state_sent(state);
            }
        }
        Ok(())
    }

    /// Handles viewer `0x49` MIC_REQUEST; a request without settled `microphone` or a malformed
    /// message fails closed and ends the session.
    fn mic_request(&mut self, message: &[u8]) -> Result<()> {
        if !self
            .session
            .features()
            .contains(rdx_session::FEATURE_MICROPHONE)
        {
            return Err("signal_protocol");
        }
        if self.shutdown.is_some() {
            return Ok(());
        }
        let request = rdx_input::mic::decode_request(message).map_err(|_| "mic_invalid")?;
        if !self.policy.allows_mic() {
            self.direct.set_takes_mic(false);
            self.mic_pending = Some(MicState {
                state: rdx_input::mic::MicHostState::Disallowed,
                flags: rdx_input::mic::MicStateFlags::default(),
            });
            return Ok(());
        }
        if let Some(mic) = &mut self.mic {
            let step = mic.on_request(request, std::time::Instant::now());
            self.apply_mic_step(step);
        }
        Ok(())
    }

    /// Keeps one outbound write and one message waiting for each direction. A full OS
    /// worker queue holds back reception rather than refusing a valid clipboard burst.
    fn send_clipboard(&mut self) -> Result<()> {
        if self.shutdown.is_some() {
            return Ok(());
        }
        let Some(clipboard) = &self.clipboard else {
            return Ok(());
        };
        if let Some(message) = self.clipboard_incoming.take() {
            self.clipboard_incoming = clipboard.receive(message)?;
        }
        if self
            .writes
            .iter()
            .any(|(_, write)| *write == Write::Clipboard)
        {
            return Ok(());
        }
        if self.clipboard_pending.is_none() {
            self.clipboard_pending = clipboard.next_message()?;
        }
        if let Some(message) = &self.clipboard_pending {
            if let Some(receipt) = self
                .session
                .enqueue_clipboard(message.clone())
                .map_err(|_| "send_clipboard")?
            {
                self.writes.push_back((receipt, Write::Clipboard));
                self.clipboard_pending = None;
            }
        }
        Ok(())
    }

    /// One turn of the stills, once the shutdown has not begun: the platform's result goes to
    /// the wire's rules, and a still not taken within its hand-off wait times out.
    fn turn_stills(&mut self) {
        let (Some(stills), Some(platform)) = (&mut self.stills, self.shared.stills()) else {
            return;
        };
        if self.shutdown.is_none() {
            stills.turn(self.origin.elapsed(), platform);
        }
    }

    /// The still message due goes out on the still lane once no still write is in flight; one
    /// that finds no room stays due, and the end of the write in flight wakes the loop for it.
    fn send_still(&mut self) -> Result<()> {
        let Some(stills) = &mut self.stills else {
            return Ok(());
        };
        let is_lane_busy = self.writes.iter().any(|(_, write)| *write == Write::Still);
        if self.shutdown.is_some() || is_lane_busy {
            return Ok(());
        }
        let Some(message) = stills.due() else {
            return Ok(());
        };
        let sent = self.session.enqueue_still(message.clone());
        if let Some(receipt) = sent.map_err(|_| Write::Still.stage())? {
            self.writes.push_back((receipt, Write::Still));
            stills.sent();
        }
        Ok(())
    }

    /// A still signal of the viewer (the native-screenshot design, "The host"). A request is
    /// resolved against what this session shows: the application window only while its machine
    /// shows one, else `no_window`; a display only by an id of the newest list the viewer was
    /// told of that the session may select, else `unknown_display`, and every such display for
    /// all of them. A session that shows an application's window shows no display, so it is
    /// given none. Once the shutdown began, none is read.
    fn still_message(&mut self, message: StillMessage) -> Result<()> {
        if self.stills.is_none()
            && !self.policy.allows_mcp()
            && self
                .session
                .features()
                .contains(rdx_session::FEATURE_STILLS)
        {
            if self.shutdown.is_none() {
                if let StillMessage::Request { id, .. } = message {
                    if let Ok(Some(receipt)) = self.session.enqueue_still(StillMessage::Failed {
                        id,
                        reason: StillReason::Unavailable,
                    }) {
                        self.writes.push_back((receipt, Write::Still));
                    }
                }
            }
            return Ok(());
        }
        let (Some(stills), Some(platform)) = (&mut self.stills, self.shared.stills()) else {
            return Err("signal_protocol");
        };
        if self.shutdown.is_some() {
            return Ok(());
        }
        let displays = self.displays.as_ref().filter(|_| self.app_window.is_none());
        let window = self.app_window.as_ref();
        let resolve = |target| match target {
            StillTarget::Window {} => window
                .filter(|machine| machine.is_shown())
                .map(|_| Resolved::Window)
                .ok_or(StillReason::NoWindow),
            StillTarget::Display { display } => displays
                .and_then(|machine| machine.selectable_key(display))
                .map(|key| Resolved::Displays(vec![(display, key)]))
                .ok_or(StillReason::UnknownDisplay),
            StillTarget::Displays {} => displays
                .map(DisplaySwitch::selectable)
                .filter(|listed| !listed.is_empty())
                .map(Resolved::Displays)
                .ok_or(StillReason::UnknownDisplay),
        };
        let received = stills.receive(message, self.origin.elapsed(), platform, resolve);
        received.map_err(|error| match error {
            rdx_session::Error::LimitExceeded => "still_queue_limit",
            _ => "signal_protocol",
        })
    }

    /// The session's stills end with it: the platform's still is let go of and nothing more is
    /// owed.
    fn stop_stills(&mut self) {
        if let (Some(stills), Some(platform)) = (&mut self.stills, self.shared.stills()) {
            stills.stop(platform);
        }
    }

    /// How long the wait may last: the controller's next deadline, a short poll while a
    /// write is in flight or a message waits for room, which nothing signals, the startup
    /// and shutdown deadlines, and never longer than the cap of an event-driven sender.
    fn timeout(&self, within: Option<Duration>) -> Duration {
        let now = Instant::now();
        // A still write's end wakes the loop, so it needs no poll, and neither does a still
        // message waiting behind it.
        let has_writes = self
            .writes
            .iter()
            .any(|(_, write)| !matches!(*write, Write::Still | Write::Clipboard))
            || !self.backlog.is_empty()
            || self.cursor_pending.is_some()
            || self.quality_pending.is_some()
            || self.audio_state_pending().is_some()
            || self.mic_pending.is_some()
            || self.mic.as_ref().is_some_and(DirectMic::is_busy)
            || self.sharing_since.is_some()
            || !self.cursor_modes.is_empty()
            || self.clipboard_incoming.is_some()
            || self.clipboard_pending.is_some();
        let is_starting = self.shutdown.is_none() && self.attempts.0 == 0;
        let shutdown = self.shutdown.as_ref().map(|shutdown| shutdown.deadline);
        // The switch's own next turn, and a short poll while one runs: the platform's first
        // sample need not wake the loop.
        let displays = self.displays.as_ref().filter(|_| self.shutdown.is_none());
        let display_due = displays.and_then(|machine| {
            let due = machine.next_due(self.origin.elapsed());
            let poll = machine.is_switching().then_some(POLL_INTERVAL);
            [due, poll].into_iter().flatten().min()
        });
        let app_window = self.app_window.as_ref().filter(|_| self.shutdown.is_none());
        let app_due = app_window
            .and_then(AppWindow::due_at)
            .map(|due| due.saturating_sub(self.origin.elapsed()));
        // The end of a still's hand-off wait; a platform's result wakes the loop by itself.
        let still_due = self
            .stills
            .as_ref()
            .filter(|_| self.shutdown.is_none())
            .and_then(Stills::due_at)
            .map(|due| due.saturating_sub(self.origin.elapsed()));
        let idle = self
            .shutdown
            .is_none()
            .then_some(self.idle_since)
            .flatten()
            .map(|since| since + self.limits.post_attempt_idle);
        let deadlines = [is_starting.then_some(self.limits.startup), idle, shutdown];
        let deadlines = deadlines
            .into_iter()
            .flatten()
            .map(|deadline| deadline.saturating_duration_since(now));
        let waits = [
            within,
            has_writes.then_some(POLL_INTERVAL),
            display_due,
            app_due,
            still_due,
        ];
        let waits = waits.into_iter().flatten().chain(deadlines);
        waits.fold(SAFETY_CAP, Duration::min)
    }

    async fn receive(&mut self, wait: &EventWait, within: Option<Duration>) -> Result<()> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|shutdown| shutdown.received)
        {
            tokio::time::sleep(POLL_INTERVAL).await;
            return Ok(());
        }
        let timeout = self.timeout(within);
        if self.clipboard_incoming.is_some() {
            let _ = wait.wait(tokio::time::sleep(timeout)).await;
            return Ok(());
        }
        let received = match wait.wait(self.session.receive(timeout)).await {
            Woken::Native(_) | Woken::Producer => return Ok(()),
            Woken::Other(received) => received,
        };
        match received {
            Ok(Some(signal)) => self.signal(signal),
            Ok(None) => Ok(()),
            Err(rdx_session::Error::InvalidProtocol) => Err("signal_protocol"),
            Err(_) => Err("receive_signal"),
        }
    }

    /// The session has already checked transport, feature, direction and size. The loop
    /// checks each negotiated message before giving it to its feature owner.
    fn signal(&mut self, signal: Signal) -> Result<()> {
        if !matches!(signal, Signal::Disconnect) && self.idle_since.is_some() {
            self.idle_since = Some(Instant::now());
        }
        match signal {
            Signal::Disconnect => match &mut self.shutdown {
                Some(shutdown) => {
                    shutdown.received = true;
                    Ok(())
                }
                None => self.begin_shutdown(true),
            },
            Signal::Direct { .. } if self.shutdown.is_some() => Ok(()),
            Signal::Direct { message } => {
                self.direct.control(&message);
                // An offer may have ended the attempt before it: its lease ends here, not a
                // turn later.
                self.follow_attempts();
                Ok(())
            }
            Signal::Control { message } if is_quality_request(&message) => {
                self.quality_request(&message)
            }
            Signal::Control { message } if is_mic_request(&message) => self.mic_request(&message),
            Signal::Control { message } => {
                if let Some(kind) = display_kind(&message) {
                    return self.display_message(kind, &message);
                }
                if let Some(kind) = app_window_kind(&message) {
                    return self.app_window_message(kind, &message);
                }
                if let Some(mode) = rdx_input::cursor::decode_mode(&message) {
                    mode.map_err(|_| "cursor_mode_invalid")?;
                    if !self
                        .session
                        .features()
                        .contains(rdx_session::FEATURE_CURSOR)
                    {
                        return Err("signal_protocol");
                    }
                    if self.shutdown.is_some() {
                        return Ok(());
                    }
                    if self.cursor_modes.len() >= rdx_session::CONTROL_QUEUE {
                        return Err("control_queue_limit");
                    }
                    self.cursor_modes.push_back(message);
                    Ok(())
                } else if self.shutdown.is_some() {
                    Ok(())
                } else {
                    self.shared.receive_direct_control(&message)
                }
            }
            Signal::Clipboard { message } => match &self.clipboard {
                Some(_) if self.shutdown.is_some() => Ok(()),
                Some(clipboard) => {
                    self.clipboard_incoming = clipboard.receive(message)?;
                    Ok(())
                }
                None if !self.policy.allows_clipboard()
                    && self
                        .session
                        .features()
                        .contains(rdx_session::FEATURE_CLIPBOARD) =>
                {
                    Ok(())
                }
                None => Err("signal_protocol"),
            },
            Signal::Still { message } => self.still_message(message),
            Signal::Offer { .. }
            | Signal::Answer { .. }
            | Signal::Ice { .. }
            | Signal::Ended { .. } => Err("signal_protocol"),
        }
    }

    /// A QUALITY_REQUEST (quality controls, "Routing"), read before viewport, cursor and
    /// input: only a session that settled `quality` takes one, and a malformed one ends it
    /// as a malformed viewport request does. Once the shutdown began, none is read.
    fn quality_request(&mut self, message: &[u8]) -> Result<()> {
        if !self
            .session
            .features()
            .contains(rdx_session::FEATURE_QUALITY)
        {
            return Err("signal_protocol");
        }
        if self.shutdown.is_some() {
            return Ok(());
        }
        let request = rdx_input::quality::decode_request(message).map_err(|_| "quality_invalid")?;
        self.direct.set_quality(request);
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod tests {
    //! The loop against the real pieces: a `direct` session that a viewer joined over LAN
    //! with a pairing made for the test, a version 2 controller and a version 2 viewer
    //! endpoint over loopback UDP, and the host's own input controller over a sink that
    //! records. The two loopback addresses stand for a host's addresses, which only a
    //! harness may list. The main thread's part is played with `tick_input`, which is what
    //! the host's timer tick runs.

    use super::*;
    use crate::audio_setting::Sharing as SoundSharing;
    use crate::{
        desktop_input::{Geometry, Rebind},
        development_session::{
            follow_displays, rebind_input, tick_input, DisplayCapture, DisplayWatch, NativeDisplay,
            NativeRepoint,
        },
        direct_media::{
            tests::{shared_timing, FeedingEncoder},
            DirectCapture,
        },
        direct_paths::Routes,
        lan_runtime::tests::{create_private, new_store, soon, Removed, DEVELOPMENT, STORES},
    };
    use rdx_direct_media::{
        decode_paths,
        host::{HostConfig, HostController},
        is_dm_paths,
        viewer::{ViewerEndpoint, ALLOW_LOOPBACK, WANT_INPUT_LANE},
        DmVersion, PathClass, Reason,
    };
    use rdx_host::display_switch::{DisplayKey, Repoint};
    use rdx_input::{
        quality::{decode_state, encode_request, Request, State},
        viewer::{encode, parse_grant},
        viewport::{self, Viewport},
        Action, Controller, Grant, InputSink, KeyTransition, Message, PhysicalKey, SessionEpoch,
    };
    use rdx_session::still::{Received, StillViewer};
    use rdx_session::{
        access::{AccessEnd, MediaState},
        lan::{ExperimentalLanHelper, ExperimentalLanHost, LanIngress, PairingCode},
        peer_name::Sharing,
        AuthenticatedIntent, DesktopRequest, DesktopService, EndReason, Features, HostInstance,
        Transport, FEATURE_INPUT, FEATURE_QUALITY, FEATURE_VIEWPORT,
    };
    use std::cell::{Cell, RefCell};
    use std::{
        future::Future,
        net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket},
        path::PathBuf,
        sync::{
            mpsc::{channel, Receiver},
            Arc, Mutex, PoisonError,
        },
    };
    use tokio::task::JoinHandle;

    const STATE_PRESENTING: u32 = 4;
    const KIND_ANSWER: u8 = 0x85;
    const STATUS_ACCEPTED: u8 = 0;
    /// How long a test waits for something that should come.
    pub(crate) const LIMIT: Duration = Duration::from_secs(12);
    /// The native pixels of the host's display, as the main thread's geometry gives them.
    const DISPLAY: (u32, u32) = (3456, 2234);
    /// The startup time of a session whose test is not about it.
    const STARTUP: Duration = Duration::from_secs(30);

    fn four() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    fn six() -> IpAddr {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    }

    /// Whether nothing holds UDP `port` on `address`.
    fn is_free(address: IpAddr, port: u16) -> bool {
        UdpSocket::bind((address, port)).is_ok()
    }

    /// A host's addresses for a test: a wired one and a tailnet one, as their classes go.
    fn routes(keeps_inside: bool) -> Arc<Routes> {
        let routes = Routes::new();
        let entry = |class, address| PathEntry { class, address };
        routes.set_entries(vec![
            entry(PathClass::Wired, six()),
            entry(PathClass::Tailscale, four()),
        ]);
        routes.set_keeps_inside(keeps_inside);
        routes
    }

    fn features() -> Features {
        features_of(&[FEATURE_INPUT, FEATURE_VIEWPORT])
    }

    fn features_of(names: &[&str]) -> Features {
        Features::new(names.iter().map(|name| (*name).to_owned()).collect()).unwrap()
    }

    /// A well-formed QUALITY_REQUEST: manual, at half the native long edge, serial 1.
    fn quality_request() -> Request {
        Request {
            manual: true,
            network_expensive: false,
            network_constrained: false,
            sound_may_reduce: false,
            serial: 1,
            scale_permille: 500,
            priority: 2,
            max_fps: 0,
            max_bitrate_kbps: 0,
            report: None,
        }
    }

    /// A QUALITY_REQUEST malformed in each way "Trust and safety" names, each with the RDXI
    /// header of the kind so that the session carries it: the length, version 0, reserved
    /// bits and bytes, and each field outside its wire range.
    fn malformed_requests() -> Vec<(&'static str, Vec<u8>)> {
        let valid = encode_request(quality_request()).unwrap().to_vec();
        let changed = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut message = valid.clone();
            change(&mut message);
            message
        };
        let reported = |route: u8| {
            move |message: &mut Vec<u8>| {
                message[7] |= rdx_input::quality::REQUEST_REPORT;
                message[21] = route;
            }
        };
        vec![
            ("short", valid[..31].to_vec()),
            ("long", changed(&|message| message.push(0))),
            ("header only", valid[..6].to_vec()),
            ("version 0", changed(&|message| message[6] = 0)),
            ("reserved flag", changed(&|message| message[7] |= 0x20)),
            ("reserved bytes", changed(&|message| message[19] = 1)),
            (
                "report without its flag",
                changed(&|message| message[20] = 60),
            ),
            ("route 4", changed(&reported(4))),
            ("scale 0", changed(&|message| message[10..12].fill(0))),
            (
                "scale 1001",
                changed(&|message| {
                    message[10..12].copy_from_slice(&1001u16.to_be_bytes());
                }),
            ),
            ("priority 5", changed(&|message| message[12] = 5)),
            ("fps 4", changed(&|message| message[13] = 4)),
            ("fps 241", changed(&|message| message[13] = 241)),
            (
                "bitrate 499",
                changed(&|message| {
                    message[14..18].copy_from_slice(&499u32.to_be_bytes());
                }),
            ),
        ]
    }

    fn key(usage: u16, transition: KeyTransition) -> Action {
        let key = PhysicalKey::new(usage).unwrap();
        Action::Key { key, transition }
    }

    /// Lets in whatever asks `socket` for the desktop, and answers it as `service` says.
    async fn let_in(
        host: &ExperimentalLanHost,
        socket: &tokio::net::TcpListener,
        service: &DesktopService,
    ) -> std::result::Result<Session, rdx_session::Error> {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (connection, _) = socket.accept().await.unwrap();
            let ingress = host.ingress(connection, &instance, soon()).await;
            if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(asked))) =
                ingress
            {
                return asked.desktop(service).await;
            }
        }
    }

    /// A host that runs sessions without a WebRTC peer and honours every feature.
    fn every_feature() -> DesktopService {
        DesktopService::with_direct(features_of(&[
            FEATURE_INPUT,
            FEATURE_VIEWPORT,
            rdx_session::FEATURE_CURSOR,
            rdx_session::FEATURE_CLIPBOARD,
            FEATURE_QUALITY,
            rdx_session::FEATURE_DISPLAYS,
            rdx_session::FEATURE_APP_WINDOW,
            rdx_session::FEATURE_STILLS,
        ]))
    }

    /// The two ends of a `direct` session that a viewer joined over LAN, with a pairing made
    /// for it in `store`, and the two stores the ends rest on.
    pub(crate) async fn joined(
        store: PathBuf,
    ) -> (Session, Session, ExperimentalLanHost, ExperimentalLanHelper) {
        let asked = DesktopRequest {
            transport: Transport::Direct,
            features: features(),
        };
        joined_asking(store, asked).await
    }

    /// As [`joined`], for a viewer that asks for the session `asked` describes. The host
    /// offers both transports.
    pub(crate) async fn joined_asking(
        store: PathBuf,
        asked: DesktopRequest,
    ) -> (Session, Session, ExperimentalLanHost, ExperimentalLanHelper) {
        joined_with(store, asked, &every_feature()).await
    }

    /// As [`joined_asking`], toward a host that does what `service` says.
    pub(crate) async fn joined_with(
        store: PathBuf,
        asked: DesktopRequest,
        service: &DesktopService,
    ) -> (Session, Session, ExperimentalLanHost, ExperimentalLanHelper) {
        let (host_end, viewer_end, host, viewer) = answered_with(store, asked, service).await;
        (host_end.unwrap(), viewer_end.unwrap(), host, viewer)
    }

    /// As [`joined_with`], with what each end came to, a session or the error it ended with.
    pub(crate) async fn answered_with(
        store: PathBuf,
        asked: DesktopRequest,
        service: &DesktopService,
    ) -> (
        std::result::Result<Session, rdx_session::Error>,
        std::result::Result<Session, rdx_session::Error>,
        ExperimentalLanHost,
        ExperimentalLanHelper,
    ) {
        let viewer_store = store.with_extension("viewer");
        create_private(&viewer_store);
        let host = ExperimentalLanHost::open(store, DEVELOPMENT, soon()).await;
        let host = host.unwrap();
        let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
        let socket = socket.unwrap();
        let route = socket.local_addr().unwrap();
        let code = PairingCode::generate().unwrap();
        let typed = PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let viewer = ExperimentalLanHelper::open(viewer_store, DEVELOPMENT, soon()).await;
        let viewer = viewer.unwrap();
        let joining = async {
            let paired = viewer.pair(route, typed, soon()).await.unwrap();
            let (handle, sharing) = (paired.handle(), Sharing::Unavailable);
            viewer
                .connect_desktop_with(handle, route, None, &sharing, asked, soon())
                .await
        };
        let (host_end, viewer_end) = tokio::join!(let_in(&host, &socket, service), joining);
        (host_end, viewer_end, host, viewer)
    }

    /// What the host's input controller applied, in order, and the displays its sink was
    /// pointed at.
    #[derive(Clone, Default)]
    struct Applied(Arc<Mutex<Vec<Action>>>, Arc<Mutex<Vec<u32>>>);

    impl Applied {
        fn all(&self) -> Vec<Action> {
            self.0.lock().unwrap().clone()
        }

        fn rebinds(&self) -> Vec<u32> {
            self.1.lock().unwrap().clone()
        }
    }

    impl Rebind for Applied {
        fn rebind(&mut self, geometry: &Geometry) -> std::result::Result<(), &'static str> {
            self.1.lock().unwrap().push(geometry.display_id());
            Ok(())
        }
    }

    /// The system's displays and capture as the main thread's display turn reads them: the
    /// main display and one to its right, capture on the main one, and a re-point that shows
    /// its display once a test says so.
    struct Screens {
        displays: Vec<NativeDisplay>,
        /// Every display capture was asked to show, in order.
        asked: RefCell<Vec<u32>>,
        /// The display whose first sample passed since the newest request.
        shown: Cell<Option<u32>>,
    }

    /// The system's numbers of the two displays.
    const MAIN_DISPLAY: u32 = 1;
    const SIDE_DISPLAY: u32 = 2;

    impl Default for Screens {
        fn default() -> Self {
            let main = NativeDisplay {
                display_id: MAIN_DISPLAY,
                flags: 1 | 2,
                key: [1; 16],
                pixel_width: DISPLAY.0,
                pixel_height: DISPLAY.1,
                width: DISPLAY.0 / 2,
                height: DISPLAY.1 / 2,
                refresh_hz: 120,
                ..NativeDisplay::default()
            };
            let side = NativeDisplay {
                display_id: SIDE_DISPLAY,
                flags: 0,
                key: [2; 16],
                pixel_width: 1920,
                pixel_height: 1080,
                x: i32::try_from(DISPLAY.0 / 2).unwrap(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                ..NativeDisplay::default()
            };
            Self {
                displays: vec![main, side],
                asked: RefCell::default(),
                shown: Cell::new(None),
            }
        }
    }

    impl Screens {
        fn pixels(&self, display: u32) -> (u32, u32) {
            let listed = self.displays.iter().find(|d| d.display_id == display);
            let listed = listed.expect("a listed display");
            (listed.pixel_width, listed.pixel_height)
        }
    }

    impl DisplayCapture for Screens {
        fn changes(&self) -> u64 {
            0
        }
        fn list(&self) -> Vec<NativeDisplay> {
            self.displays.clone()
        }
        fn capturing(&self) -> Option<u32> {
            Some(MAIN_DISPLAY)
        }
        fn is_geometry_current(&self) -> bool {
            true
        }
        fn repoint(&self, display: u32, _fps: u32) -> bool {
            self.asked.borrow_mut().push(display);
            self.shown.set(None);
            true
        }
        fn repoint_state(&self) -> NativeRepoint {
            match self.shown.get() {
                Some(display) => {
                    let revision = 10 + self.asked.borrow().len() as u64;
                    NativeRepoint::Shown(Geometry::of_display(
                        display,
                        self.pixels(display),
                        revision,
                    ))
                }
                None => NativeRepoint::Pending,
            }
        }
        fn sampling_fps(&self, display: u32) -> u32 {
            if display == MAIN_DISPLAY {
                120
            } else {
                60
            }
        }
    }

    impl InputSink for Applied {
        type Error = ();
        fn emit(&mut self, action: Action) -> std::result::Result<(), ()> {
            self.0.lock().unwrap().push(action);
            Ok(())
        }
    }

    /// The host's side: the loop on a task of its own, and the main thread's part.
    pub(crate) struct Host {
        pub(crate) shared: Arc<Shared>,
        capture: Arc<DirectCapture>,
        input: Controller<Applied>,
        applied: Applied,
        /// The system's displays, and what the main thread knows of them.
        screens: Screens,
        watch: DisplayWatch,
        /// The boxes the main thread gave capture, in order.
        boxes: Vec<Viewport>,
        started: std::time::Instant,
        /// The blocks of sound capture handed the session so far.
        #[cfg(feature = "direct-audio")]
        sounded: usize,
        /// The capture time of the first of them.
        #[cfg(feature = "direct-audio")]
        sound_from_us: i64,
        /// The host's sound setting, which shares sound until a test says otherwise.
        #[cfg(feature = "direct-audio")]
        sharing: Arc<SoundSharing>,
        /// What the loop ended with, and why the session says it ended for access.
        pub(crate) running: JoinHandle<(Ended, Option<AccessEnd>)>,
        /// What takes the host's stills, when a test stands in for ScreenCaptureKit.
        stills: Option<Arc<StandStills>>,
    }

    /// The loop's parts, as the host's worker hands them to [`run`].
    type Parts = (
        Session,
        Settings,
        DirectSession,
        HostClipboard,
        SenderWake,
        Limits,
    );

    /// Runs the loop for `host` as the host's worker does, then closes the session.
    async fn run_until_closed<H: PeerlessHost>(
        host: Arc<H>,
        parts: Parts,
    ) -> (Ended, Option<AccessEnd>) {
        let (mut session, settings, direct, clipboard, wake, limits) = parts;
        let ended = run(
            &mut session,
            &host,
            settings,
            direct,
            clipboard,
            wake,
            limits,
        )
        .await;
        let access = session.access_end();
        let _ = session.close().await;
        (ended, access)
    }

    /// The host's stills as a test takes them in place of ScreenCaptureKit, which needs the
    /// Screen Recording grant: what it was handed and let go of, and the results a test gives,
    /// which wake the loop as a still's thread does.
    #[derive(Default)]
    pub(crate) struct StandStills {
        begun: Mutex<Vec<(u64, rdx_host::stills::Target)>>,
        cancelled: Mutex<Vec<u64>>,
        results: Mutex<VecDeque<(u64, rdx_host::stills::Taken)>>,
        wake: std::sync::OnceLock<SenderWake>,
    }

    impl StandStills {
        fn begun(&self) -> Vec<(u64, rdx_host::stills::Target)> {
            self.begun.lock().unwrap().clone()
        }

        fn cancelled(&self) -> Vec<u64> {
            self.cancelled.lock().unwrap().clone()
        }

        /// The still handed over last is taken as `taken`.
        fn give(&self, taken: rdx_host::stills::Taken) {
            let serial = self.begun().last().expect("a still handed over").0;
            self.results.lock().unwrap().push_back((serial, taken));
            self.wake.get().expect("the loop's wake").wake();
        }
    }

    impl StillPlatform for StandStills {
        fn begin(&self, serial: u64, target: rdx_host::stills::Target) {
            self.begun.lock().unwrap().push((serial, target));
        }
        fn take_result(&self) -> Option<(u64, rdx_host::stills::Taken)> {
            self.results.lock().unwrap().pop_front()
        }
        fn cancel(&self, serial: u64) {
            self.cancelled.lock().unwrap().push(serial);
        }
    }

    /// The macOS host's state, with its stills taken by a [`StandStills`].
    struct WithStills {
        shared: Arc<Shared>,
        stills: Arc<StandStills>,
    }

    impl PeerlessHost for WithStills {
        fn attach_direct_wake(&self, wake: SenderWake) {
            let _ = self.stills.wake.set(wake.clone());
            PeerlessHost::attach_direct_wake(&*self.shared, wake);
        }
        #[cfg(feature = "direct-audio")]
        fn audio_feed(&self) -> Arc<AudioFeed> {
            PeerlessHost::audio_feed(&*self.shared)
        }
        fn is_stopping(&self) -> bool {
            PeerlessHost::is_stopping(&*self.shared)
        }
        fn is_host_stopping(&self) -> bool {
            PeerlessHost::is_host_stopping(&*self.shared)
        }
        fn take_quality_capture(&self) -> Option<Capture> {
            PeerlessHost::take_quality_capture(&*self.shared)
        }
        fn sampling_fps(&self) -> u32 {
            PeerlessHost::sampling_fps(&*self.shared)
        }
        fn set_quality_scale(&self, long_edge_permille: u16) {
            PeerlessHost::set_quality_scale(&*self.shared, long_edge_permille);
        }
        fn direct_attempt_started(&self) {
            PeerlessHost::direct_attempt_started(&*self.shared);
        }
        fn direct_attempt_ended(&self) {
            PeerlessHost::direct_attempt_ended(&*self.shared);
        }
        fn take_direct_grant(&self) -> Option<[u8; 24]> {
            PeerlessHost::take_direct_grant(&*self.shared)
        }
        fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>> {
            PeerlessHost::direct_cursor(&*self.shared, mode)
        }
        fn receive_direct_control(&self, message: &[u8]) -> Result<()> {
            PeerlessHost::receive_direct_control(&*self.shared, message)
        }
        fn displays(&self) -> Option<&dyn DisplayPlatform> {
            PeerlessHost::displays(&*self.shared)
        }
        fn app_window(&self) -> Option<&dyn AppWindowPlatform> {
            PeerlessHost::app_window(&*self.shared)
        }
        fn stills(&self) -> Option<&dyn StillPlatform> {
            PeerlessHost::stills(&*self.shared).map(|_| &*self.stills as &dyn StillPlatform)
        }
    }

    impl Host {
        /// Starts the loop for `session` the way the host's worker does, with a controller
        /// that may list loopback addresses and an encoder that feeds synthetic frames.
        pub(crate) fn start(
            session: Session,
            offer: Offer,
            limits: Limits,
            clipboard: HostClipboard,
        ) -> Self {
            Self::start_following(session, offer, limits, clipboard, true)
        }

        /// As [`Self::start`], with the host's sound setting given to the loop only when
        /// `is_followed`.
        fn start_following(
            session: Session,
            offer: Offer,
            limits: Limits,
            clipboard: HostClipboard,
            is_followed: bool,
        ) -> Self {
            Self::start_with(session, offer, limits, clipboard, is_followed, None)
        }

        /// As [`Self::start_following`], with `stills` taking the host's stills in place of
        /// ScreenCaptureKit when given.
        fn start_with(
            session: Session,
            offer: Offer,
            limits: Limits,
            clipboard: HostClipboard,
            is_followed: bool,
            stills: Option<Arc<StandStills>>,
        ) -> Self {
            let shared = Arc::new(Shared::default());
            let wake = SenderWake::default();
            let controller_wake = wake.clone();
            let config = HostConfig {
                enabled: true,
                preferred_port: 0,
                ephemeral_fallback: true,
                wake: Arc::new(move || controller_wake.wake()),
                admission: Arc::new(|| {}),
                input: shared.settle_direct_features(session.features()),
                encoders: rdx_direct_media::CodecSet::H264_ONLY,
            };
            let mut controller = HostController::new_for(DmVersion::V2, config).unwrap();
            controller.set_allow_loopback(true);
            let binding = session.direct_binding().expect("a binding");
            controller.set_binding(*binding.as_bytes()).unwrap();
            let capture = Arc::new(DirectCapture::default());
            let log = Arc::new(Mutex::new(Vec::new()));
            capture.install(FeedingEncoder::start(
                controller.frame_sink(),
                &capture,
                log,
            ));
            let direct = DirectSession::new(controller, Arc::clone(&capture), None, None);
            let sharing = SoundSharing::new();
            sharing.set_shares(true);
            let sound = is_followed.then(|| sharing.open());
            let settings = Settings {
                offer,
                sound,
                mic: None,
            };
            let parts = (session, settings, direct, clipboard, wake, limits);
            let running = match stills.clone() {
                Some(stills) => {
                    let shared = Arc::clone(&shared);
                    let host = Arc::new(WithStills { shared, stills });
                    tokio::task::spawn_local(run_until_closed(host, parts))
                }
                None => tokio::task::spawn_local(run_until_closed(Arc::clone(&shared), parts)),
            };
            let applied = Applied::default();
            Self {
                shared,
                capture,
                input: Controller::new(SessionEpoch::new(7).unwrap(), applied.clone()),
                applied,
                screens: Screens::default(),
                watch: DisplayWatch::default(),
                boxes: Vec::new(),
                started: std::time::Instant::now(),
                #[cfg(feature = "direct-audio")]
                sounded: 0,
                #[cfg(feature = "direct-audio")]
                sound_from_us: rdx_direct_media::now_us() + SOUND_AHEAD_US,
                #[cfg(feature = "direct-audio")]
                sharing,
                running,
                stills,
            }
        }

        /// The capture time of the next block of sound.
        #[cfg(feature = "direct-audio")]
        fn next_sound_us(&self) -> i64 {
            self.sound_from_us + self.sounded as i64 * BLOCK_US
        }

        /// Capture hands the session its next block of a tone, as the capture callback does.
        #[cfg(feature = "direct-audio")]
        fn sound(&mut self) {
            let samples = crate::direct_audio::tests::tone(self.sounded);
            let block =
                rdx_host::media_primitives::StereoPcm10ms::new(samples, self.next_sound_us());
            self.shared.publish_audio(block.unwrap()).unwrap();
            self.sounded += 1;
        }

        /// The main thread's timer tick: the display turn, then input, on the display shown,
        /// which is the main one of `DISPLAY` native pixels until a switch.
        fn tick(&mut self) {
            let Self {
                shared,
                input,
                started,
                screens,
                watch,
                ..
            } = self;
            let mut rebind = |geometry: &Geometry| rebind_input(input, *started, shared, geometry);
            follow_displays(shared, watch, screens, &mut rebind);
            let shown = self.applied.rebinds().last().copied();
            let (width, height) = self.screens.pixels(shown.unwrap_or(MAIN_DISPLAY));
            self.shared.note_display(width, height);
            tick_input(&mut self.input, self.started, &self.shared).unwrap();
            self.boxes.extend(self.shared.viewport_due());
        }
    }

    /// What the host said to end the session.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Said {
        Ended(EndReason),
        Disconnect,
    }

    /// Which lane of the session a viewer writes to.
    #[derive(Clone, Copy)]
    enum Lane {
        Direct,
        Control,
    }

    /// Every AUDIO body an endpoint was handed, in order.
    type Sound = Arc<Mutex<Vec<Vec<u8>>>>;

    /// A version 2 endpoint, which listens for AUDIO into `sound` when given one.
    fn endpoint(sound: Option<&Sound>) -> (ViewerEndpoint, Receiver<u32>) {
        let (sender, frames) = channel();
        let endpoint = ViewerEndpoint::new_for(
            DmVersion::V2,
            WANT_INPUT_LANE | ALLOW_LOOPBACK,
            Box::new(move |frame| {
                let _ = sender.send(frame.frame_id);
            }),
            Box::new(|_, _| {}),
        );
        let endpoint = endpoint.expect("an endpoint");
        if let Some(sound) = sound {
            let sound = Arc::clone(sound);
            let on_audio = move |_, body: &[u8]| {
                sound.lock().unwrap().push(body.to_vec());
                true
            };
            endpoint.enable_audio(Box::new(on_audio)).unwrap();
        }
        (endpoint, frames)
    }

    /// The viewer's side: its end of the session and one Direct endpoint at a time.
    pub(crate) struct Viewer {
        session: Session,
        endpoint: ViewerEndpoint,
        frames: Receiver<u32>,
        binding: [u8; 32],
        /// Every `direct` message of the host, in order.
        received: Vec<Vec<u8>>,
        /// Every `control` message of the host, in order.
        controls: Vec<Vec<u8>>,
        /// The newest address list.
        pub(crate) list: Option<Vec<u8>>,
        /// Every grant the endpoint in use handed out, in order.
        grants: Vec<Grant>,
        /// The AUDIO of every endpoint, in a session that settled `audio`.
        sound: Option<Sound>,
        pub(crate) said: Vec<Said>,
        pub(crate) is_closed: bool,
        /// The viewer's end of the still signal, which checks what the host sends as the
        /// viewer core does, and how each still it asked for ended.
        stills: StillViewer,
        still_ends: Vec<Received>,
    }

    impl Viewer {
        pub(crate) fn new(session: Session) -> Self {
            let has_sound = session.features().contains(rdx_session::FEATURE_AUDIO);
            let sound = has_sound.then(Sound::default);
            let (endpoint, frames) = endpoint(sound.as_ref());
            let binding = *session.direct_binding().expect("a binding").as_bytes();
            Self {
                session,
                endpoint,
                frames,
                binding,
                received: Vec::new(),
                controls: Vec::new(),
                list: None,
                grants: Vec::new(),
                sound,
                said: Vec::new(),
                is_closed: false,
                stills: StillViewer::new(),
                still_ends: Vec::new(),
            }
        }

        /// Asks for a still of `target` on the still lane and waits until it was written.
        async fn ask_still(&mut self, target: StillTarget) {
            let request = self.stills.request(target).expect("no still is open");
            self.write_still(request).await;
        }

        /// Cancels the open still and waits until the cancel was written.
        async fn cancel_still(&mut self) {
            let cancel = self.stills.cancel().expect("an open still");
            self.write_still(cancel).await;
        }

        async fn write_still(&mut self, message: StillMessage) {
            let pause = Duration::from_millis(1);
            let mut receipt = loop {
                match self.session.enqueue_still(message.clone()) {
                    Ok(Some(receipt)) => break receipt,
                    Ok(None) => tokio::time::sleep(pause).await,
                    Err(error) => panic!("a still signal the session refused: {error:?}"),
                }
            };
            while receipt
                .try_complete()
                .expect("the still signal written")
                .is_none()
            {
                tokio::time::sleep(pause).await;
            }
        }

        /// Gives the endpoint the newest list, with every entry one it may send to.
        fn give_list(&self) {
            let list = self.list.as_ref().expect("a list");
            let entries = decode_paths(list, true).expect("a list within the rules");
            let word: Vec<_> = entries.iter().map(|entry| Some(entry.address)).collect();
            // An endpoint whose attempt has ended takes no list, and needs none.
            let _ = self.endpoint.paths(list, &word);
        }

        fn take(&mut self, message: Vec<u8>) {
            if is_dm_paths(&message) {
                self.list = Some(message.clone());
                self.give_list();
            } else {
                let _ = self.endpoint.control(&message);
            }
            self.received.push(message);
        }

        /// One round: a signal of the host, the endpoint's messages for the host, its
        /// frames, which are presented, and its newest grant.
        pub(crate) async fn turn(&mut self) {
            let pause = Duration::from_millis(2);
            let received = if self.is_closed {
                tokio::time::sleep(pause).await;
                Ok(None)
            } else {
                self.session.receive(pause).await
            };
            match received {
                Ok(Some(Signal::Direct { message })) => self.take(message),
                Ok(Some(Signal::Control { message })) => self.controls.push(message),
                Ok(Some(Signal::Ended { reason })) => self.said.push(Said::Ended(reason)),
                Ok(Some(Signal::Disconnect)) => self.said.push(Said::Disconnect),
                Ok(Some(Signal::Still { message })) => {
                    let ended = self.stills.receive(message);
                    let ended = ended.expect("a still signal within the rules");
                    self.still_ends.extend(ended);
                }
                Ok(Some(_)) => panic!("a signal that no direct session carries"),
                Ok(None) => {}
                Err(_) => self.is_closed = true,
            }
            while let Some(message) = self.endpoint.take_control() {
                self.write(Lane::Direct, &message).await;
            }
            while let Ok(frame) = self.frames.try_recv() {
                let now = rdx_direct_media::now_us();
                let _ = self.endpoint.decoded(frame, now, false);
                let _ = self.endpoint.presented(frame, now, 0);
            }
            if let Some(grant) = self.endpoint.take_grant() {
                self.grants.push(parse_grant(&grant).expect("a grant"));
            }
        }

        /// Writes one message to a lane of the session and waits until it was written. A
        /// session that takes none, or does not write it, is left to its next receive to say
        /// that it has ended.
        async fn write(&mut self, lane: Lane, message: &[u8]) {
            let pause = Duration::from_millis(1);
            let mut receipt = loop {
                let queued = match lane {
                    Lane::Direct => self.session.enqueue_direct(message),
                    Lane::Control => self.session.enqueue_control(message),
                };
                match queued {
                    Ok(Some(receipt)) => break receipt,
                    Ok(None) => tokio::time::sleep(pause).await,
                    Err(_) => return,
                }
            };
            loop {
                match receipt.try_complete() {
                    Ok(Some(())) => return,
                    Ok(None) => tokio::time::sleep(pause).await,
                    Err(_) => return,
                }
            }
        }

        async fn offer(&mut self) {
            let offer = self.endpoint.offer_standalone(self.binding, 1400);
            self.write(Lane::Direct, &offer.expect("an offer")).await;
        }

        /// A retry: a new endpoint with new keys, which is given the newest list and offers.
        async fn retry(&mut self) {
            (self.endpoint, self.frames) = endpoint(self.sound.as_ref());
            self.grants.clear();
            self.give_list();
            self.offer().await;
        }

        fn is_presenting(&self) -> bool {
            self.endpoint.state() == STATE_PRESENTING
        }

        /// Sends one input packet under `grant`.
        fn input(&self, grant: Grant, sequence: u64, message: Message) {
            let packet = encode(grant, sequence, message).expect("a packet");
            let _ = self.endpoint.send_input(packet.as_bytes());
        }

        /// The UDP port of the newest accepted answer.
        fn port(&self) -> u16 {
            let is_accepted =
                |message: &&Vec<u8>| message[5] == KIND_ANSWER && message[7] == STATUS_ACCEPTED;
            let answer = self.received.iter().rev().find(is_accepted);
            let answer = answer.expect("an accepted answer");
            u16::from_be_bytes([answer[48], answer[49]])
        }

        /// Every QUALITY_STATE of the host, in order; the host sends no other `control`
        /// message to a viewer that did not settle the cursor, and none that does not decode.
        fn states(&self) -> Vec<State> {
            let decoded = self.controls.iter().map(|message| decode_state(message));
            decoded
                .map(|state| state.expect("a QUALITY_STATE"))
                .collect()
        }

        /// Every DISPLAY_STATE of the host, in order.
        fn display_states(&self) -> Vec<displays::State> {
            let is_state =
                |message: &&Vec<u8>| message.get(5) == Some(&displays::KIND_DISPLAY_STATE);
            let states = self.controls.iter().filter(is_state);
            states
                .map(|message| displays::decode_state(message).expect("a DISPLAY_STATE"))
                .collect()
        }

        /// Every MIC_STATE of the host, in order.
        fn mic_states(&self) -> Vec<rdx_input::mic::MicState> {
            self.controls
                .iter()
                .filter(|message| message.get(5) == Some(&rdx_input::mic::KIND_MIC_STATE))
                .map(|message| rdx_input::mic::decode_state(message).expect("a MIC_STATE"))
                .collect()
        }

        /// The header of every AUDIO body the viewer's endpoints were handed, in order.
        #[cfg(feature = "direct-audio")]
        fn heard(&self) -> Vec<Heard> {
            let sound = self.sound.as_ref().expect("a session that settled audio");
            let allow_20ms = self
                .session
                .features()
                .contains(rdx_session::FEATURE_V2_LOW_LATENCY);
            let bodies = sound.lock().unwrap();
            let heard = bodies.iter().map(|body| {
                let (body, _) = rdx_direct_audio::decode_body_negotiated(body, allow_20ms)
                    .expect("a body within the table");
                Heard {
                    seq: body.seq,
                    capture_us: body.capture_us,
                    flags: body.flags,
                    has_redundant: !body.redundant.is_empty(),
                }
            });
            heard.collect()
        }

        /// The entries of the newest list, as their classes.
        pub(crate) fn listed(&self) -> Vec<PathClass> {
            let list = self.list.as_ref().expect("a list");
            let entries = decode_paths(list, true).expect("a list within the rules");
            entries.iter().map(|entry| entry.class).collect()
        }
    }

    /// One AUDIO body as the viewer read it, without its frames.
    #[cfg(feature = "direct-audio")]
    #[derive(Debug)]
    struct Heard {
        seq: u32,
        capture_us: i64,
        flags: rdx_direct_audio::Flags,
        has_redundant: bool,
    }

    /// How far apart capture stamps the blocks of sound a test hands the session.
    #[cfg(feature = "direct-audio")]
    const BLOCK_US: i64 = 10_000;

    /// How far ahead of the host's clock a test's sound is stamped as captured: further than
    /// any test runs. The lane lets go of a block captured before sharing last turned on, by
    /// the host's clock; these blocks are stamped 10 ms apart however fast the test's turns
    /// run, so stamps that started at the clock could fall behind it and be taken for sound
    /// from before. Which blocks count as captured before is the lane's own tests' subject.
    #[cfg(feature = "direct-audio")]
    const SOUND_AHEAD_US: i64 = 600_000_000;

    #[cfg(feature = "direct-audio")]
    impl Heard {
        /// Whether this body, the first the viewer heard of a stream, shows that the stream
        /// began from a block captured at or after `from_us`: it is the stream's first frame
        /// (RESET, nothing redundant), or that frame was lost on the way and this one carries
        /// it as its redundant frame, captured one block earlier and still at or after
        /// `from_us`. A frame the sink refused once it was encoded, or one loopback dropped
        /// under load, is a loss the viewer tells by sequence (the Direct audio design, §5.2),
        /// and the RESET it said is lost with it. A stream that went on from before `from_us`
        /// says no RESET, and the frame it carries, if any, is from before `from_us`.
        fn begins_since(&self, from_us: i64) -> bool {
            if self.flags.reset {
                return !self.has_redundant && self.capture_us >= from_us;
            }
            self.has_redundant && self.capture_us - BLOCK_US >= from_us
        }
    }

    /// Both ends of one session and what they rest on.
    struct Desk {
        host: Host,
        viewer: Viewer,
        _stores: (ExperimentalLanHost, ExperimentalLanHelper),
    }

    impl Desk {
        /// Joins a session and starts the host's loop for it, with the lists `routes` gives
        /// a session that was let in the way `is_admitted_over_lan` says. The session itself
        /// always joined over LAN: no test can make a Tailscale device, and the route rule
        /// asks only which of the two a session is.
        async fn join(
            store: PathBuf,
            routes: &Arc<Routes>,
            is_admitted_over_lan: bool,
            startup: Duration,
        ) -> Self {
            let (host_end, viewer_end, host_store, viewer_store) = joined(store).await;
            let offer = routes.open(is_admitted_over_lan);
            Self {
                host: Host::start(host_end, offer, limits(startup), HostClipboard::new()),
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            }
        }

        /// As [`Self::join`] over LAN, for a viewer that asks for the features `names`.
        async fn join_asking(store: PathBuf, routes: &Arc<Routes>, names: &[&str]) -> Self {
            let asked = DesktopRequest {
                transport: Transport::Direct,
                features: features_of(names),
            };
            let (host_end, viewer_end, host_store, viewer_store) =
                joined_asking(store, asked).await;
            let offer = routes.open(true);
            Self {
                host: Host::start(host_end, offer, limits(STARTUP), HostClipboard::new()),
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            }
        }

        /// As [`Self::join_asking`], with the host's stills taken by a [`StandStills`].
        async fn join_with_stills(store: PathBuf, names: &[&str]) -> Self {
            let asked = DesktopRequest {
                transport: Transport::Direct,
                features: features_of(names),
            };
            let (host_end, viewer_end, host_store, viewer_store) =
                joined_asking(store, asked).await;
            let offer = routes(false).open(true);
            let stills = Some(Arc::new(StandStills::default()));
            let host = Host::start_with(
                host_end,
                offer,
                limits(STARTUP),
                HostClipboard::new(),
                true,
                stills,
            );
            Self {
                host,
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            }
        }

        fn stills(&self) -> &StandStills {
            self.host.stills.as_deref().expect("a stand-in for stills")
        }

        /// Asks for a still of `target` and gives both ends turns until it ended.
        async fn still_of(&mut self, target: StillTarget) -> Received {
            let ended = self.viewer.still_ends.len();
            self.viewer.ask_still(target).await;
            self.until("the still's end", |desk| {
                desk.viewer.still_ends.len() > ended
            })
            .await;
            self.viewer.still_ends[ended].clone()
        }

        async fn turn(&mut self) {
            self.host.tick();
            self.viewer.turn().await;
        }

        /// Gives both ends turns until `is_there`; a state that never comes fails the test.
        async fn until(&mut self, what: &str, is_there: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + LIMIT;
            while !is_there(self) {
                let stats = self.viewer.endpoint.stats();
                assert!(Instant::now() < deadline, "no {what}: {stats:?}");
                self.turn().await;
            }
        }

        async fn for_a_while(&mut self, time: Duration) {
            let until = Instant::now() + time;
            while Instant::now() < until {
                self.turn().await;
            }
        }

        /// The viewer offers and the session comes to present, with a grant in hand.
        async fn present(&mut self) -> Grant {
            self.until("address list", |desk| desk.viewer.list.is_some())
                .await;
            self.viewer.offer().await;
            self.presents().await
        }

        async fn presents(&mut self) -> Grant {
            let has_lease =
                |desk: &Self| desk.viewer.is_presenting() && !desk.viewer.grants.is_empty();
            self.until("presenting attempt with a grant", has_lease)
                .await;
            *self.viewer.grants.last().unwrap()
        }

        /// Waits for the host's loop to end, and then for the viewer to read its end of it.
        async fn ended(&mut self) -> (Ended, Option<AccessEnd>) {
            self.until("end of the loop", |desk| desk.host.running.is_finished())
                .await;
            let ended = (&mut self.host.running).await.unwrap();
            self.until("closed session", |desk| desk.viewer.is_closed)
                .await;
            ended
        }
    }

    /// The limits of a session with `startup` to validate an attempt in.
    fn limits(startup: Duration) -> Limits {
        Limits {
            startup: Instant::now() + startup,
            ..Limits::from_now()
        }
    }

    /// Runs one test with a pairing store of its own, on a loop of its own.
    pub(crate) fn desk_test<T: Future<Output = ()>>(test: impl FnOnce(PathBuf) -> T) {
        let _one_at_a_time = STORES.lock().unwrap_or_else(PoisonError::into_inner);
        let _timing = shared_timing();
        let name = format!("rdx-host-direct-{}", &rdx_control::nonce().unwrap()[..24]);
        let (store, owned) = new_store(&name);
        let _removed = Removed(owned);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, test(store));
    }

    /// A Direct session over an encoder that feeds synthetic frames, with capture running.
    fn running_direct() -> (DirectSession, Arc<DirectCapture>) {
        let controller = HostController::new_for(
            DmVersion::V2,
            HostConfig {
                enabled: true,
                preferred_port: 0,
                ephemeral_fallback: true,
                wake: Arc::new(|| {}),
                admission: Arc::new(|| {}),
                input: None,
                encoders: rdx_direct_media::CodecSet::H264_ONLY,
            },
        )
        .unwrap();
        let capture = Arc::new(DirectCapture::default());
        capture.install(FeedingEncoder::start(
            controller.frame_sink(),
            &capture,
            Arc::new(Mutex::new(Vec::new())),
        ));
        capture.set_running(true);
        assert!(capture.is_running());
        let direct = DirectSession::new(controller, Arc::clone(&capture), None, None);
        (direct, capture)
    }

    /// The loop of `session` before its first turn, for a test of its signal consumer.
    fn loop_of<'a>(
        session: &'a mut Session,
        shared: &'a Shared,
        routes: &Arc<Routes>,
        direct: DirectSession,
    ) -> Loop<'a, Shared> {
        let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
        Loop {
            session,
            shared,
            offer: routes.open(true),
            direct,
            report: None,
            writes: VecDeque::new(),
            backlog: VecDeque::new(),
            cursor_modes: VecDeque::new(),
            cursor_pending: None,
            quality_pending: None,
            audio_said: HostAudioState::Sending,
            sound: None,
            sharing_since: None,
            mic: None,
            mic_pending: None,
            clipboard: None,
            clipboard_incoming: None,
            clipboard_pending: None,
            offered: Vec::new(),
            offered_turn: 0,
            without_addresses: None,
            attempts: (0, 0),
            shutdown: None,
            grants: Grants::default(),
            limits: limits(STARTUP),
            displays: None,
            app_window: None,
            stills: None,
            origin: Instant::now(),
            idle_since: None,
            policy,
            host_tailscale_route: None,
            tailscale_path_checked_at: None,
        }
    }

    fn shutting_down() -> Shutdown {
        Shutdown {
            deadline: Instant::now() + DISCONNECT_WAIT,
            sent: false,
            received: false,
        }
    }

    /// The session owns wire refusal. This exercises the loop's signal-consumer boundary:
    /// an unsupported feature also refuses there, before and during shutdown, and the
    /// error remains a protocol error when the loop settles its end.
    #[test]
    fn an_unsettled_direct_feature_is_a_protocol_error_even_during_shutdown() {
        desk_test(|store| async move {
            let (mut session, mut peer, _host_store, _viewer_store) = joined(store).await;
            let shared = Arc::new(Shared::default());
            let (direct, capture) = running_direct();
            let routes = routes(false);
            let mut state = loop_of(&mut session, &shared, &routes, direct);
            for stopping in [false, true] {
                state.shutdown = stopping.then(shutting_down);
                let cursor = Signal::Control {
                    message: rdx_input::cursor::encode_mode(rdx_input::cursor::CursorMode::Local)
                        .to_vec(),
                };
                let quality = Signal::Control {
                    message: encode_request(quality_request()).unwrap().to_vec(),
                };
                let mic = Signal::Control {
                    message: rdx_input::mic::encode_request(rdx_input::mic::MicRequest {
                        state: rdx_input::mic::MicRequestState::Active,
                        flags: rdx_input::mic::MicRequestFlags::default(),
                    })
                    .unwrap()
                    .to_vec(),
                };
                let clipboard = Signal::Clipboard {
                    message: ClipboardMessage::Available {
                        version: 1,
                        max_text_bytes: rdx_session::clipboard::MAX_TEXT_BYTES,
                        chunk_bytes: rdx_session::clipboard::CHUNK_BYTES,
                    },
                };
                for signal in [cursor, clipboard, quality, mic] {
                    let result = state.signal(signal);
                    assert_eq!(result, Err("signal_protocol"));
                    assert_eq!(state.settle(result), Err("signal_protocol"));
                    assert!(state.cursor_modes.is_empty());
                    assert!(state.writes.is_empty());
                }
            }
            state.stop_media();
            assert!(!capture.is_running());
            drop(state);
            session.close().await.unwrap();
            peer.close().await.unwrap();
        });
    }

    /// The whole of a session: the list is the first message, the viewer presents on the
    /// cheaper address, a grant reaches it over UDP, its input reaches the host's controller
    /// under that grant, a viewport request ends nothing, and the viewer's disconnect is a
    /// clean end, after which no listener is left. The session joined over LAN, so it keeps
    /// its LAN entry although media is set to stay inside Tailscale.
    #[test]
    fn a_direct_session_presents_takes_input_under_its_grant_and_ends_cleanly() {
        desk_test(|store| async move {
            let mut desk = Desk::join(store, &routes(true), true, STARTUP).await;
            let grant = desk.present().await;
            assert!(
                is_dm_paths(&desk.viewer.received[0]),
                "the list comes first"
            );
            assert_eq!(
                desk.viewer.listed(),
                [PathClass::Wired, PathClass::Tailscale]
            );
            assert_eq!(desk.viewer.endpoint.selected_path(), Some(PathClass::Wired));
            assert!(desk.host.capture.is_running());

            desk.viewer.input(grant, 1, Message::Reset);
            let down = key(4, KeyTransition::Down);
            desk.viewer.input(grant, 2, Message::Input(down));
            desk.until("key", |desk| desk.host.applied.all() == [down])
                .await;

            let request = viewport::encode(Viewport::Pixels {
                width: 1280,
                height: 800,
            });
            desk.viewer.write(Lane::Control, &request).await;
            desk.for_a_while(Duration::from_millis(200)).await;
            assert!(!desk.host.running.is_finished());

            let port = desk.viewer.port();
            assert!(!is_free(six(), port) && !is_free(four(), port));
            desk.viewer.session.send(Signal::Disconnect).await.unwrap();
            let (ended, access) = desk.ended().await;
            assert_eq!((ended.result, access), (Ok(()), None));
            assert_eq!(desk.viewer.said, [Said::Disconnect]);
            let host = &ended.report.host;
            assert_eq!((host.attempts, host.validated), (1, 1));
            // The totals only a session without a peer reports: two addresses were
            // offered, the viewer validated the wired one, moved on from nothing, and at
            // least the grant it presented under went out.
            assert_eq!(
                (host.path_class, host.upgrades),
                (PathClass::Wired.code(), 0)
            );
            let peerless = ended.report.peerless.expect("a peerless session reports");
            assert_eq!(peerless.paths_offered, 2);
            assert!(peerless.grants_sent >= 1, "{peerless:?}");
            assert!(!desk.host.capture.is_running());
            assert!(is_free(six(), port) && is_free(four(), port));
        });
    }

    /// "Access removed mid-session": when the session says that its peer may stay no longer,
    /// the loop ends with that, Direct media has stopped before it returns, the lease is
    /// ended, which releases the held key, nothing the viewer sends afterwards is applied,
    /// and the viewer is told the session's own word for the end.
    #[test]
    fn a_session_whose_access_ended_stops_media_and_input_and_tells_the_viewer_why() {
        desk_test(|store| async move {
            let (host_end, viewer_end, host_store, viewer_store) = joined(store).await;
            let approval = host_end.lan_approval().expect("a LAN approval");
            let offer = routes(false).open(true);
            let mut desk = Desk {
                host: Host::start(host_end, offer, limits(STARTUP), HostClipboard::new()),
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            };
            let grant = desk.present().await;
            desk.viewer.input(grant, 1, Message::Reset);
            let (down, up) = (key(4, KeyTransition::Down), key(4, KeyTransition::Up));
            desk.viewer.input(grant, 2, Message::Input(down));
            desk.until("key", |desk| desk.host.applied.all() == [down])
                .await;
            let port = desk.viewer.port();

            approval.withdraw();
            let (ended, access) = desk.ended().await;
            assert!(ended.result.is_err());
            assert_eq!(access, Some(AccessEnd::LanHostingOff));
            assert!(!desk.host.capture.is_running());
            assert!(is_free(six(), port) && is_free(four(), port));
            let told = desk.viewer.session.ended_by_host();
            assert_eq!(told, Some(EndReason::LanHostingOff));

            // The viewer goes on sending under the grant it holds.
            let other = key(5, KeyTransition::Down);
            desk.viewer.input(grant, 3, Message::Input(other));
            desk.for_a_while(Duration::from_millis(300)).await;
            assert_eq!(desk.host.applied.all(), [down, up]);
        });
    }

    /// A host that stops says so before its disconnect, and a session that is stopped while
    /// the host goes on says only that it ends. Either way the end is a clean one, whether
    /// the viewer answers with its own disconnect or closes on the host's.
    #[test]
    fn a_host_that_stops_says_so_before_its_disconnect_and_a_stopped_session_does_not() {
        let stopped = vec![Said::Ended(EndReason::HostStopped), Said::Disconnect];
        for (is_host_stopping, said) in [(true, stopped), (false, vec![Said::Disconnect])] {
            desk_test(|store| async move {
                let mut desk = Desk::join(store, &routes(false), true, STARTUP).await;
                desk.present().await;
                if is_host_stopping {
                    desk.host.shared.note_host_stopping();
                }
                desk.host.shared.stop();
                let has_ended = |desk: &Desk| desk.viewer.said.contains(&Said::Disconnect);
                desk.until("disconnect of the host", has_ended).await;
                assert_eq!(desk.viewer.said, said);
                if is_host_stopping {
                    desk.viewer.session.send(Signal::Disconnect).await.unwrap();
                } else {
                    let _ = desk.viewer.session.close().await;
                }
                let (ended, access) = desk.ended().await;
                assert_eq!((ended.result, access), (Ok(()), None));
                assert!(!desk.host.capture.is_running());
            });
        }
    }

    /// "At every attempt end the host revokes the lease": the key the viewer held is
    /// released by the attempt's end, well before its lease would have run out by itself,
    /// the next attempt is granted under a later epoch only, what the viewer sends under the
    /// lease that ended is not applied, and input under the new one is.
    #[test]
    fn an_attempt_that_ends_takes_its_lease_with_it_and_the_next_starts_a_later_epoch() {
        desk_test(|store| async move {
            let mut desk = Desk::join(store, &routes(false), true, STARTUP).await;
            let first = desk.present().await;
            desk.viewer.input(first, 1, Message::Reset);
            let (down, up) = (key(4, KeyTransition::Down), key(4, KeyTransition::Up));
            // Under a grant that has only just come, the key's lease lasts a second from here.
            let granted = desk.viewer.grants.len();
            desk.until("fresh grant", |desk| desk.viewer.grants.len() > granted)
                .await;
            let fresh = *desk.viewer.grants.last().unwrap();
            let sent = Instant::now();
            desk.viewer.input(fresh, 2, Message::Input(down));
            desk.until("key", |desk| desk.host.applied.all() == [down])
                .await;

            desk.viewer.endpoint.stop(Reason::UserStopped);
            desk.until("release of the held key", |desk| {
                desk.host.applied.all() == [down, up]
            })
            .await;
            let by_itself = rdx_input::INACTIVITY_TIMEOUT.min(rdx_input::LEASE_LIFETIME);
            assert!(sent.elapsed() < by_itself * 6 / 10, "released by the end");
            assert!(!desk.host.capture.is_running());

            // The host takes a next offer no sooner than 100 ms after the last.
            desk.for_a_while(Duration::from_millis(150)).await;
            desk.viewer.retry().await;
            let second = desk.presents().await;
            let is_later = |grant: &Grant| grant.epoch.get() > first.epoch.get();
            assert!(desk.viewer.grants.iter().all(is_later));

            let other = key(5, KeyTransition::Down);
            desk.viewer.input(first, 3, Message::Input(other));
            desk.for_a_while(Duration::from_millis(300)).await;
            assert_eq!(desk.host.applied.all(), [down, up]);
            desk.viewer.input(second, 1, Message::Reset);
            desk.viewer.input(second, 2, Message::Input(other));
            desk.until("key under the new lease", |desk| {
                desk.host.applied.all() == [down, up, other]
            })
            .await;
        });
    }

    /// The loop tells the main thread of an attempt's end and of the next one's start in the
    /// order they came, also when the main thread was not run between them: the second
    /// attempt's input is applied under a grant of its own.
    #[test]
    fn an_attempt_that_validates_after_another_ended_takes_input_once_the_main_thread_runs() {
        /// Turns of the viewer and the host's loop alone, with no tick of the main thread.
        async fn without_ticks(desk: &mut Desk, what: &str, is_there: impl Fn(&Desk) -> bool) {
            let deadline = Instant::now() + LIMIT;
            while !is_there(desk) {
                assert!(Instant::now() < deadline, "no {what}");
                desk.viewer.turn().await;
            }
        }
        desk_test(|store| async move {
            let mut desk = Desk::join(store, &routes(false), true, STARTUP).await;
            let is_running =
                |desk: &Desk| desk.viewer.is_presenting() && desk.host.capture.is_running();
            let has_list = |desk: &Desk| desk.viewer.list.is_some();
            without_ticks(&mut desk, "address list", has_list).await;
            desk.viewer.offer().await;
            without_ticks(&mut desk, "first attempt", is_running).await;
            desk.viewer.endpoint.stop(Reason::UserStopped);
            let has_ended = |desk: &Desk| !desk.host.capture.is_running();
            without_ticks(&mut desk, "end of the first attempt", has_ended).await;
            // The host takes a next offer no sooner than 100 ms after the last.
            let later = Instant::now() + Duration::from_millis(150);
            let is_later = |_: &Desk| Instant::now() >= later;
            without_ticks(&mut desk, "time for a next offer", is_later).await;
            desk.viewer.retry().await;
            without_ticks(&mut desk, "second attempt", is_running).await;
            assert!(desk.host.applied.all().is_empty());

            // The main thread's first tick comes only now.
            let grant = desk.presents().await;
            desk.viewer.input(grant, 1, Message::Reset);
            let down = key(4, KeyTransition::Down);
            desk.viewer.input(grant, 2, Message::Input(down));
            desk.until("key under the second attempt's grant", |desk| {
                desk.host.applied.all() == [down]
            })
            .await;
        });
    }

    /// "Route setting", turned on during a session that was let in over Tailscale: the host
    /// stops listening on its LAN address, ends the attempt that used it and offers a list
    /// of tailnet entries only, on which the viewer's next attempt presents. Only once the
    /// session went by the setting is it in effect, which is when the host's report says so.
    #[test]
    fn media_set_to_stay_inside_tailscale_leaves_a_session_no_lan_address() {
        desk_test(|store| async move {
            let routes = routes(false);
            let mut desk = Desk::join(store, &routes, false, STARTUP).await;
            desk.present().await;
            assert_eq!(desk.viewer.endpoint.selected_path(), Some(PathClass::Wired));
            let port = desk.viewer.port();
            assert!(!is_free(six(), port), "media on the LAN address");

            routes.set_keeps_inside(true);
            assert_eq!(routes.word(), MediaState::Any);
            desk.until("setting in effect", |_| routes.word() == MediaState::Inside)
                .await;
            desk.until("closed LAN listener", |_| is_free(six(), port))
                .await;
            desk.until("end of the attempt on it", |desk| {
                !desk.host.capture.is_running()
            })
            .await;
            desk.until("narrower list", |desk| {
                desk.viewer.listed() == [PathClass::Tailscale]
            })
            .await;

            desk.viewer.retry().await;
            desk.presents().await;
            let path = desk.viewer.endpoint.selected_path();
            assert_eq!(path, Some(PathClass::Tailscale));
            let port = desk.viewer.port();
            assert!(is_free(six(), port) && !is_free(four(), port));
        });
    }

    /// What leaves a session no address to be offered.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Left {
        /// The route setting was turned on, and the host has only a LAN address.
        Narrowed,
        /// No interface of the host reports an address.
        NoInterface,
        /// Both at once: the setting was turned on while no interface reports an address.
        NarrowedWithNoInterface,
    }

    /// A session that the route setting leaves no address ends at once: the list it holds
    /// names a LAN address that the setting no longer allows it. That holds also when no
    /// interface reports an address at that moment, which by itself would let the session
    /// wait. One whose host reports no address for a while under an unchanged setting, as an
    /// interface that changes networks does, goes on presenting on the list it holds, and
    /// ends only when no address came back within its limit. So does a session that joined
    /// over LAN whatever becomes of the setting, which does not route it.
    #[test]
    fn a_session_left_no_address_ends_at_once_by_the_setting_and_after_its_limit_otherwise() {
        let wired = || {
            vec![PathEntry {
                class: PathClass::Wired,
                address: six(),
            }]
        };
        let brief = Duration::from_millis(600);
        for (left, is_over_lan) in [
            (Left::Narrowed, false),
            (Left::NoInterface, false),
            (Left::NarrowedWithNoInterface, false),
            (Left::NarrowedWithNoInterface, true),
        ] {
            let is_narrowed = left != Left::NoInterface;
            let ends_at_once = is_narrowed && !is_over_lan;
            desk_test(|store| async move {
                let (host_end, viewer_end, host_store, viewer_store) = joined(store).await;
                let routes = Routes::new();
                routes.set_entries(wired());
                routes.set_keeps_inside(false);
                let limits = Limits {
                    without_addresses: brief,
                    ..Limits::from_now()
                };
                let mut desk = Desk {
                    host: Host::start(
                        host_end,
                        routes.open(is_over_lan),
                        limits,
                        HostClipboard::new(),
                    ),
                    viewer: Viewer::new(viewer_end),
                    _stores: (host_store, viewer_store),
                };
                desk.present().await;
                if !is_narrowed {
                    routes.set_entries(Vec::new());
                    desk.for_a_while(brief / 2).await;
                    assert!(!desk.host.running.is_finished() && desk.viewer.is_presenting());
                    routes.set_entries(wired());
                    desk.for_a_while(brief).await;
                    assert!(!desk.host.running.is_finished(), "back in time");
                }
                let since = Instant::now();
                if is_narrowed {
                    routes.set_keeps_inside(true);
                }
                if left != Left::Narrowed {
                    routes.set_entries(Vec::new());
                }
                let has_ended = |desk: &Desk| desk.viewer.said.contains(&Said::Disconnect);
                desk.until("disconnect of the host", has_ended).await;
                let lasted = since.elapsed();
                let case = format!("{left:?} over LAN: {is_over_lan}, {lasted:?}");
                assert_eq!(lasted < brief, ends_at_once, "{case}");
                let _ = desk.viewer.session.close().await;
                let (ended, access) = desk.ended().await;
                assert_eq!((ended.result, access), (Ok(()), None));
                assert!(!desk.host.capture.is_running());
            });
        }
    }

    /// The display-switch design, section 10, "No input on the old display's geometry", over
    /// the real loop, controller and UDP: a select ends the lease, which releases the held key
    /// on the old display before capture is re-pointed; from then until the viewer shows the
    /// new picture no grant goes out and nothing the viewer sends is applied, a DISPLAY_READY of
    /// an older picture opens nothing, and input points at the new display before it resumes.
    #[test]
    fn a_switch_holds_input_from_the_lease_end_until_the_viewer_shows_the_new_picture() {
        desk_test(|store| async move {
            let names = [
                FEATURE_INPUT,
                FEATURE_VIEWPORT,
                rdx_session::FEATURE_DISPLAYS,
            ];
            let mut desk = Desk::join_asking(store, &routes(false), &names).await;
            let grant = desk.present().await;
            desk.viewer.input(grant, 1, Message::Reset);
            let (down, up) = (key(4, KeyTransition::Down), key(4, KeyTransition::Up));
            desk.viewer.input(grant, 2, Message::Input(down));
            desk.until("key", |desk| desk.host.applied.all() == [down])
                .await;
            desk.until("first state", |desk| {
                !desk.viewer.display_states().is_empty()
            })
            .await;
            let first = desk.viewer.display_states()[0].clone();
            assert!(!first.is_input_held);
            assert_eq!((first.picture_gen, first.current_display), (1, 1));
            let side = first.displays.iter().find(|entry| !entry.is_main);
            let side = side.expect("the second display").id;

            let select = displays::Select {
                display: side,
                serial: 1,
            };
            let select = displays::encode_select(select).unwrap();
            desk.viewer.write(Lane::Control, &select).await;
            desk.until("re-point", |desk| {
                desk.host.screens.asked.borrow().as_slice() == [SIDE_DISPLAY]
            })
            .await;
            // The lease ended before the re-point was asked, and the main thread revokes it in
            // the turn that asks, so the key is up by then, long before it would time out.
            assert_eq!(desk.host.applied.all(), [down, up], "released first");
            let grants = desk.viewer.grants.len();
            desk.viewer
                .input(grant, 3, Message::Input(key(5, KeyTransition::Down)));
            desk.for_a_while(Duration::from_millis(300)).await;
            assert!(desk.host.applied.rebinds().is_empty(), "no sample yet");

            desk.host.screens.shown.set(Some(SIDE_DISPLAY));
            let is_shown = |desk: &Desk| {
                let states = desk.viewer.display_states();
                states.last().is_some_and(|state| state.picture_gen == 2)
            };
            desk.until("state of the new picture", is_shown).await;
            let shown = desk.viewer.display_states().last().unwrap().clone();
            assert!(shown.is_input_held);
            assert_eq!(shown.current_display, side);
            assert_eq!(desk.host.applied.rebinds(), [SIDE_DISPLAY]);
            let older = displays::encode_ready(displays::Ready { picture_gen: 1 });
            desk.viewer.write(Lane::Control, &older.unwrap()).await;
            desk.for_a_while(Duration::from_millis(300)).await;
            assert_eq!(desk.viewer.grants.len(), grants, "no grant while held");
            assert_eq!(desk.host.applied.all(), [down, up]);

            let ready = displays::encode_ready(displays::Ready { picture_gen: 2 });
            desk.viewer.write(Lane::Control, &ready.unwrap()).await;
            desk.until("grant after ready", |desk| {
                desk.viewer.grants.len() > grants
            })
            .await;
            let resumed = *desk.viewer.grants.last().unwrap();
            assert_ne!(resumed.epoch, grant.epoch);
            desk.viewer.input(resumed, 1, Message::Reset);
            let after = key(6, KeyTransition::Down);
            desk.viewer.input(resumed, 2, Message::Input(after));
            desk.until("key on the new display", |desk| {
                desk.host.applied.all() == [down, up, after]
            })
            .await;
        });
    }

    /// The display-switch design, section 10, "Host loop": a malformed DISPLAY_SELECT ends a
    /// session that settled `displays` with `display_invalid`, and so does a malformed
    /// DISPLAY_READY.
    #[test]
    fn a_malformed_display_message_ends_a_displays_session() {
        let select = displays::encode_select(displays::Select {
            display: 1,
            serial: 1,
        });
        let ready = displays::encode_ready(displays::Ready { picture_gen: 1 });
        let mut short_select = select.unwrap().to_vec();
        short_select.pop();
        let mut zero_serial = select.unwrap().to_vec();
        zero_serial[8..10].copy_from_slice(&[0, 0]);
        let mut long_ready = ready.unwrap().to_vec();
        long_ready.push(0);
        for malformed in [short_select, zero_serial, long_ready] {
            desk_test(|store| async move {
                let names = [FEATURE_INPUT, rdx_session::FEATURE_DISPLAYS];
                let mut desk = Desk::join_asking(store, &routes(false), &names).await;
                desk.until("address list", |desk| desk.viewer.list.is_some())
                    .await;
                desk.viewer.write(Lane::Control, &malformed).await;
                let (ended, access) = desk.ended().await;
                assert_eq!((ended.result, access), (Err("display_invalid"), None));
            });
        }
    }

    /// A PNG as the wire reads one: the signature, an IHDR of `width` by `height`, `padding`
    /// bytes of another chunk and IEND. The wire checks no CRC, so they are zero.
    fn png(width: u32, height: u32, padding: usize) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = |name: &[u8; 4], body: &[u8]| {
            bytes.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(body);
            bytes.extend_from_slice(&[0; 4]);
        };
        let mut header = [width.to_be_bytes(), height.to_be_bytes()].concat();
        header.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(b"IHDR", &header);
        chunk(b"IDAT", &vec![7; padding]);
        chunk(b"IEND", &[]);
        bytes
    }

    /// What a viewer of a desktop session that takes stills asks for.
    const STILLS: [&str; 3] = [
        FEATURE_INPUT,
        rdx_session::FEATURE_DISPLAYS,
        rdx_session::FEATURE_STILLS,
    ];

    /// A still of every display is handed to the platform by the displays' keys in the wire's
    /// order, and what the platform took reaches the viewer whole, checked as the viewer core
    /// checks it, under the ids its DISPLAY_STATE gave those displays.
    #[test]
    fn every_display_goes_out_whole_under_the_ids_the_viewer_was_told_of() {
        desk_test(|store| async move {
            let mut desk = Desk::join_with_stills(store, &STILLS).await;
            let is_listed = |desk: &Desk| !desk.viewer.display_states().is_empty();
            desk.until("display state", is_listed).await;
            desk.viewer.ask_still(StillTarget::Displays {}).await;
            desk.until("hand-off", |desk| !desk.stills().begun().is_empty())
                .await;
            let keys = vec![DisplayKey::new(&[1; 16]), DisplayKey::new(&[2; 16])];
            let target = rdx_host::stills::Target::Displays(keys);
            assert_eq!(desk.stills().begun(), [(1, target)]);
            let (main, side) = (png(3456, 2234, 100_000), png(1920, 1080, 40_000));
            desk.stills().give(Ok(vec![main.clone(), side.clone()]));
            desk.until("the still", |desk| !desk.viewer.still_ends.is_empty())
                .await;
            let state = desk.viewer.display_states().pop().unwrap();
            let told: Vec<_> = state.displays.iter().map(|entry| Some(entry.id)).collect();
            let Received::Stills(stills) = &desk.viewer.still_ends[0] else {
                panic!("the still was taken: {:?}", desk.viewer.still_ends);
            };
            let delivered: Vec<_> = stills
                .iter()
                .map(|still| (still.display, &still.png))
                .collect();
            assert_eq!(delivered, [(told[0], &main), (told[1], &side)]);
        });
    }

    /// A request is resolved against what the session shows: a display id its DISPLAY_STATE
    /// never gave is `unknown_display`, the window of a desktop session `no_window`, and
    /// neither is handed to the platform.
    #[test]
    fn a_still_of_what_the_session_does_not_show_is_refused_and_taken_by_nobody() {
        desk_test(|store| async move {
            let mut desk = Desk::join_with_stills(store, &STILLS).await;
            let is_listed = |desk: &Desk| !desk.viewer.display_states().is_empty();
            desk.until("display state", is_listed).await;
            let unknown = desk.still_of(StillTarget::Display { display: 9 }).await;
            assert_eq!(unknown, Received::Failed(StillReason::UnknownDisplay));
            let window = desk.still_of(StillTarget::Window {}).await;
            assert_eq!(window, Received::Failed(StillReason::NoWindow));
            assert!(desk.stills().begun().is_empty());
        });
    }

    /// A session that shows an application's window cannot show a display (its capture takes
    /// no re-point), so a still of one is refused although the display list names it; and its
    /// window is taken only once the host read it shown, which no window here ever is.
    #[test]
    fn an_application_window_session_takes_a_still_of_no_display() {
        desk_test(|store| async move {
            let names = [
                rdx_session::FEATURE_APP_WINDOW,
                STILLS[0],
                STILLS[1],
                STILLS[2],
            ];
            let mut desk = Desk::join_with_stills(store, &names).await;
            let is_listed = |desk: &Desk| !desk.viewer.display_states().is_empty();
            desk.until("display state", is_listed).await;
            let listed = desk.viewer.display_states().pop().unwrap().displays[0].id;
            for target in [
                StillTarget::Display { display: listed },
                StillTarget::Displays {},
            ] {
                let refused = desk.still_of(target).await;
                assert_eq!(refused, Received::Failed(StillReason::UnknownDisplay));
            }
            let window = desk.still_of(StillTarget::Window {}).await;
            assert_eq!(window, Received::Failed(StillReason::NoWindow));
            assert!(desk.stills().begun().is_empty());
        });
    }

    /// The platform is told to let go of a still the viewer cancelled, and of the one it takes
    /// as the session's shutdown begins, before the host says its disconnect, so that no
    /// still's thread works on for a session that is ending.
    #[test]
    fn a_cancel_and_the_sessions_end_let_go_of_the_still_the_platform_takes() {
        desk_test(|store| async move {
            let mut desk = Desk::join_with_stills(store, &STILLS).await;
            let is_listed = |desk: &Desk| !desk.viewer.display_states().is_empty();
            desk.until("display state", is_listed).await;
            desk.viewer.ask_still(StillTarget::Displays {}).await;
            desk.until("hand-off", |desk| desk.stills().begun().len() == 1)
                .await;
            desk.viewer.cancel_still().await;
            desk.until("the cancel's answer", |desk| !desk.viewer.stills.is_open())
                .await;
            assert_eq!(desk.stills().cancelled(), [1]);
            desk.viewer.ask_still(StillTarget::Displays {}).await;
            desk.until("hand-off", |desk| desk.stills().begun().len() == 2)
                .await;
            desk.host.shared.stop();
            let has_ended = |desk: &Desk| desk.viewer.said.contains(&Said::Disconnect);
            desk.until("disconnect of the host", has_ended).await;
            assert_eq!(desk.stills().cancelled(), [1, 2]);
            assert!(
                !desk.host.running.is_finished(),
                "the loop still waits for the viewer's disconnect"
            );
            desk.viewer.session.send(Signal::Disconnect).await.unwrap();
            let (ended, _) = desk.ended().await;
            assert_eq!(ended.result, Ok(()));
        });
    }

    /// A session that ends on an error, with no shutdown of its own, lets go of its still too.
    #[test]
    fn a_session_that_ends_on_an_error_lets_go_of_the_still_the_platform_takes() {
        desk_test(|store| async move {
            let mut desk = Desk::join_with_stills(store, &STILLS).await;
            let is_listed = |desk: &Desk| !desk.viewer.display_states().is_empty();
            desk.until("display state", is_listed).await;
            desk.viewer.ask_still(StillTarget::Displays {}).await;
            desk.until("hand-off", |desk| !desk.stills().begun().is_empty())
                .await;
            let select = displays::encode_select(displays::Select {
                display: 1,
                serial: 1,
            });
            let mut malformed = select.unwrap().to_vec();
            malformed.pop();
            desk.viewer.write(Lane::Control, &malformed).await;
            let (ended, _) = desk.ended().await;
            assert_eq!(ended.result, Err("display_invalid"));
            assert_eq!(desk.stills().cancelled(), [1]);
        });
    }

    /// The screens, with the loop asking for another display while the main thread reads how
    /// the re-point it took stands, as the loop may at any moment of a display turn.
    struct Overtaken<'a> {
        screens: Screens,
        shared: &'a Shared,
    }

    impl DisplayCapture for Overtaken<'_> {
        fn changes(&self) -> u64 {
            self.screens.changes()
        }
        fn list(&self) -> Vec<NativeDisplay> {
            self.screens.list()
        }
        fn capturing(&self) -> Option<u32> {
            self.screens.capturing()
        }
        fn is_geometry_current(&self) -> bool {
            self.screens.is_geometry_current()
        }
        /// Its first sample is already set by the test.
        fn repoint(&self, display: u32, _fps: u32) -> bool {
            self.screens.asked.borrow_mut().push(display);
            true
        }
        fn repoint_state(&self) -> NativeRepoint {
            let main = DisplayKey::new(&[1; 16]);
            DisplayPlatform::repoint(self.shared, &main);
            self.screens.repoint_state()
        }
        fn sampling_fps(&self, display: u32) -> u32 {
            self.screens.sampling_fps(display)
        }
    }

    /// A re-point shown after the loop asked for a newer one is not the newer one's: the
    /// newer request stays pending, input is not pointed at the older display, and the next
    /// turn takes the newer request.
    #[test]
    fn a_late_shown_of_an_older_request_is_not_taken_for_the_newer_one() {
        let shared = Arc::new(Shared::default());
        let _ = shared.settle_direct_features(&features_of(&[rdx_session::FEATURE_DISPLAYS]));
        let mut watch = DisplayWatch::default();
        let quiet = Screens::default();
        follow_displays(&shared, &mut watch, &quiet, &mut |_| Ok(()));
        DisplayPlatform::repoint(&*shared, &DisplayKey::new(&[2; 16]));
        let overtaken = Overtaken {
            screens: Screens::default(),
            shared: &shared,
        };
        overtaken.screens.shown.set(Some(SIDE_DISPLAY));
        let rebound = RefCell::new(Vec::new());
        let mut rebind = |geometry: &Geometry| {
            rebound.borrow_mut().push(geometry.display_id());
            Ok(())
        };
        follow_displays(&shared, &mut watch, &overtaken, &mut rebind);
        assert_eq!(overtaken.screens.asked.borrow().as_slice(), [SIDE_DISPLAY]);
        assert_eq!(DisplayPlatform::repoint_state(&*shared), Repoint::Pending);
        assert!(
            rebound.borrow().is_empty(),
            "input stays on the display it had"
        );

        follow_displays(&shared, &mut watch, &quiet, &mut rebind);
        assert_eq!(quiet.asked.borrow().as_slice(), [MAIN_DISPLAY]);
    }

    /// The display-switch design, section 10, "Host loop": no state is written once the host
    /// said it is stopping, and the real loop writes an owed state ahead of a cursor relay
    /// message that waits for the same lane.
    #[test]
    fn a_display_state_goes_ahead_of_the_cursor_relay_and_never_after_the_stop() {
        desk_test(|store| async move {
            let asked = DesktopRequest {
                transport: Transport::Direct,
                features: features_of(&[
                    FEATURE_INPUT,
                    rdx_session::FEATURE_CURSOR,
                    rdx_session::FEATURE_DISPLAYS,
                ]),
            };
            let (mut session, mut peer, _host_store, _viewer_store) =
                joined_asking(store, asked).await;
            let shared = Arc::new(Shared::default());
            let _ = shared.settle_direct_features(session.features());
            let (direct, capture) = running_direct();
            let routes = routes(false);
            let mut state = loop_of(&mut session, &shared, &routes, direct);
            state.displays = Some(DisplaySwitch::new());
            let screens = Screens::default();
            let mut watch = DisplayWatch::default();
            follow_displays(&shared, &mut watch, &screens, &mut |_| Ok(()));
            state.turn_displays().unwrap();

            state.shutdown = Some(shutting_down());
            state.send_display_state().unwrap();
            assert!(state.writes.is_empty(), "no state after the stop");

            // The relay's first message, its HELLO, waits for the control lane while the state
            // is owed: the loop itself writes the state first, then the relay message.
            state.shutdown = None;
            let polled = shared
                .direct_cursor(None)
                .unwrap()
                .expect("the cursor is free");
            state.cursor_pending = Some(polled.message.expect("the relay's first message"));
            let wait = EventWait::new(None, None);
            let mut controls = Vec::new();
            let received = async {
                let deadline = Instant::now() + LIMIT;
                while controls.len() < 2 {
                    assert!(Instant::now() < deadline, "no control message");
                    match peer.receive(Duration::from_millis(5)).await.unwrap() {
                        Some(Signal::Control { message }) => controls.push(message),
                        Some(Signal::Direct { .. }) | None => {}
                        Some(_) => panic!("the loop wrote other than control and direct messages"),
                    }
                }
            };
            tokio::select! {
                () = received => {}
                ended = state.drive(&wait) => panic!("the loop ended: {ended:?}"),
            }
            assert_eq!(controls[0].get(5), Some(&displays::KIND_DISPLAY_STATE));
            assert_ne!(controls[1].get(5), Some(&displays::KIND_DISPLAY_STATE));
            assert!(
                state.cursor_pending.is_none(),
                "the relay message went second"
            );
            state.stop_media();
            assert!(!capture.is_running());
            drop(state);
            session.close().await.unwrap();
            peer.close().await.unwrap();
        });
    }

    /// A session with no validated attempt when its startup time is over ends, and a
    /// malformed viewport request ends one at once: neither goes on as an open session.
    #[test]
    fn a_session_that_never_validates_or_sends_a_malformed_request_ends() {
        desk_test(|store| async move {
            let brief = Duration::from_millis(400);
            let mut desk = Desk::join(store, &routes(false), true, brief).await;
            let (ended, access) = desk.ended().await;
            assert_eq!((ended.result, access), (Err("startup_timeout"), None));
            assert_eq!(ended.report.host.validated, 0);
        });
        desk_test(|store| async move {
            let mut desk = Desk::join(store, &routes(false), true, STARTUP).await;
            desk.until("address list", |desk| desk.viewer.list.is_some())
                .await;
            // A viewport request is ten bytes.
            desk.viewer
                .write(Lane::Control, b"RDXI\x01\x41\x05\x00\x03")
                .await;
            let (ended, access) = desk.ended().await;
            assert_eq!((ended.result, access), (Err("viewport_invalid"), None));
        });
    }

    /// "A malformed QUALITY_REQUEST (length, version 0, reserved bits, a field outside its
    /// wire range) ends the session with `quality_invalid`" (quality controls, "Trust and
    /// safety"), in each of those ways, at the loop's signal consumer of a session that
    /// settled `quality`; a well-formed one ends nothing. Once the shutdown began, none is
    /// read.
    #[test]
    fn each_malformed_quality_request_ends_a_quality_session_and_a_well_formed_one_does_not() {
        desk_test(|store| async move {
            let asked = DesktopRequest {
                transport: Transport::Direct,
                features: features_of(&[FEATURE_INPUT, FEATURE_QUALITY]),
            };
            let (mut session, mut peer, _host_store, _viewer_store) =
                joined_asking(store, asked).await;
            assert!(session.features().contains(FEATURE_QUALITY));
            let shared = Arc::new(Shared::default());
            let (direct, capture) = running_direct();
            let routes = routes(false);
            let mut state = loop_of(&mut session, &shared, &routes, direct);
            let control = |message: Vec<u8>| Signal::Control { message };
            let valid = encode_request(quality_request()).unwrap().to_vec();
            assert_eq!(state.signal(control(valid)), Ok(()));
            for (case, message) in malformed_requests() {
                let result = state.signal(control(message));
                assert_eq!(result, Err("quality_invalid"), "{case}");
                assert_eq!(state.settle(result), Err("quality_invalid"), "{case}");
            }
            state.shutdown = Some(shutting_down());
            for (case, message) in malformed_requests() {
                assert_eq!(state.signal(control(message)), Ok(()), "{case} in shutdown");
            }
            state.stop_media();
            assert!(!capture.is_running());
            drop(state);
            session.close().await.unwrap();
            peer.close().await.unwrap();
        });
    }

    /// Quality controls end to end at the wire ("Negotiation", "Routing", "Size"): a session
    /// that settled `quality` states its capture once the display is known; a request's scale
    /// reaches capture through the main thread's viewport, and the state reports the new size
    /// with the request's serial only once the main thread applied its box. A well-formed
    /// RDXI 0x44 whose body is malformed passes the session's own checks and then ends the
    /// session `quality_invalid`.
    #[test]
    fn a_quality_session_states_its_capture_applies_a_request_and_ends_on_a_malformed_one() {
        desk_test(|store| async move {
            let names = [FEATURE_INPUT, FEATURE_VIEWPORT, FEATURE_QUALITY];
            let mut desk = Desk::join_asking(store, &routes(false), &names).await;
            desk.present().await;
            desk.until("a first QUALITY_STATE", |desk| {
                !desk.viewer.states().is_empty()
            })
            .await;
            let first = desk.viewer.states()[0];
            assert_eq!(
                (first.serial, first.native_width, first.native_height),
                (0, 3456, 2234)
            );
            assert_eq!((first.capture_width, first.capture_height), (3456, 2234));

            let request = encode_request(quality_request()).unwrap();
            desk.viewer.write(Lane::Control, &request).await;
            let composed = Viewport::Pixels {
                width: 1728,
                height: 1117,
            };
            let is_applied = |state: &State| {
                state.serial == 1 && (state.capture_width, state.capture_height) == (1728, 1116)
            };
            desk.until("the request's size in a state", |desk| {
                let is_reported = desk.viewer.states().iter().any(is_applied);
                assert!(
                    !is_reported || desk.host.boxes.contains(&composed),
                    "reported before the main thread applied it: {:?}",
                    desk.host.boxes
                );
                is_reported
            })
            .await;
            assert_eq!(desk.host.boxes.last(), Some(&composed), "one size change");
            let changes = desk
                .host
                .boxes
                .iter()
                .filter(|applied| **applied != Viewport::Native);
            assert_eq!(changes.count(), 1, "{:?}", desk.host.boxes);

            let mut malformed = request;
            malformed[18] = 1;
            desk.viewer.write(Lane::Control, &malformed).await;
            let (ended, access) = desk.ended().await;
            assert_eq!((ended.result, access), (Err("quality_invalid"), None));
            assert!(ended.report.quality);
            assert!(ended.report.host.quality.manual);
        });
    }

    /// A host whose sessions without a peer may settle sound.
    #[cfg(feature = "direct-audio")]
    fn sounding() -> DesktopService {
        DesktopService::with_direct(features_of(&[FEATURE_INPUT, rdx_session::FEATURE_AUDIO]))
    }

    /// The two ends of a `direct` session that settled `audio`.
    #[cfg(feature = "direct-audio")]
    async fn joined_sounding(
        store: PathBuf,
    ) -> (Session, Session, ExperimentalLanHost, ExperimentalLanHelper) {
        let asked = DesktopRequest {
            transport: Transport::Direct,
            features: features_of(&[FEATURE_INPUT, rdx_session::FEATURE_AUDIO]),
        };
        let ends = joined_with(store, asked, &sounding()).await;
        assert!(ends.0.features().contains(rdx_session::FEATURE_AUDIO));
        ends
    }

    /// The Direct audio design, §5.1, §5.2 and §8 "Access ends mid-session": a session that
    /// settled `audio` sends nothing of what capture gave it before an attempt validated;
    /// its sound then starts as a stream of its own, seq 0 with RESET, from a block captured
    /// after validation; and once its access ended, the lane stopped with Direct media and
    /// nothing more reaches the viewer while capture goes on.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_session_with_sound_sends_it_from_validation_until_its_access_ends() {
        desk_test(|store| async move {
            let (host_end, viewer_end, host_store, viewer_store) = joined_sounding(store).await;
            let approval = host_end.lan_approval().expect("a LAN approval");
            let offer = routes(false).open(true);
            let mut desk = Desk {
                host: Host::start(host_end, offer, limits(STARTUP), HostClipboard::new()),
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            };
            for _ in 0..10 {
                desk.host.sound();
                desk.turn().await;
            }
            // Longer than a block stays fresh in the feed: none of these is taken after
            // validation.
            tokio::time::sleep(Duration::from_millis(60)).await;
            desk.present().await;
            let validated_from_us = desk.host.next_sound_us();
            let deadline = Instant::now() + LIMIT;
            while desk.viewer.heard().len() < 5 {
                assert!(Instant::now() < deadline, "no sound");
                desk.host.sound();
                desk.turn().await;
            }
            let heard = desk.viewer.heard();
            let first = &heard[0];
            assert!(first.begins_since(validated_from_us), "{first:?}");
            assert_eq!(first.flags.reset, first.seq == 0, "{first:?}");
            assert!(!first.flags.pause, "{first:?}");
            let seqs: Vec<_> = heard.iter().map(|body| body.seq).collect();
            assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
            assert!(
                desk.viewer.controls.is_empty(),
                "the sound never changed state"
            );

            approval.withdraw();
            let (ended, access) = desk.ended().await;
            assert_eq!(access, Some(AccessEnd::LanHostingOff));
            let audio = ended.report.audio.expect("the lane's totals");
            assert_eq!(audio.ended_by, None);
            for _ in 0..20 {
                desk.host.sound();
                desk.turn().await;
            }
            // Bodies sent before the lane stopped may still be arriving; none sent after.
            let heard = desk.viewer.heard().len() as u64;
            assert!(
                heard <= audio.sent,
                "{audio:?}, heard {heard}: sound after access ended"
            );
        });
    }

    /// A session that settled `audio` but was given no sound setting to follow fails closed:
    /// it starts no sound lane, and nothing capture gives it reaches the viewer.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_session_given_no_sound_setting_shares_no_sound() {
        desk_test(|store| async move {
            let (host_end, viewer_end, host_store, viewer_store) = joined_sounding(store).await;
            let approval = host_end.lan_approval().expect("a LAN approval");
            let offer = routes(false).open(true);
            let host = Host::start_following(
                host_end,
                offer,
                limits(STARTUP),
                HostClipboard::new(),
                false,
            );
            let mut desk = Desk {
                host,
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            };
            desk.present().await;
            for _ in 0..100 {
                desk.host.sound();
                desk.turn().await;
            }
            assert!(desk.viewer.heard().is_empty(), "sound without a setting");
            assert!(desk.viewer.controls.is_empty(), "a sound state was said");

            approval.withdraw();
            let (ended, _) = desk.ended().await;
            assert_eq!(ended.report.audio, None, "a sound lane ran");
        });
    }

    /// The Direct audio design, §5.5 and §5.6: AUDIO_STATE says each change of what the host
    /// does with the session's sound, once, and only then: nothing while it sends as a
    /// viewer takes it to, paused once for the policy's paused point, held while another
    /// `control` write is in flight, a reduced point that changes nothing says nothing, and
    /// once the shutdown began nothing more is said.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn audio_state_says_each_change_of_the_sound_once_and_nothing_after_shutdown_began() {
        use crate::direct_media::tests::executed;
        use rdx_direct_media::host::HostAction;
        use rdx_input::quality::SoundPoint;
        desk_test(|store| async move {
            let (mut session, mut peer, _host_store, _viewer_store) = joined_sounding(store).await;
            let shared = Arc::new(Shared::default());
            let (mut direct, _capture) = running_direct();
            let feed = shared.audio_feed();
            direct.enable_audio(true, |sink| {
                crate::direct_audio::AudioLane::start(sink, feed, true)
            });
            let routes = routes(false);
            let mut state = loop_of(&mut session, &shared, &routes, direct);
            let point = |state: &mut Loop<Shared>, point| {
                executed(&mut state.direct, vec![HostAction::SetAudioPoint(point)]);
            };
            state.send_audio_state().unwrap();
            assert!(state.writes.is_empty(), "sending needs no word");

            point(&mut state, SoundPoint::Paused);
            state.send_audio_state().unwrap();
            state.send_audio_state().unwrap();
            assert_eq!(state.writes.len(), 1, "paused, once");
            point(&mut state, SoundPoint::Reduced);
            state.send_audio_state().unwrap();
            assert_eq!(state.writes.len(), 1, "held behind the write in flight");
            let deadline = Instant::now() + LIMIT;
            while !state.writes.is_empty() {
                assert!(Instant::now() < deadline, "the write never finished");
                tokio::time::sleep(Duration::from_millis(1)).await;
                state.complete_writes().unwrap();
            }
            state.send_audio_state().unwrap();
            assert_eq!(state.writes.len(), 1, "sending again");
            point(&mut state, SoundPoint::Full);
            assert_eq!(state.audio_state_pending(), None);

            state.shutdown = Some(shutting_down());
            point(&mut state, SoundPoint::Paused);
            state.send_audio_state().unwrap();
            assert_eq!(state.writes.len(), 1, "nothing once the shutdown began");

            let mut said = Vec::new();
            while said.len() < 2 {
                assert!(Instant::now() < deadline, "said {said:?}");
                match peer.receive(Duration::from_millis(5)).await.unwrap() {
                    Some(Signal::Control { message }) => {
                        said.push(rdx_input::audio::decode_state(&message).unwrap());
                    }
                    Some(_) => panic!("only AUDIO_STATE is said"),
                    None => {}
                }
            }
            assert_eq!(said, [HostAudioState::Paused, HostAudioState::Sending]);
            state.stop_media();
            assert!(state.report.as_ref().unwrap().audio.is_some());
            drop(state);
            session.close().await.unwrap();
            peer.close().await.unwrap();
        });
    }
    /// The Direct audio design, §5.6 and §10 "Host setting": a session whose host stops
    /// sharing sound says off and goes by the change, after which nothing it is given
    /// reaches the viewer; sharing again, it says sending and its sound starts a new stream
    /// with RESET in the same attempt, its seq going on.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_session_follows_the_hosts_sound_setting_off_and_on_again() {
        use rdx_session::access::HostAudio;
        desk_test(|store| async move {
            let (host_end, viewer_end, host_store, viewer_store) = joined_sounding(store).await;
            let offer = routes(false).open(true);
            let mut desk = Desk {
                host: Host::start(host_end, offer, limits(STARTUP), HostClipboard::new()),
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            };
            desk.present().await;
            let deadline = Instant::now() + LIMIT;
            while desk.viewer.heard().len() < 5 {
                assert!(Instant::now() < deadline, "no sound");
                desk.host.sound();
                desk.turn().await;
            }

            let sharing = Arc::clone(&desk.host.sharing);
            sharing.set_shares(false);
            assert_eq!(
                sharing.word(),
                HostAudio::On,
                "before the session went by it"
            );
            while sharing.word() != HostAudio::Off {
                assert!(Instant::now() < deadline, "the session never went by off");
                desk.host.sound();
                desk.turn().await;
            }
            let off_from_us = desk.host.next_sound_us();
            for _ in 0..30 {
                desk.host.sound();
                desk.turn().await;
            }
            desk.until("AUDIO_STATE off", |desk| !desk.viewer.controls.is_empty())
                .await;
            let heard = desk.viewer.heard();
            assert!(
                heard.iter().all(|body| body.capture_us < off_from_us),
                "sound captured after the word said off"
            );
            let last_before = heard.last().expect("sound before off").seq;

            sharing.set_shares(true);
            let on_from_us = desk.host.next_sound_us();
            let is_resumed = |desk: &Desk| {
                desk.viewer
                    .heard()
                    .iter()
                    .any(|body| body.capture_us >= on_from_us)
            };
            while !is_resumed(&desk) {
                assert!(Instant::now() < deadline, "no sound once shared again");
                desk.host.sound();
                desk.turn().await;
            }
            let heard = desk.viewer.heard();
            let resumed = heard.iter().find(|body| body.capture_us >= off_from_us);
            let resumed = resumed.expect("sound after on");
            assert!(resumed.begins_since(off_from_us), "{resumed:?}");
            assert!(resumed.seq > last_before, "the attempt's seq goes on");
            desk.until("AUDIO_STATE sending", |desk| {
                desk.viewer.controls.len() == 2
            })
            .await;
            let said = desk.viewer.controls.iter();
            let said: Vec<_> = said
                .map(|message| rdx_input::audio::decode_state(message).unwrap())
                .collect();
            assert_eq!(said, [HostAudioState::Off, HostAudioState::Sending]);
        });
    }

    /// The Direct audio design, §5.6: the turn that finds the host's sharing off says off
    /// at once, ahead of a `control` write still in flight, and stops the lane in that same
    /// turn; with nothing on its way the session goes by the change at once.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_session_that_stops_sharing_says_off_behind_a_write_in_flight_and_stops_its_lane() {
        use crate::direct_media::tests::executed;
        use rdx_direct_media::host::HostAction;
        use rdx_input::quality::SoundPoint;
        use rdx_session::access::HostAudio;
        desk_test(|store| async move {
            let (mut session, mut peer, _host_store, _viewer_store) = joined_sounding(store).await;
            let shared = Arc::new(Shared::default());
            let (mut direct, _capture) = running_direct();
            let feed = shared.audio_feed();
            direct.enable_audio(true, |sink| {
                crate::direct_audio::AudioLane::start(sink, feed, true)
            });
            let routes = routes(false);
            let sharing = SoundSharing::new();
            sharing.set_shares(true);
            let mut state = loop_of(&mut session, &shared, &routes, direct);
            state.sound = Some(sharing.open());
            executed(
                &mut state.direct,
                vec![HostAction::SetAudioPoint(SoundPoint::Paused)],
            );
            state.send_audio_state().unwrap();
            assert_eq!(state.writes.len(), 1, "paused, in flight");

            state.follow_sharing().unwrap();
            assert!(state.direct.is_sharing(), "nothing changed");
            sharing.set_shares(false);
            state.follow_sharing().unwrap();
            assert_eq!(state.writes.len(), 2, "off, behind the write in flight");
            assert!(
                !state.direct.is_sharing(),
                "the lane stopped in the same turn"
            );
            assert_eq!(state.audio_state_pending(), None, "off was said once");
            assert_eq!(sharing.word(), HostAudio::Off);

            let deadline = Instant::now() + LIMIT;
            let mut said = Vec::new();
            while said.len() < 2 {
                assert!(Instant::now() < deadline, "said {said:?}");
                match peer.receive(Duration::from_millis(5)).await.unwrap() {
                    Some(Signal::Control { message }) => {
                        said.push(rdx_input::audio::decode_state(&message).unwrap());
                    }
                    Some(_) => panic!("only AUDIO_STATE is said"),
                    None => {}
                }
            }
            assert_eq!(said, [HostAudioState::Paused, HostAudioState::Off]);
            state.stop_media();
            drop(state);
            session.close().await.unwrap();
            peer.close().await.unwrap();
        });
    }
    /// The Direct audio design, §5.6: off is said before the lane stops. While the `control`
    /// lane has no room for it the lane goes on, and the session does not go by the change;
    /// once the session waited [`AUDIO_OFF_WAIT`] the lane stops all the same, and off is said
    /// as soon as there is room.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_session_keeps_its_sound_until_it_could_say_off_or_waited_for_room_to() {
        use rdx_session::{access::HostAudio, CONTROL_QUEUE};
        desk_test(|store| async move {
            let (mut session, mut peer, _host_store, _viewer_store) = joined_sounding(store).await;
            let shared = Arc::new(Shared::default());
            let (mut direct, _capture) = running_direct();
            let feed = shared.audio_feed();
            direct.enable_audio(true, |sink| {
                crate::direct_audio::AudioLane::start(sink, feed, true)
            });
            let routes = routes(false);
            let sharing = SoundSharing::new();
            sharing.set_shares(true);
            let paused = rdx_input::audio::encode_state(HostAudioState::Paused).unwrap();
            let mut held = Vec::new();
            for _ in 0..CONTROL_QUEUE {
                let receipt = session.enqueue_control(&paused).unwrap();
                held.push(receipt.expect("room"));
            }
            let mut state = loop_of(&mut session, &shared, &routes, direct);
            state.sound = Some(sharing.open());
            sharing.set_shares(false);
            state.follow_sharing().unwrap();
            assert!(state.direct.is_sharing(), "not stopped before off is said");
            assert!(state.writes.is_empty());
            assert_eq!(
                sharing.word(),
                HostAudio::On,
                "the session did not go by it"
            );

            state.sharing_since = Some(Instant::now() - AUDIO_OFF_WAIT);
            state.follow_sharing().unwrap();
            assert!(!state.direct.is_sharing(), "stopped once the wait was over");
            assert_eq!(sharing.word(), HostAudio::Off);
            assert_eq!(state.audio_state_pending(), Some(HostAudioState::Off));

            let deadline = Instant::now() + LIMIT;
            let observed = |mut receipt: SendReceipt| async move {
                while receipt.try_complete().unwrap().is_none() {
                    assert!(Instant::now() < deadline, "a write never finished");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            observed(held.pop().unwrap()).await;
            state.send_audio_state().unwrap();
            assert_eq!(state.writes.len(), 1, "off, once there was room");
            let mut said = Vec::new();
            while said.len() < CONTROL_QUEUE + 1 {
                assert!(Instant::now() < deadline, "said {said:?}");
                match peer.receive(Duration::from_millis(5)).await.unwrap() {
                    Some(Signal::Control { message }) => {
                        said.push(rdx_input::audio::decode_state(&message).unwrap());
                    }
                    Some(_) => panic!("only AUDIO_STATE is said"),
                    None => {}
                }
            }
            assert_eq!(said.last(), Some(&HostAudioState::Off));
            for receipt in held {
                observed(receipt).await;
            }
            state.stop_media();
            drop(state);
            session.close().await.unwrap();
            peer.close().await.unwrap();
        });
    }

    /// After a validated Direct media attempt drops (e.g. an iOS app suspended without TCP FIN),
    /// a silent peer with no new attempt or signaling traffic is retired at `post_attempt_idle`
    /// instead of holding the host occupied indefinitely.
    #[test]
    fn a_session_ends_on_idle_timeout_after_its_attempt_drops_without_signaling() {
        desk_test(|store| async move {
            let (host_end, viewer_end, host_store, viewer_store) = joined(store).await;
            let routes = routes(false);
            let idle = Duration::from_millis(300);
            let limits = Limits {
                post_attempt_idle: idle,
                ..Limits::from_now()
            };
            let mut desk = Desk {
                host: Host::start(host_end, routes.open(false), limits, HostClipboard::new()),
                viewer: Viewer::new(viewer_end),
                _stores: (host_store, viewer_store),
            };
            desk.present().await;
            // Drop Direct UDP media while leaving the TCP signaling connection open and silent.
            desk.viewer.endpoint.stop(Reason::UserStopped);
            desk.until("capture stops after attempt ends", |desk| {
                !desk.host.capture.is_running()
            })
            .await;
            let (ended, access) = desk.ended().await;
            assert_eq!((ended.result, access), (Err("idle_timeout"), None));
            assert!(ended.cleanup_confirmed);
            assert!(!desk.host.capture.is_running());
        });
    }

    /// Stopping an active session whose peer socket is half-open (never echoes Disconnect) drains
    /// capture cleanly within `DISCONNECT_WAIT` so same-peer reconnect takeover does not hang.
    #[test]
    fn stopping_a_session_with_a_silent_peer_finishes_within_disconnect_wait() {
        desk_test(|store| async move {
            let mut desk = Desk::join(store, &routes(false), true, STARTUP).await;
            desk.present().await;
            let started = Instant::now();
            desk.host.shared.stop();
            let (ended, access) = desk.ended().await;
            assert_eq!((ended.result, access), (Err(DISCONNECT_TIMEOUT), None));
            assert!(ended.cleanup_confirmed);
            assert!(!desk.host.capture.is_running());
            assert!(
                started.elapsed() < DISCONNECT_WAIT + Duration::from_secs(2),
                "took {:?}",
                started.elapsed()
            );
        });
    }

    /// H10 / #153 H1: a pre-`v2-ll` ECN-only viewer (settling `ecn` without `v2-ll`) MUST present
    /// cleanly with zero rejected packets against an upgraded host offering `v2-ll`, proving
    /// wire-breaking low-latency extensions (`unpadded_shards`, `compact_ping`, `adaptive_fec`)
    /// are gated on `FEATURE_V2_LOW_LATENCY` rather than piggybacked on `FEATURE_ECN`; and an
    /// upgraded viewer settling both `ecn` and `v2-ll` negotiates and presents cleanly too.
    #[test]
    fn ecn_only_viewer_presents_against_v2_ll_host_without_wire_breakage() {
        let host_service = DesktopService::with_direct(features_of(&[
            FEATURE_INPUT,
            rdx_session::FEATURE_ECN,
            rdx_session::FEATURE_V2_LOW_LATENCY,
        ]));

        // Case 1: legacy ECN-only viewer (asks `ecn` only, enables only `enable_ecn()`).
        desk_test(|store| {
            let service = host_service.clone();
            async move {
                let asked = DesktopRequest {
                    transport: Transport::Direct,
                    features: features_of(&[FEATURE_INPUT, rdx_session::FEATURE_ECN]),
                };
                let (host_end, viewer_end, host_store, viewer_store) =
                    joined_with(store, asked, &service).await;
                assert!(viewer_end.features().contains(rdx_session::FEATURE_ECN));
                assert!(!viewer_end
                    .features()
                    .contains(rdx_session::FEATURE_V2_LOW_LATENCY));
                let offer = routes(false).open(true);
                let host = Host::start(host_end, offer, limits(STARTUP), HostClipboard::new());
                let viewer = Viewer::new(viewer_end);
                viewer.endpoint.enable_ecn();
                let mut desk = Desk {
                    host,
                    viewer,
                    _stores: (host_store, viewer_store),
                };
                desk.present().await;
                assert_eq!(desk.viewer.endpoint.stats().packets_rejected, 0);
                desk.viewer.session.send(Signal::Disconnect).await.unwrap();
                let _ = desk.ended().await;
            }
        });

        // Case 2: upgraded viewer settling both `ecn` and `v2-ll`.
        desk_test(|store| {
            let service = host_service.clone();
            async move {
                let asked = DesktopRequest {
                    transport: Transport::Direct,
                    features: features_of(&[
                        FEATURE_INPUT,
                        rdx_session::FEATURE_ECN,
                        rdx_session::FEATURE_V2_LOW_LATENCY,
                    ]),
                };
                let (host_end, viewer_end, host_store, viewer_store) =
                    joined_with(store, asked, &service).await;
                assert!(viewer_end.features().contains(rdx_session::FEATURE_ECN));
                assert!(viewer_end
                    .features()
                    .contains(rdx_session::FEATURE_V2_LOW_LATENCY));
                let offer = routes(false).open(true);
                let host = Host::start(host_end, offer, limits(STARTUP), HostClipboard::new());
                let viewer = Viewer::new(viewer_end);
                viewer.endpoint.enable_ecn();
                viewer.endpoint.enable_compact_ping();
                viewer.endpoint.enable_unpadded_shards();
                viewer.endpoint.enable_adaptive_fec();
                let mut desk = Desk {
                    host,
                    viewer,
                    _stores: (host_store, viewer_store),
                };
                desk.present().await;
                assert_eq!(desk.viewer.endpoint.stats().packets_rejected, 0);
                desk.viewer.session.send(Signal::Disconnect).await.unwrap();
                let _ = desk.ended().await;
            }
        });
    }

    struct TestMicBackend {
        availability: Mutex<crate::virtual_mic::VirtualMicAvailability>,
        opens: std::sync::atomic::AtomicUsize,
        closes: std::sync::atomic::AtomicUsize,
        armed: Mutex<Vec<bool>>,
        close_gate: Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                std::sync::mpsc::Receiver<()>,
            )>,
        >,
    }

    impl TestMicBackend {
        fn new(availability: crate::virtual_mic::VirtualMicAvailability) -> Arc<Self> {
            Arc::new(Self {
                availability: Mutex::new(availability),
                opens: std::sync::atomic::AtomicUsize::new(0),
                closes: std::sync::atomic::AtomicUsize::new(0),
                armed: Mutex::new(Vec::new()),
                close_gate: Mutex::new(None),
            })
        }

        fn hold_next_close(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            *self.close_gate.lock().unwrap() = Some((started_tx, release_rx));
            (started_rx, release_tx)
        }
    }

    struct TestMicHandle {
        backend: Arc<TestMicBackend>,
        closed: std::sync::atomic::AtomicBool,
        _source: crate::virtual_mic::MicRenderSource,
    }

    impl TestMicHandle {
        fn finish_close(&self) {
            if !self.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let gate = self.backend.close_gate.lock().unwrap().take();
                if let Some((started_tx, release_rx)) = gate {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }
                self.backend
                    .closes
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
    }

    impl crate::virtual_mic::VirtualMicHandle for TestMicHandle {
        fn set_active(
            &self,
            active: bool,
        ) -> std::result::Result<(), crate::virtual_mic::VirtualMicError> {
            self.backend.armed.lock().unwrap().push(active);
            Ok(())
        }

        fn sink_telemetry(&self) -> crate::virtual_mic::VirtualMicTelemetry {
            crate::virtual_mic::VirtualMicTelemetry::default()
        }

        fn close(self: Box<Self>) {
            self.finish_close();
        }
    }

    impl Drop for TestMicHandle {
        fn drop(&mut self) {
            self.finish_close();
        }
    }

    impl crate::virtual_mic::VirtualMicBackend for Arc<TestMicBackend> {
        fn probe(&self) -> crate::virtual_mic::VirtualMicProbe {
            crate::virtual_mic::VirtualMicProbe {
                availability: *self.availability.lock().unwrap(),
                kind: crate::virtual_mic::VirtualMicKind::Stub,
                driver_version: Some("1.0.0".into()),
            }
        }

        fn open(
            &self,
            source: crate::virtual_mic::MicRenderSource,
        ) -> std::result::Result<
            Box<dyn crate::virtual_mic::VirtualMicHandle>,
            crate::virtual_mic::VirtualMicError,
        > {
            self.opens.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Ok(Box::new(TestMicHandle {
                backend: Arc::clone(self),
                closed: std::sync::atomic::AtomicBool::new(false),
                _source: source,
            }))
        }
    }

    struct WithMic {
        shared: Arc<Shared>,
        backend: Arc<TestMicBackend>,
        mic_active: Arc<std::sync::atomic::AtomicBool>,
    }

    impl PeerlessHost for WithMic {
        fn attach_direct_wake(&self, wake: SenderWake) {
            PeerlessHost::attach_direct_wake(&*self.shared, wake);
        }
        #[cfg(feature = "direct-audio")]
        fn audio_feed(&self) -> Arc<AudioFeed> {
            PeerlessHost::audio_feed(&*self.shared)
        }
        fn is_stopping(&self) -> bool {
            PeerlessHost::is_stopping(&*self.shared)
        }
        fn is_host_stopping(&self) -> bool {
            PeerlessHost::is_host_stopping(&*self.shared)
        }
        fn take_quality_capture(&self) -> Option<Capture> {
            PeerlessHost::take_quality_capture(&*self.shared)
        }
        fn sampling_fps(&self) -> u32 {
            PeerlessHost::sampling_fps(&*self.shared)
        }
        fn set_quality_scale(&self, long_edge_permille: u16) {
            PeerlessHost::set_quality_scale(&*self.shared, long_edge_permille);
        }
        fn direct_attempt_started(&self) {
            PeerlessHost::direct_attempt_started(&*self.shared);
        }
        fn direct_attempt_ended(&self) {
            PeerlessHost::direct_attempt_ended(&*self.shared);
        }
        fn take_direct_grant(&self) -> Option<[u8; 24]> {
            PeerlessHost::take_direct_grant(&*self.shared)
        }
        fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>> {
            PeerlessHost::direct_cursor(&*self.shared, mode)
        }
        fn receive_direct_control(&self, message: &[u8]) -> Result<()> {
            PeerlessHost::receive_direct_control(&*self.shared, message)
        }
        fn displays(&self) -> Option<&dyn DisplayPlatform> {
            PeerlessHost::displays(&*self.shared)
        }
        fn app_window(&self) -> Option<&dyn AppWindowPlatform> {
            PeerlessHost::app_window(&*self.shared)
        }
        fn stills(&self) -> Option<&dyn StillPlatform> {
            PeerlessHost::stills(&*self.shared)
        }
        fn set_mic_active(&self, active: bool) {
            self.mic_active
                .store(active, std::sync::atomic::Ordering::Release);
        }
        fn virtual_mic_backend(&self) -> Arc<dyn crate::virtual_mic::VirtualMicBackend> {
            Arc::new(Arc::clone(&self.backend))
        }
    }

    async fn join_with_mic(
        store: PathBuf,
        availability: crate::virtual_mic::VirtualMicAvailability,
        allows_mic: bool,
    ) -> (
        Desk,
        Arc<TestMicBackend>,
        Arc<crate::mic_setting::Allowing>,
        Arc<std::sync::atomic::AtomicBool>,
        rdx_session::lan::SessionApproval,
    ) {
        let host_service = DesktopService::with_direct(features_of(&[
            FEATURE_INPUT,
            rdx_session::FEATURE_MICROPHONE,
        ]));
        let asked = DesktopRequest {
            transport: Transport::Direct,
            features: features_of(&[FEATURE_INPUT, rdx_session::FEATURE_MICROPHONE]),
        };
        let (host_end, viewer_end, host_store, viewer_store) =
            joined_with(store, asked, &host_service).await;
        let approval = host_end.lan_approval().expect("a LAN approval");
        assert!(host_end
            .features()
            .contains(rdx_session::FEATURE_MICROPHONE));
        let offer = routes(false).open(true);
        let shared = Arc::new(Shared::default());
        let wake = SenderWake::default();
        let controller_wake = wake.clone();
        let config = HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(move || controller_wake.wake()),
            admission: Arc::new(|| {}),
            input: shared.settle_direct_features(host_end.features()),
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
        };
        let mut controller = HostController::new_for(DmVersion::V2, config).unwrap();
        controller.set_allow_loopback(true);
        let binding = host_end.direct_binding().expect("a binding");
        controller.set_binding(*binding.as_bytes()).unwrap();
        let capture = Arc::new(DirectCapture::default());
        capture.install(FeedingEncoder::start(
            controller.frame_sink(),
            &capture,
            Arc::new(Mutex::new(Vec::new())),
        ));
        let direct = DirectSession::new(controller, Arc::clone(&capture), None, None);
        let sharing = SoundSharing::new();
        sharing.set_shares(true);
        let mic_allowing = crate::mic_setting::Allowing::new();
        mic_allowing.set_allows(allows_mic);
        let settings = Settings {
            offer,
            sound: Some(sharing.open()),
            mic: Some(mic_allowing.open()),
        };
        let backend = TestMicBackend::new(availability);
        let mic_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host_impl = Arc::new(WithMic {
            shared: Arc::clone(&shared),
            backend: Arc::clone(&backend),
            mic_active: Arc::clone(&mic_active),
        });
        let parts = (
            host_end,
            settings,
            direct,
            HostClipboard::new(),
            wake,
            limits(STARTUP),
        );
        let running = tokio::task::spawn_local(run_until_closed(host_impl, parts));
        let applied = Applied::default();
        let host = Host {
            shared,
            capture,
            input: Controller::new(SessionEpoch::new(7).unwrap(), applied.clone()),
            applied,
            screens: Screens::default(),
            watch: DisplayWatch::default(),
            boxes: Vec::new(),
            started: std::time::Instant::now(),
            #[cfg(feature = "direct-audio")]
            sounded: 0,
            #[cfg(feature = "direct-audio")]
            sound_from_us: rdx_direct_media::now_us() + SOUND_AHEAD_US,
            #[cfg(feature = "direct-audio")]
            sharing,
            running,
            stills: None,
        };
        let desk = Desk {
            host,
            viewer: Viewer::new(viewer_end),
            _stores: (host_store, viewer_store),
        };
        (desk, backend, mic_allowing, mic_active, approval)
    }

    /// A host whose virtual mic driver is absent still settles `microphone` when `host-mic.json`
    /// is on, immediately sends `0x8d` `MIC_STATE::DriverMissing`, refuses to open the backend on
    /// `0x49` `Active`, and never sets the active-mic host notice.
    #[test]
    fn microphone_missing_driver_emits_driver_missing_and_stays_fail_closed() {
        desk_test(|store| async move {
            let (mut desk, backend, _allowing, mic_active, _approval) = join_with_mic(
                store,
                crate::virtual_mic::VirtualMicAvailability::NotInstalled,
                true,
            )
            .await;
            desk.present().await;
            desk.until("DriverMissing mic state", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == rdx_input::mic::MicHostState::DriverMissing)
            })
            .await;
            let active_req = rdx_input::mic::encode_request(rdx_input::mic::MicRequest {
                state: rdx_input::mic::MicRequestState::Active,
                flags: rdx_input::mic::MicRequestFlags::default(),
            })
            .unwrap();
            desk.viewer.write(Lane::Control, &active_req).await;
            desk.for_a_while(Duration::from_millis(120)).await;
            assert_eq!(backend.opens.load(std::sync::atomic::Ordering::Acquire), 0);
            assert!(!mic_active.load(std::sync::atomic::Ordering::Acquire));
            desk.viewer.session.send(Signal::Disconnect).await.unwrap();
            let (ended, _) = desk.ended().await;
            assert_eq!(ended.result, Ok(()));
        });
    }

    /// End-to-end reverse microphone session contract: `0x49` Active/Off/PushToTalk transitions
    /// keep the virtual mic handle open across toggles, 10 malformed `0x31` UDP packets within 1 s
    /// trip the watchdog into `MIC_STATE::DriverError` and close the handle without ending video,
    /// and toggling `host-mic.json` off mid-session emits `MIC_STATE::HostOff`, clears the notice,
    /// closes the handle, and settles `Allowing::word()` to `HostMic::Off`.
    #[test]
    fn microphone_lifecycle_malformed_udp_watchdog_and_host_mic_off_teardown() {
        use rdx_input::mic::{
            encode_request, MicHostState, MicRequest, MicRequestFlags, MicRequestState,
        };
        use std::sync::atomic::Ordering;

        desk_test(|store| async move {
            let (mut desk, backend, allowing, mic_active, _approval) = join_with_mic(
                store,
                crate::virtual_mic::VirtualMicAvailability::Ready,
                true,
            )
            .await;
            desk.present().await;
            desk.until("initial Ready mic state", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Ready)
            })
            .await;

            // 1. Viewer requests Active -> host opens handle, sets active-mic notice, replies Active.
            let active_req = encode_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            })
            .unwrap();
            desk.viewer.write(Lane::Control, &active_req).await;
            desk.until("Active mic state", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Active)
            })
            .await;
            assert!(mic_active.load(Ordering::Acquire));
            assert_eq!(backend.opens.load(Ordering::Acquire), 1);

            // 2. Viewer requests Off -> disarms without closing handle, clears active-mic notice.
            let off_req = encode_request(MicRequest {
                state: MicRequestState::Off,
                flags: MicRequestFlags::default(),
            })
            .unwrap();
            desk.viewer.write(Lane::Control, &off_req).await;
            desk.until("Ready after Off", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Ready)
            })
            .await;
            assert!(!mic_active.load(Ordering::Acquire));
            assert_eq!(backend.closes.load(Ordering::Acquire), 0);

            // 3. Viewer requests PushToTalk -> re-arms the same open handle.
            let ptt_req = encode_request(MicRequest {
                state: MicRequestState::PushToTalk,
                flags: MicRequestFlags::default(),
            })
            .unwrap();
            desk.viewer.write(Lane::Control, &ptt_req).await;
            desk.until("Active after PushToTalk", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Active)
            })
            .await;
            assert!(mic_active.load(Ordering::Acquire));
            assert_eq!(backend.opens.load(Ordering::Acquire), 1);

            // 4. Send 10 malformed 0x31 UDP mic packets (valid wire length >= MIC_AUDIO_BODY_MIN_LEN,
            // invalid AudioBody payload) -> trips watchdog into DriverError, clears active-mic notice,
            // closes handle, while Direct session stays alive.
            for seq in 0u8..12 {
                let mut malformed_body = [0xffu8; 32];
                malformed_body[0] = seq;
                desk.viewer
                    .endpoint
                    .send_mic_audio(&malformed_body)
                    .expect("send malformed 0x31 mic packet");
            }
            desk.until("DriverError after 10 malformed 0x31 packets", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::DriverError)
            })
            .await;
            assert!(!mic_active.load(Ordering::Acquire));
            assert!(!desk.host.running.is_finished());
            desk.until("virtual mic closed after watchdog fault", |_| {
                backend.closes.load(Ordering::Acquire) == 1
            })
            .await;

            // 5. Viewer resets via Off -> Active, then host toggles host-mic.json OFF mid-session.
            desk.viewer.write(Lane::Control, &off_req).await;
            desk.until("Ready after fault clear", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Ready)
            })
            .await;
            desk.viewer.write(Lane::Control, &active_req).await;
            desk.until("Active before HostOff", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Active)
            })
            .await;
            assert_eq!(backend.opens.load(Ordering::Acquire), 2);
            assert!(mic_active.load(Ordering::Acquire));

            allowing.set_allows(false);
            desk.until("HostOff and handle closed", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::HostOff)
                    && allowing.word() == rdx_session::access::HostMic::Off
            })
            .await;
            assert!(!mic_active.load(Ordering::Acquire));
            assert_eq!(backend.closes.load(Ordering::Acquire), 2);

            desk.viewer.session.send(Signal::Disconnect).await.unwrap();
            let (ended, _) = desk.ended().await;
            assert_eq!(ended.result, Ok(()));
        });
    }

    /// A malformed `0x49` `MIC_REQUEST` fails the session closed (`mic_invalid`) and closes any
    /// open virtual mic handle synchronously during teardown.
    #[test]
    fn malformed_mic_request_fails_session_closed_and_tears_down_virtual_mic() {
        use rdx_input::mic::{
            encode_request, MicHostState, MicRequest, MicRequestFlags, MicRequestState,
        };
        use std::sync::atomic::Ordering;

        desk_test(|store| async move {
            let (mut desk, backend, _allowing, mic_active, _approval) = join_with_mic(
                store,
                crate::virtual_mic::VirtualMicAvailability::Ready,
                true,
            )
            .await;
            desk.present().await;
            let active_req = encode_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            })
            .unwrap();
            desk.viewer.write(Lane::Control, &active_req).await;
            desk.until("Active mic state", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Active)
            })
            .await;
            assert!(mic_active.load(Ordering::Acquire));

            // Craft a valid control header carrying KIND_MIC_REQUEST (0x49) with a reserved state byte (0xfe).
            let mut malformed = active_req;
            malformed[6] = 0xfe;
            desk.viewer.write(Lane::Control, &malformed).await;
            let (ended, _) = desk.ended().await;
            assert_eq!(ended.result, Err("mic_invalid"));
            assert!(!mic_active.load(Ordering::Acquire));
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
        });
    }

    /// Access revocation (`LanHostingOff`) must immediately clear `takes_mic`, active-mic notice,
    /// capture, and UDP listeners BEFORE waiting on a slow virtual mic driver `close()`, without
    /// blocking the `current_thread` Tokio session runtime.
    #[test]
    fn access_revocation_cuts_off_media_and_notice_before_blocking_mic_close() {
        use rdx_input::mic::{
            encode_request, MicHostState, MicRequest, MicRequestFlags, MicRequestState,
        };
        use std::sync::atomic::Ordering;

        desk_test(|store| async move {
            let (mut desk, backend, _allowing, mic_active, approval) = join_with_mic(
                store,
                crate::virtual_mic::VirtualMicAvailability::Ready,
                true,
            )
            .await;
            desk.present().await;
            let port = desk.viewer.port();

            let active_req = encode_request(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags::default(),
            })
            .unwrap();
            desk.viewer.write(Lane::Control, &active_req).await;
            desk.until("Active mic state", |desk| {
                desk.viewer
                    .mic_states()
                    .last()
                    .is_some_and(|s| s.state == MicHostState::Active)
            })
            .await;
            assert!(mic_active.load(Ordering::Acquire));
            assert!(desk.host.capture.is_running());

            let (close_started, release_close) = backend.hold_next_close();
            let withdrawn_at = std::time::Instant::now();
            approval.withdraw();

            // The Tokio runtime must stay responsive while `VirtualMicHandle::close()` is blocked.
            tokio::time::timeout(Duration::from_millis(500), close_started)
                .await
                .expect("mic worker close started without blocking Tokio")
                .expect("close gate sender alive");
            assert!(
                withdrawn_at.elapsed() < Duration::from_millis(500),
                "revocation must not stall the session thread for WORKER_STOP_WAIT"
            );

            // While `close()` is still blocked, media, notice, and UDP listeners must already be cut off.
            desk.until("revocation cutoff while mic close is held", |desk| {
                !mic_active.load(Ordering::Acquire)
                    && !desk.host.capture.is_running()
                    && is_free(six(), port)
                    && is_free(four(), port)
            })
            .await;
            assert!(!desk.host.running.is_finished());

            let _ = release_close.send(());
            let (ended, access) = desk.ended().await;
            assert!(ended.result.is_err());
            assert_eq!(access, Some(AccessEnd::LanHostingOff));
            assert_eq!(backend.closes.load(Ordering::Acquire), 1);
        });
    }
}

#[cfg(test)]
mod stop_tests {
    use super::{asked_to_end, Stop};

    /// The person at the host ending one session is no stop of the host: its viewer must be
    /// told the host ended the session, not that the host stopped (the viewing notice's
    /// Disconnect once ended a Windows host's session as a stop). A host whose side is gone
    /// stops.
    #[test]
    fn a_session_ended_at_the_host_is_no_stop_of_the_host() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for asked in [Stop::Session, Stop::Host] {
                let (stop, mut receiver) = tokio::sync::watch::channel(Stop::Running);
                let waiting = tokio::spawn(async move { asked_to_end(&mut receiver).await });
                tokio::task::yield_now().await;
                stop.send_replace(asked);
                assert_eq!(waiting.await.unwrap(), asked);
            }
            let (stop, mut receiver) = tokio::sync::watch::channel(Stop::Running);
            drop(stop);
            assert_eq!(asked_to_end(&mut receiver).await, Stop::Host);
        });
    }
}
