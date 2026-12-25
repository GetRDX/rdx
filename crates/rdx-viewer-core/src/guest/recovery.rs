use super::{
    diagnostics::Collector, ledger::Ledger, mic::GuestMic, mic::Lane as MicLane, picture::Painter,
    sound::GuestSound, sound::Lane, Routes, Shared, Video,
};
use crate::facade::{
    give_guest_p2p, AudioOutputState, AudioState, GuestEnd, GuestError, GuestEvents,
    GuestP2pStatus, GuestPicture, GuestRoute, GuestSoundEvents, GuestState, GuestStats, MicEvents,
    MicInputError, MicMode, MicUiState, QualityError, QualitySettings, QualityStatus,
};
use rdx_guest::{GuestUrl, GuestViewport, Pointer};
use rdx_words::guest as words;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio::time::{sleep_until, Instant};

const HEALTHY_FOR: Duration = Duration::from_secs(60);
const RETRY_AFTER: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];
/// How long a recovery goes on dialling a link that does not let it in, once the session has
/// been let in. A seat whose connection vanished without a close stays taken on the splice
/// until the host retires its session, at least five seconds after the last progress and
/// longer on a slow path, and dials again; two quick tries would give up before that. A
/// session never let in has the two tries only: a close without the relay's refusal code
/// may still come from a billing ask that failed, and each try costs one. A link billing
/// refused is closed with that code and ends at once.
const RECOVER_WITHIN: Duration = Duration::from_secs(30);

struct Attempt {
    shared: Shared,
    video: Arc<Video>,
    sound: Arc<GuestSound>,
    mic: Arc<GuestMic>,
}

enum Phase {
    Active(Arc<Attempt>),
    Reconnecting,
    Suspended,
    Ended,
}

enum Wake {
    Left,
    Suspended,
    Retry,
}

struct State {
    phase: Phase,
    requested: QualitySettings,
    muted: bool,
    metered: bool,
    output: AudioOutputState,
    speaker: Option<Arc<dyn GuestSoundEvents>>,
    mic_watchers: Vec<Arc<dyn MicEvents>>,
    mic_mode: MicMode,
    mic_hardware_aec: bool,
    mic_software_aec: bool,
    mic_noise_suppression: bool,
    mic_turned_off_reconnect: bool,
    down: bool,
    waits_for_release: bool,
    direct_p2p: bool,
    viewport: Option<GuestViewport>,
}

struct Session {
    state: Mutex<State>,
    diag: Arc<Collector>,
    generation: AtomicU64,
    has_left: AtomicBool,
    is_suspended: AtomicBool,
    suspend_epoch: AtomicU64,
    network_epoch: AtomicU64,
    leave: Notify,
    control: Notify,
}

impl Session {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }
}

pub(crate) struct Running(Arc<Session>);

impl Running {
    pub(crate) fn quality(&self) -> QualityStatus {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.shared.quality.status(),
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => {
                QualityStatus::unknown(state.requested)
            }
        }
    }

    pub(crate) fn set_quality(&self, settings: QualitySettings) -> Result<(), QualityError> {
        if !settings.shared().valid() {
            return Err(QualityError::Invalid);
        }
        let mut state = self.0.state();
        match &state.phase {
            Phase::Ended => return Err(QualityError::Unavailable),
            Phase::Active(attempt) => {
                attempt.shared.quality.set(settings)?;
                attempt.video.set_filter(settings.filter);
            }
            Phase::Reconnecting | Phase::Suspended => {}
        }
        state.requested = settings;
        Ok(())
    }

    pub(crate) fn presenter_port(&self) -> u64 {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => {
                crate::frame_sink::retain_guest(&attempt.video) as usize as u64
            }
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => 0,
        }
    }

    pub(crate) fn audio_port(&self) -> u64 {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.sound.port(),
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => 0,
        }
    }

    pub(crate) fn watch_mic(&self, events: Arc<dyn MicEvents>) {
        let mut state = self.0.state();
        if matches!(state.phase, Phase::Ended) {
            return;
        }
        state.mic_watchers.push(Arc::clone(&events));
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.watch(Arc::new(MicWatcher {
                session: Arc::downgrade(&self.0),
                generation: self.0.generation.load(Ordering::Acquire),
                events,
            }));
        }
    }

    pub(crate) fn set_mic_enabled(&self, enabled: bool) {
        let mut state = self.0.state();
        if enabled {
            if !matches!(state.phase, Phase::Active(_)) {
                return;
            }
            state.mic_turned_off_reconnect = false;
        }
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.set_enabled(enabled);
        }
    }

    pub(crate) fn set_mic_mode(&self, mode: MicMode) {
        let mut state = self.0.state();
        state.mic_mode = mode;
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.set_mode(mode);
        }
    }

    pub(crate) fn set_mic_aec_active(&self, active: bool) {
        let mut state = self.0.state();
        state.mic_hardware_aec = active;
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.set_hardware_aec(active);
        }
    }

    pub(crate) fn set_mic_software_aec(&self, enabled: bool) {
        let mut state = self.0.state();
        state.mic_software_aec = enabled;
        if let Phase::Active(attempt) = &state.phase {
            let tap = attempt.sound.set_software_aec_ref(enabled);
            attempt.mic.set_software_aec(enabled, tap);
        }
    }

    pub(crate) fn set_mic_noise_suppression(&self, enabled: bool) {
        let mut state = self.0.state();
        state.mic_noise_suppression = enabled;
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.set_noise_suppression(enabled);
        }
    }

    pub(crate) fn is_mic_noise_suppression_enabled(&self) -> bool {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.mic.is_noise_suppression_enabled(),
            _ => state.mic_noise_suppression,
        }
    }

    pub(crate) fn mic_interrupted(&self) {
        let state = self.0.state();
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.interrupted();
        }
    }

    pub(crate) fn set_mic_input_error(&self, error: MicInputError) {
        let state = self.0.state();
        if let Phase::Active(attempt) = &state.phase {
            attempt.mic.set_input_error(error);
        }
    }

    pub(crate) fn mic_state(&self) -> MicUiState {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.mic.state(),
            Phase::Reconnecting | Phase::Suspended if state.mic_turned_off_reconnect => {
                MicUiState::TurnedOffReconnect
            }
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => MicUiState::Unavailable,
        }
    }

    pub(crate) fn mic_mode(&self) -> MicMode {
        self.0.state().mic_mode
    }

    pub(crate) fn mic_level(&self) -> f32 {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.mic.level(),
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => 0.0,
        }
    }

    pub(crate) fn mic_port_handle(&self) -> u64 {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.mic.port(),
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => 0,
        }
    }

    pub(crate) fn listen(&self, events: Arc<dyn GuestSoundEvents>) {
        let mut state = self.0.state();
        if state.speaker.is_some() || matches!(state.phase, Phase::Ended) {
            return;
        }
        state.speaker = Some(Arc::clone(&events));
        if let Phase::Active(attempt) = &state.phase {
            attempt.sound.listen(Arc::new(Speaker {
                session: Arc::downgrade(&self.0),
                generation: self.0.generation.load(Ordering::Acquire),
                events,
            }));
        }
    }

    pub(crate) fn set_muted(&self, muted: bool) {
        let mut state = self.0.state();
        state.muted = muted;
        if let Phase::Active(attempt) = &state.phase {
            attempt.sound.set_muted(muted);
        }
    }

    pub(crate) fn audio_output(&self, output: AudioOutputState) {
        let mut state = self.0.state();
        state.output = output;
        if let Phase::Active(attempt) = &state.phase {
            attempt.sound.audio_output(output);
        }
    }

    pub(crate) fn pointer(&self, x: u16, y: u16, down: bool) {
        let mut state = self.0.state();
        state.down = down;
        if state.waits_for_release {
            state.waits_for_release = down;
            return;
        }
        if let Phase::Active(attempt) = &state.phase {
            if attempt.shared.is_granted.load(Ordering::Acquire) {
                attempt.shared.outbox().push(Pointer { x, y, down });
                attempt.shared.pointed.notify_one();
                return;
            }
        }
        state.waits_for_release |= down;
    }

    pub(crate) fn set_direct_p2p(&self, allow: bool) {
        let mut state = self.0.state();
        state.direct_p2p = allow;
        if let Phase::Active(attempt) = &state.phase {
            attempt.shared.p2p.set_local_allow(allow);
        }
    }

    pub(crate) fn set_viewport(&self, viewport: GuestViewport) {
        let mut state = self.0.state();
        state.viewport = Some(viewport);
        if let Phase::Active(attempt) = &state.phase {
            attempt.shared.quality.set_viewport(viewport);
        }
    }

    pub(crate) fn stats(&self) -> GuestStats {
        self.0.diag.stats()
    }

    pub(crate) fn diagnostics(&self) -> String {
        self.0.diag.format_export()
    }

    pub(crate) fn network_changed(&self) {
        if self.0.has_left.load(Ordering::Acquire) {
            return;
        }
        self.0.network_epoch.fetch_add(1, Ordering::AcqRel);
        let state = self.0.state();
        if let Phase::Active(attempt) = &state.phase {
            attempt.shared.p2p.notify_network_changed();
        }
        drop(state);
        self.0.control.notify_one();
    }

    pub(crate) fn set_metered(&self, metered: bool) {
        let mut state = self.0.state();
        state.metered = metered;
        if let Phase::Active(attempt) = &state.phase {
            attempt.sound.set_metered(metered);
            attempt.mic.set_metered(metered);
        }
    }

    pub(crate) fn route(&self) -> GuestRoute {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.shared.p2p.route(),
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => GuestRoute::Relayed,
        }
    }

    pub(crate) fn p2p_status(&self) -> GuestP2pStatus {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.shared.p2p.status(),
            Phase::Reconnecting | Phase::Suspended if state.direct_p2p => {
                GuestP2pStatus::WaitingForHost
            }
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => GuestP2pStatus::Off,
        }
    }

    pub(crate) fn host_supports_direct_p2p(&self) -> bool {
        let state = self.0.state();
        match &state.phase {
            Phase::Active(attempt) => attempt.shared.p2p.host_supported(),
            Phase::Reconnecting | Phase::Suspended | Phase::Ended => false,
        }
    }

    pub(crate) fn suspend(&self) {
        if self.0.has_left.load(Ordering::Acquire) {
            return;
        }
        let state = self.0.state();
        if matches!(state.phase, Phase::Ended) {
            return;
        }
        self.0.suspend_epoch.fetch_add(1, Ordering::AcqRel);
        self.0.is_suspended.store(true, Ordering::Release);
        if let Phase::Active(attempt) = &state.phase {
            attempt.shared.has_left.store(true, Ordering::Release);
            attempt.shared.leave.notify_one();
        }
        drop(state);
        self.0.control.notify_one();
    }

    pub(crate) fn resume(&self) {
        if self.0.has_left.load(Ordering::Acquire) {
            return;
        }
        if self.0.is_suspended.swap(false, Ordering::AcqRel) {
            self.0.control.notify_one();
        }
    }

    pub(crate) fn disconnect(&self) {
        if self.0.has_left.swap(true, Ordering::AcqRel) {
            return;
        }
        self.0.is_suspended.store(false, Ordering::Release);
        let state = self.0.state();
        if let Phase::Active(attempt) = &state.phase {
            attempt.shared.has_left.store(true, Ordering::Release);
            attempt.shared.leave.notify_one();
        }
        drop(state);
        self.0.leave.notify_one();
    }
}

struct Events {
    session: Weak<Session>,
    generation: u64,
    events: Arc<dyn GuestEvents>,
    first: watch::Sender<Option<Instant>>,
}

impl Events {
    fn is_current(&self) -> bool {
        self.session
            .upgrade()
            .is_some_and(|session| session.is_current(self.generation))
    }

    fn shown(&self) {
        self.first.send_if_modified(|first| {
            if first.is_some() {
                false
            } else {
                *first = Some(Instant::now());
                true
            }
        });
    }
}

impl GuestEvents for Events {
    fn on_guest_state(&self, state: GuestState) {
        if self.is_current() {
            if state == GuestState::Showing {
                self.shown();
            }
            self.events.on_guest_state(state);
        }
    }

    fn on_guest_picture(&self, picture: GuestPicture) {
        if self.is_current() {
            self.shown();
            self.events.on_guest_picture(picture);
        }
    }

    fn on_guest_quality(&self, status: QualityStatus) {
        if self.is_current() {
            self.events.on_guest_quality(status);
        }
    }

    #[cfg(not(feature = "bindings"))]
    fn on_guest_p2p(&self, route: GuestRoute, status: GuestP2pStatus, host_supported: bool) {
        if self.is_current() {
            self.events.on_guest_p2p(route, status, host_supported);
        }
    }
}

struct Speaker {
    session: Weak<Session>,
    generation: u64,
    events: Arc<dyn GuestSoundEvents>,
}

impl GuestSoundEvents for Speaker {
    fn on_guest_sound(&self, state: AudioState) {
        if self
            .session
            .upgrade()
            .is_some_and(|session| session.is_current(self.generation))
        {
            self.events.on_guest_sound(state);
        }
    }
}

struct MicWatcher {
    session: Weak<Session>,
    generation: u64,
    events: Arc<dyn MicEvents>,
}

impl MicEvents for MicWatcher {
    fn on_mic_state(&self, state: MicUiState) {
        if self
            .session
            .upgrade()
            .is_some_and(|session| session.is_current(self.generation))
        {
            self.events.on_mic_state(state);
        }
    }
}

struct Prepared {
    attempt: Arc<Attempt>,
    painter: Painter,
    ledger: Arc<Ledger>,
    done: watch::Receiver<u32>,
    events: Arc<dyn GuestEvents>,
    first: watch::Receiver<Option<Instant>>,
}

impl Prepared {
    fn new(session: &Arc<Session>, events: Arc<dyn GuestEvents>) -> Result<Self, GuestError> {
        let generation = session.generation.load(Ordering::Acquire);
        let (first, first_received) = watch::channel(None);
        let events: Arc<dyn GuestEvents> = Arc::new(Events {
            session: Arc::downgrade(session),
            generation,
            events,
            first,
        });
        let (ledger, done) = Ledger::new();
        let painter = Painter::start(Arc::clone(&events), Arc::clone(&ledger))
            .map_err(|_| GuestError::Unavailable)?;
        let video = Video::new(Arc::clone(&ledger), painter.showing());
        let attempt = Arc::new(Attempt {
            shared: Shared::default(),
            video,
            sound: GuestSound::new(),
            mic: GuestMic::new(),
        });
        let mut state = session.state();
        attempt
            .shared
            .quality
            .set(state.requested)
            .map_err(|_| GuestError::Internal)?;
        attempt.video.set_filter(state.requested.filter);
        if let Some(viewport) = state.viewport {
            attempt.shared.quality.set_viewport(viewport);
        }
        attempt.sound.set_muted(state.muted);
        attempt.sound.set_metered(state.metered);
        attempt.sound.audio_output(state.output);
        // Viewer mic ALWAYS defaults OFF on every connect/reconnect; carry only mode, AEC prefs,
        // metered flag, and watchers.
        attempt.mic.set_mode(state.mic_mode);
        attempt.mic.set_hardware_aec(state.mic_hardware_aec);
        attempt.mic.set_metered(state.metered);
        attempt
            .mic
            .set_noise_suppression(state.mic_noise_suppression);
        if state.mic_software_aec {
            let tap = attempt.sound.set_software_aec_ref(true);
            attempt.mic.set_software_aec(true, tap);
        }
        if state.mic_turned_off_reconnect {
            attempt.mic.mark_turned_off_reconnect();
        }
        for watcher in &state.mic_watchers {
            attempt.mic.watch(Arc::new(MicWatcher {
                session: Arc::downgrade(session),
                generation,
                events: Arc::clone(watcher),
            }));
        }
        attempt.shared.p2p.set_local_allow(state.direct_p2p);
        if let Some(events) = state.speaker.as_ref() {
            attempt.sound.listen(Arc::new(Speaker {
                session: Arc::downgrade(session),
                generation,
                events: Arc::clone(events),
            }));
        }
        if session.has_left.load(Ordering::Acquire) || session.is_suspended.load(Ordering::Acquire)
        {
            attempt.shared.has_left.store(true, Ordering::Release);
            attempt.shared.leave.notify_one();
        }
        state.phase = Phase::Active(Arc::clone(&attempt));
        Ok(Self {
            attempt,
            painter,
            ledger,
            done,
            events,
            first: first_received,
        })
    }

    async fn run(
        &mut self,
        url: &GuestUrl,
        viewport: Option<GuestViewport>,
        diag: Arc<Collector>,
        was_admitted: bool,
    ) -> GuestEnd {
        let routes = Routes {
            painter: &self.painter,
            video: Arc::clone(&self.attempt.video),
            sound: Lane::new(Arc::clone(&self.attempt.sound)),
            mic: MicLane::new(Arc::clone(&self.attempt.mic)),
            ledger: Arc::clone(&self.ledger),
            done: self.done.clone(),
            diag,
        };
        super::run(
            url,
            viewport,
            &self.attempt.shared,
            routes,
            &self.events,
            was_admitted,
        )
        .await
    }
}

struct Episode {
    /// The attempts of this episode that ended.
    attempts: usize,
    backoff: usize,
    since: Instant,
}

impl Episode {
    /// Whether to dial again after an attempt that ended with `end` at `now`. Every ending
    /// spends one of the [`RETRY_AFTER`] tries. Once the session has been let in
    /// (`has_been_admitted`), a dial that was not let in is also tried again while
    /// [`RECOVER_WITHIN`] has not passed, whatever the tries left; before that, the tries are
    /// all it has.
    fn retries(&mut self, end: GuestEnd, now: Instant, has_been_admitted: bool) -> bool {
        self.attempts += 1;
        self.attempts <= RETRY_AFTER.len()
            || (has_been_admitted
                && end == GuestEnd::Unreachable
                && now.saturating_duration_since(self.since) < RECOVER_WITHIN)
    }
}

async fn wait_while_suspended(session: &Session) -> bool {
    loop {
        let leave = session.leave.notified();
        let control = session.control.notified();
        tokio::pin!(leave);
        tokio::pin!(control);
        leave.as_mut().enable();
        control.as_mut().enable();
        if session.has_left.load(Ordering::Acquire) {
            return true;
        }
        if !session.is_suspended.load(Ordering::Acquire) {
            return false;
        }
        tokio::select! {
            biased;
            () = &mut leave => return true,
            () = &mut control => {},
        }
    }
}

pub(crate) fn spawn(
    url: GuestUrl,
    viewport: Option<GuestViewport>,
    events: Arc<dyn GuestEvents>,
) -> Result<Running, GuestError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| GuestError::Unavailable)?;
    let session = Arc::new(Session {
        state: Mutex::new(State {
            phase: Phase::Reconnecting,
            requested: QualitySettings::from_shared(rdx_input::quality::Settings::guest_default()),
            muted: false,
            metered: false,
            output: AudioOutputState::Stopped,
            speaker: None,
            mic_watchers: Vec::new(),
            mic_mode: MicMode::Toggle,
            mic_hardware_aec: false,
            mic_software_aec: false,
            mic_noise_suppression: rdx_devices::settings::DEFAULT_MIC_NOISE_SUPPRESSION,
            mic_turned_off_reconnect: false,
            down: false,
            waits_for_release: false,
            direct_p2p: false,
            viewport,
        }),
        diag: Arc::new(Collector::new()),
        generation: AtomicU64::new(1),
        has_left: AtomicBool::new(false),
        is_suspended: AtomicBool::new(false),
        suspend_epoch: AtomicU64::new(0),
        network_epoch: AtomicU64::new(0),
        leave: Notify::new(),
        control: Notify::new(),
    });
    let first = Prepared::new(&session, Arc::clone(&events))?;
    let running = Running(Arc::clone(&session));
    std::thread::Builder::new()
        .name("rdx-viewer-guest".into())
        .spawn(move || {
            let mut prepared = first;
            let mut episode: Option<Episode> = None;
            let mut has_been_admitted = false;
            let mut seen_suspend_epoch = 0u64;
            let mut seen_network_epoch = 0u64;
            let end = loop {
                super::tell(events.as_ref(), GuestState::Connecting);
                let viewport = session.state().viewport;
                let diag = Arc::clone(&session.diag);
                let attempt = AssertUnwindSafe(|| {
                    runtime.block_on(prepared.run(&url, viewport, diag, has_been_admitted))
                });
                let mut end = catch_unwind(attempt).unwrap_or(GuestEnd::Internal);
                // Closed is the end of an attempt the host let in.
                has_been_admitted |= end == GuestEnd::Closed;
                prepared
                    .attempt
                    .shared
                    .is_granted
                    .store(false, Ordering::Release);
                {
                    let mut state = session.state();
                    state.phase = Phase::Reconnecting;
                    state.waits_for_release |= state.down;
                    state.output = AudioOutputState::Stopped;
                }
                prepared.attempt.shared.quality.end();
                prepared.painter.stop();
                prepared.attempt.sound.end();
                let is_reconnecting = !session.has_left.load(Ordering::Acquire)
                    && matches!(
                        end,
                        GuestEnd::Closed | GuestEnd::Unreachable | GuestEnd::Disconnected
                    );
                let mic_was_on = prepared.attempt.mic.end(is_reconnecting);
                if is_reconnecting && mic_was_on {
                    session.state().mic_turned_off_reconnect = true;
                }
                let first = *prepared.first.borrow();
                if let Some(first) = first {
                    if Instant::now().duration_since(first) >= HEALTHY_FOR {
                        episode = None;
                    } else if let Some(episode) = episode.as_mut() {
                        episode.attempts = 0;
                        episode.since = Instant::now();
                    }
                }
                let suspend_epoch = session.suspend_epoch.load(Ordering::Acquire);
                let was_suspended = session.is_suspended.load(Ordering::Acquire)
                    || suspend_epoch != seen_suspend_epoch
                    || end == GuestEnd::Disconnected;
                if session.has_left.load(Ordering::Acquire) {
                    end = GuestEnd::Disconnected;
                } else if was_suspended
                    && matches!(
                        end,
                        GuestEnd::Disconnected | GuestEnd::Closed | GuestEnd::Unreachable
                    )
                {
                    session.state().phase = Phase::Suspended;
                    session.generation.fetch_add(1, Ordering::AcqRel);
                    let status = Running(Arc::clone(&session)).quality();
                    let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_quality(status)));
                    let p2p_status = Running(Arc::clone(&session)).p2p_status();
                    give_guest_p2p(events.as_ref(), GuestRoute::Relayed, p2p_status, false);
                    super::tell(events.as_ref(), GuestState::Reconnecting);
                    if runtime.block_on(wait_while_suspended(&session)) {
                        break GuestEnd::Disconnected;
                    }
                    seen_suspend_epoch = session.suspend_epoch.load(Ordering::Acquire);
                    episode = None;
                    prepared = match Prepared::new(&session, Arc::clone(&events)) {
                        Ok(prepared) => prepared,
                        Err(_) => break GuestEnd::Internal,
                    };
                    continue;
                }
                if !matches!(end, GuestEnd::Closed | GuestEnd::Unreachable) {
                    break end;
                }
                let episode_ref = episode.get_or_insert(Episode {
                    attempts: 0,
                    backoff: 0,
                    since: Instant::now(),
                });
                if !episode_ref.retries(end, Instant::now(), has_been_admitted) {
                    break end;
                }
                let delay = RETRY_AFTER[episode_ref.backoff.min(RETRY_AFTER.len() - 1)];
                let retry_at = Instant::now() + delay;
                session.generation.fetch_add(1, Ordering::AcqRel);
                let status = Running(Arc::clone(&session)).quality();
                let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_quality(status)));
                let p2p_status = Running(Arc::clone(&session)).p2p_status();
                give_guest_p2p(events.as_ref(), GuestRoute::Relayed, p2p_status, false);
                super::tell(events.as_ref(), GuestState::Reconnecting);
                let mut woke_by_network = false;
                let wake = runtime.block_on(async {
                    loop {
                        let leave = session.leave.notified();
                        let control = session.control.notified();
                        tokio::pin!(leave);
                        tokio::pin!(control);
                        leave.as_mut().enable();
                        control.as_mut().enable();
                        if session.has_left.load(Ordering::Acquire) {
                            return Wake::Left;
                        }
                        if session.is_suspended.load(Ordering::Acquire)
                            || session.suspend_epoch.load(Ordering::Acquire) != seen_suspend_epoch
                        {
                            return Wake::Suspended;
                        }
                        let net_epoch = session.network_epoch.load(Ordering::Acquire);
                        if net_epoch != seen_network_epoch {
                            seen_network_epoch = net_epoch;
                            woke_by_network = true;
                            return Wake::Retry;
                        }
                        tokio::select! {
                            biased;
                            () = &mut leave => return Wake::Left,
                            () = &mut control => {},
                            () = sleep_until(retry_at) => return Wake::Retry,
                        }
                    }
                });
                match wake {
                    Wake::Left => break GuestEnd::Disconnected,
                    Wake::Suspended => {
                        session.state().phase = Phase::Suspended;
                        if runtime.block_on(wait_while_suspended(&session)) {
                            break GuestEnd::Disconnected;
                        }
                        seen_suspend_epoch = session.suspend_epoch.load(Ordering::Acquire);
                        seen_network_epoch = session.network_epoch.load(Ordering::Acquire);
                        episode = None;
                        prepared = match Prepared::new(&session, Arc::clone(&events)) {
                            Ok(prepared) => prepared,
                            Err(_) => break GuestEnd::Internal,
                        };
                        continue;
                    }
                    Wake::Retry => {
                        if woke_by_network {
                            episode_ref.backoff = 0;
                        }
                    }
                }
                if session.has_left.load(Ordering::Acquire) {
                    break GuestEnd::Disconnected;
                }
                if !woke_by_network {
                    episode_ref.backoff = episode_ref.backoff.saturating_add(1);
                }
                prepared = match Prepared::new(&session, Arc::clone(&events)) {
                    Ok(prepared) => prepared,
                    Err(_) => break GuestEnd::Internal,
                };
            };
            let mic_watchers_on_end = {
                let mut state = session.state();
                state.phase = Phase::Ended;
                if std::mem::take(&mut state.mic_turned_off_reconnect) {
                    state.mic_watchers.clone()
                } else {
                    Vec::new()
                }
            };
            session.generation.fetch_add(1, Ordering::AcqRel);
            if !mic_watchers_on_end.is_empty() {
                crate::mic::notify_watchers(&mic_watchers_on_end, MicUiState::Unavailable);
            }
            let quality = Running(Arc::clone(&session)).quality();
            let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_quality(quality)));
            give_guest_p2p(
                events.as_ref(),
                GuestRoute::Relayed,
                GuestP2pStatus::Off,
                false,
            );
            let sentence = match end {
                GuestEnd::Disconnected => words::YOU_DISCONNECTED,
                _ => words::LINK_OPENS_NOTHING,
            }
            .to_owned();
            super::tell(events.as_ref(), GuestState::Ended { end, sentence });
            runtime.shutdown_background();
        })
        .map_err(|_| GuestError::Unavailable)?;
    Ok(running)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Silent;

    impl GuestEvents for Silent {
        fn on_guest_state(&self, _: GuestState) {
            panic!("a cancelled attempt emitted a state");
        }

        fn on_guest_picture(&self, _: GuestPicture) {
            panic!("a cancelled attempt emitted a picture");
        }

        fn on_guest_quality(&self, _: QualityStatus) {}
    }

    fn episode(since: Instant) -> Episode {
        Episode {
            attempts: 0,
            backoff: 0,
            since,
        }
    }

    /// A seat the splice still holds refuses every dial until the host retires its session,
    /// five seconds or more later: recovery goes on dialling for that long, not two tries.
    #[test]
    fn a_dial_that_is_not_let_in_is_tried_again_until_the_recovery_window_ends() {
        let start = Instant::now();
        let mut episode = episode(start);
        assert!(episode.retries(GuestEnd::Closed, start, true));
        for second in 1..30 {
            assert!(
                episode.retries(
                    GuestEnd::Unreachable,
                    start + Duration::from_secs(second),
                    true
                ),
                "refused dial {second} s into the episode"
            );
        }
        assert!(!episode.retries(GuestEnd::Unreachable, start + RECOVER_WITHIN, true));
    }

    /// Sessions that are let in and close again before a picture spend the two tries, however
    /// early they close.
    #[test]
    fn closed_sessions_spend_the_two_tries() {
        let start = Instant::now();
        let mut episode = episode(start);
        assert!(episode.retries(GuestEnd::Closed, start, true));
        assert!(episode.retries(GuestEnd::Closed, start, true));
        assert!(!episode.retries(GuestEnd::Closed, start, true));
    }

    /// A dial that waited out its whole handshake still has the two tries it always had.
    #[test]
    fn slow_refusals_past_the_window_still_get_the_two_tries() {
        let start = Instant::now();
        let mut episode = episode(start);
        assert!(episode.retries(GuestEnd::Closed, start, true));
        assert!(episode.retries(GuestEnd::Unreachable, start + Duration::from_secs(40), true));
        assert!(!episode.retries(GuestEnd::Unreachable, start + Duration::from_secs(70), true));
    }

    #[tokio::test]
    async fn cancellation_before_attempt_publication_never_dials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let link = rdx_guest::GuestLink::mint().unwrap();
        let url = GuestUrl::parse(&format!(
            "http://{}/g/{}#{}",
            listener.local_addr().unwrap(),
            link.id().text(),
            link.fragment().as_str()
        ))
        .unwrap();
        let session = Arc::new(Session {
            state: Mutex::new(State {
                phase: Phase::Reconnecting,
                requested: QualitySettings::from_shared(
                    rdx_input::quality::Settings::guest_default(),
                ),
                muted: false,
                metered: false,
                output: AudioOutputState::Stopped,
                speaker: None,
                mic_watchers: Vec::new(),
                mic_mode: MicMode::Toggle,
                mic_hardware_aec: false,
                mic_software_aec: false,
                mic_noise_suppression: false,
                mic_turned_off_reconnect: false,
                down: false,
                waits_for_release: false,
                direct_p2p: false,
                viewport: None,
            }),
            diag: Arc::new(Collector::new()),
            generation: AtomicU64::new(2),
            has_left: AtomicBool::new(true),
            is_suspended: AtomicBool::new(false),
            suspend_epoch: AtomicU64::new(0),
            network_epoch: AtomicU64::new(0),
            leave: Notify::new(),
            control: Notify::new(),
        });
        let mut prepared = Prepared::new(&session, Arc::new(Silent)).unwrap();
        let end = tokio::select! {
            biased;
            accepted = listener.accept() => panic!("a cancelled attempt dialled: {}", accepted.is_ok()),
            end = prepared.run(&url, None, Arc::clone(&session.diag), true) => end,
        };
        prepared.painter.stop();
        prepared.attempt.sound.end();
        assert_eq!(end, GuestEnd::Disconnected);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }

    struct Recorder {
        tx: std::sync::mpsc::Sender<GuestState>,
    }

    impl GuestEvents for Recorder {
        fn on_guest_state(&self, state: GuestState) {
            let _ = self.tx.send(state);
        }

        fn on_guest_picture(&self, _: GuestPicture) {}
        fn on_guest_quality(&self, _: QualityStatus) {}
    }

    /// Suspending tears down the active attempt and parks without emitting Ended(Disconnected),
    /// resuming dials again cleanly, and disconnecting while suspended ends with Disconnected.
    #[tokio::test]
    async fn suspend_parks_without_ending_and_resume_redials_until_disconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let link = rdx_guest::GuestLink::mint().unwrap();
        let url = GuestUrl::parse(&format!(
            "http://{addr}/g/{}#{}",
            link.id().text(),
            link.fragment().as_str()
        ))
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let running = spawn(url, None, Arc::new(Recorder { tx })).unwrap();

        // First dial reaches the listener; hold the socket open so the attempt stays in flight.
        let (_first_conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("first dial timed out")
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Connecting
        );

        // Suspend parks the session in Reconnecting without ending or dialing again.
        running.suspend();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Reconnecting
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(120), listener.accept())
                .await
                .is_err(),
            "suspended guest session must not dial while suspended"
        );
        assert!(
            rx.try_recv().is_err(),
            "suspend must not emit Ended(Disconnected)"
        );

        // Resume triggers a fresh dial and Connecting state.
        running.resume();
        let (_second_conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("resumed dial timed out")
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Connecting
        );

        // Suspend again, then disconnect while suspended -> must end cleanly with Disconnected.
        running.suspend();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Reconnecting
        );
        running.disconnect();
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            GuestState::Ended {
                end: GuestEnd::Disconnected,
                ..
            } => {}
            other => panic!("expected Ended(Disconnected), got {other:?}"),
        }
    }

    /// A fast suspend() immediately followed by resume() before the worker unwinds the
    /// cancelled attempt must redial cleanly instead of terminating with Ended(Disconnected).
    #[tokio::test]
    async fn fast_suspend_and_resume_redials_without_ending_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let link = rdx_guest::GuestLink::mint().unwrap();
        let url = GuestUrl::parse(&format!(
            "http://{addr}/g/{}#{}",
            link.id().text(),
            link.fragment().as_str()
        ))
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let running = spawn(url, None, Arc::new(Recorder { tx })).unwrap();

        let (_first_conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("first dial timed out")
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Connecting
        );

        // Call suspend() and resume() back-to-back without waiting for the worker thread.
        running.suspend();
        running.resume();

        let (_second_conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("fast suspend+resume must redial instead of ending")
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Reconnecting
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            GuestState::Connecting
        );

        running.disconnect();
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            GuestState::Ended {
                end: GuestEnd::Disconnected,
                ..
            } => {}
            other => panic!("expected Ended(Disconnected), got {other:?}"),
        }
    }
}
