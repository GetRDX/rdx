//! What a session's own thread shares with the threads that call the facade, the threads of
//! its Direct endpoint and the presenter's.
//!
//! Lock order, for the few places that hold two: the frame path's sink lock, then its
//! reports lock, then (in a `development` build) the frame ledger's. The input lock is held
//! with the lock of the events that wait for the shell, in that order and only to put an
//! event in line, and so are the quality lock and the lock of the asks, the latter only to
//! note a request for access. The input lock is also held with the displays lock, in that
//! order, to read whether a switch is under way. The application window's lock is held while
//! its size is given to the session's control lane, which takes no lock of the core; every
//! other lock here is held alone. No
//! lock is held while an event is given to the shell, and none while its log sink is
//! called. The sound's two locks (`crate::audio::Sound`) are each held alone, and the
//! device's render takes none.
//!
//! The cursor, clipboard, input, path, quality, notice, sound, display and application window
//! events are given through one line ([`Told`]), in the order they were made, by whichever thread is at hand.

use crate::app_window::AppWindowCell;
use crate::audio::Sound;
use crate::clipboard::{Note, Own};
use crate::clock;
use crate::connect::RefusedKey;
use crate::diagnostics::{self, History};
use crate::displays::DisplayCell;
use crate::facade::{
    AppWindow, AppWindowError, AudioState, ClipboardDirection, ClipboardEvent, ClipboardStatus,
    ClipboardSyncMode, CursorEvent, CursorMode, DisplayError, DisplayList, DisplaySwitch,
    EndedReason, FailReason, HostPlatform, InputState, LogCategory, MicEvents, MicUiState,
    NoticeAction, NoticeScope, PathClass, PathInfo, QualityAvailability, QualityError,
    QualityFilter, QualityMode, QualityNotice, QualitySettings, QualityStatus, SessionEvents,
    SessionState, SessionStats, TailscalePath, Unanswered,
};
use crate::frame_sink::{
    FramePath, RDX_FRAME_FILTER_AUTO, RDX_FRAME_FILTER_BILINEAR, RDX_FRAME_FILTER_SHARP,
};
use crate::input::InputLane;
use crate::log::Log;
use crate::mic::{self, Mic};
use crate::quality::notice::NoticeInputs;
use crate::quality::status::{Facts, QualityCell, Received};
use crate::quality::store::{Saved, Start};
use crate::told;
use crate::viewport::ViewportSender;
use rdx_direct_media::viewer::ViewerEndpoint;
use rdx_input::app_window::Size;
use rdx_input::quality::State;
use rdx_input::viewer::Platform;
use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct StateCell {
    state: SessionState,
    /// What the person is told of `state`.
    told: Option<String>,
    /// The reason of a join that failed and is tried again. It is the session's only while
    /// `state` is `Connecting`.
    retrying: Option<FailReason>,
    /// What the joins that failed since the host last admitted the session found at its end,
    /// where the network failed them: slow once any was ([`Shared::note_unanswered`]).
    unanswered: Option<Unanswered>,
    /// What a join refused by a saved host key named, kept with the failure it led to
    /// ([`Shared::fail_by_key`]).
    refused_key: Option<RefusedKey>,
    /// `state` was set by `close` on a caller's thread, and the session's own thread has
    /// yet to give it to the shell.
    is_unreported: bool,
    /// Every state the session was in, for the diagnostics.
    history: History,
    /// The session's end is in `state` and its `state` record is not yet in the journal:
    /// set with the end, cleared once `observe_state` has returned. `finish_observation`
    /// waits on this, not on `is_unreported`, which `report_closed` clears before it writes.
    #[cfg(feature = "development")]
    is_end_unobserved: bool,
}

/// The input lane, and the endpoint it sends on between the lane's readiness and the end
/// of its attempt.
struct Input {
    lane: InputLane,
    endpoint: Option<Arc<ViewerEndpoint>>,
    /// Whether the host answered with `input`. None until it answered.
    has_input: Option<bool>,
    /// The state the shell was last told.
    told: Option<InputState>,
}

#[derive(Default)]
struct Numbers {
    stats: SessionStats,
    selected_path: Option<PathClass>,
    tailscale_path: Option<TailscalePath>,
    host_key: Option<Vec<u8>>,
    /// What admission settled. None until the host answered.
    admitted: Option<Admitted>,
    /// The clipboard event the shell was given last.
    clipboard: Option<ClipboardEvent>,
}

/// What admission settled for the session, as the facade says it.
#[derive(Clone)]
pub(crate) struct Admitted {
    /// The feature names the host answered, in its order.
    pub features: Vec<String>,
    pub host_platform: Option<HostPlatform>,
    /// The host is the computer the viewer runs on: Tailscale names one node at both ends.
    pub is_this_device: bool,
    /// The host answered with `input`.
    pub has_input: bool,
}

/// One of the events that reach the shell through the line.
pub(crate) enum Told {
    Cursor(CursorEvent),
    Clipboard(ClipboardEvent),
    Input(InputState),
    Path(PathInfo),
    Quality(QualityStatus),
    Notice(Option<QualityNotice>),
    Audio(AudioState),
    Mic(MicUiState, Vec<Arc<dyn MicEvents>>),
    Displays(DisplayList),
    DisplaySwitched(DisplaySwitch),
    AppWindow(AppWindow),
}

/// The events that wait for the shell, oldest first.
#[derive(Default)]
struct Line {
    waiting: VecDeque<Told>,
    /// A thread is giving one to the shell: it gives what arrives meanwhile as well.
    is_giving: bool,
    /// The clipboard action the shell was told the start of and not yet the end, with its
    /// operation.
    open_action: Option<(ClipboardDirection, u64)>,
    /// A request for clipboard access was taken from the shell and is not yet answered.
    is_access_asked: bool,
}

/// What a facade call leaves for the session's thread to do.
pub(crate) enum Ask {
    /// An action, with the clipboard of its own where it was asked for with one.
    Clipboard(ClipboardDirection, Option<Own>),
    /// What the focus of an application's window asks for: the shell is told nothing of it,
    /// also where it comes to nothing.
    ClipboardAutomatic(ClipboardDirection),
    ClipboardCancel,
    /// Cancel the action of this number, and no other.
    ClipboardCancelFor(NonZeroU64),
    ClipboardAccess,
    /// A chord or a loss of focus, classified under the input lock.
    Keys(crate::clipboard::KeysNote),
    /// The person changed the clipboard sync mode for this session.
    ClipboardSync(ClipboardSyncMode),
    /// A still of this target, for this call (`ViewerSession::still_for`).
    Still(crate::facade::StillTarget, crate::still::StillCall),
    /// Cancel the still of this number, and no other.
    StillCancel(NonZeroU64),
}

/// How many asks may wait for the session's thread: a shell cannot make the line grow.
const ASKS: usize = 16;

#[derive(Default)]
struct Asks {
    waiting: VecDeque<Ask>,
    /// The session's thread takes no more: what is asked now is refused at once.
    is_refusing: bool,
}

pub(crate) struct Shared {
    events: Arc<dyn SessionEvents>,
    pub(crate) log: Log,
    state: Mutex<StateCell>,
    is_closing: AtomicBool,
    /// Set by the shell when the OS reports a network path change (e.g. Wi-Fi <-> cellular).
    network_changed: AtomicBool,
    /// Wakes the session's thread: the session was closed, network changed, input has an
    /// earlier deadline, or the view has another size.
    pub(crate) wake: Notify,
    input: Mutex<Input>,
    viewport: Mutex<ViewportSender>,
    pub(crate) frames: Arc<FramePath>,
    numbers: Mutex<Numbers>,
    line: Mutex<Line>,
    asks: Mutex<Asks>,
    /// Who draws the cursor, as the shell last chose: 0 this computer, 1 the host. The
    /// host until the shell chooses: a shell that shows no shape still has a cursor then.
    cursor_mode: AtomicU8,
    /// The quality controls: what is asked for, the host's newest state and the notice.
    quality: Mutex<QualityCell>,
    /// The session's sound: what the shell chose and said, the receive thread's queue and
    /// the device's render.
    pub(crate) sound: Sound,
    /// The session's reverse microphone: lock-free capture port, user preferences, and stats.
    pub(crate) mic: Mic,
    /// The host's displays: its newest list, the choice that waits to go out and the
    /// sentence a switch left.
    displays: Mutex<DisplayCell>,
    /// The application's window: the host's newest state of it and the size asked for.
    app_window: Mutex<AppWindowCell>,
    /// What a `development` build observes of itself: its journal, ledger and faults.
    #[cfg(feature = "development")]
    pub(crate) dev: crate::observe::Dev,
}

fn is_over(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Failed { .. } | SessionState::Ended { .. }
    )
}

impl Shared {
    pub(crate) fn new(
        events: Arc<dyn SessionEvents>,
        log: Log,
        #[cfg(feature = "development")] dev: crate::observe::Dev,
    ) -> Self {
        #[cfg(feature = "development")]
        let frames = Arc::new(FramePath::with_ledger(dev.ledger.clone()));
        #[cfg(not(feature = "development"))]
        let frames = Arc::new(FramePath::default());
        Self {
            events,
            log,
            state: Mutex::new(StateCell {
                state: SessionState::Connecting,
                told: None,
                retrying: None,
                unanswered: None,
                refused_key: None,
                is_unreported: false,
                history: History::new(clock::now()),
                #[cfg(feature = "development")]
                is_end_unobserved: false,
            }),
            is_closing: AtomicBool::new(false),
            network_changed: AtomicBool::new(false),
            wake: Notify::new(),
            input: Mutex::new(Input {
                lane: InputLane::new(),
                endpoint: None,
                has_input: None,
                told: None,
            }),
            viewport: Mutex::new(ViewportSender::default()),
            frames,
            numbers: Mutex::new(Numbers::default()),
            line: Mutex::default(),
            asks: Mutex::default(),
            cursor_mode: AtomicU8::new(1),
            quality: Mutex::new(QualityCell::new(QualitySettings::default(), false)),
            sound: Sound::new(),
            mic: Mic::new(),
            displays: Mutex::default(),
            app_window: Mutex::default(),
            #[cfg(feature = "development")]
            dev,
        }
    }

    pub(crate) fn state(&self) -> SessionState {
        locked(&self.state).state
    }

    /// The session's state, and what its join named where a saved host key refused it: read
    /// under one lock, so that what is named is that failure's.
    pub(crate) fn refused_by_key(&self) -> (SessionState, Option<RefusedKey>) {
        let cell = locked(&self.state);
        (cell.state, cell.refused_key.clone())
    }

    /// Notes what a join refused by a saved host key named, for the failure that follows at
    /// once on the session's thread. A session that is over keeps what it ended with.
    pub(crate) fn fail_by_key(&self, refused: Option<RefusedKey>) {
        let mut cell = locked(&self.state);
        if !is_over(cell.state) {
            cell.refused_key = refused;
        }
    }

    /// What the person is told of the state, else, while the session presents, what a
    /// switch of the host's display left to say.
    pub(crate) fn told(&self) -> Option<String> {
        let (state, told) = {
            let cell = locked(&self.state);
            (cell.state, cell.told.clone())
        };
        let is_presenting = state == SessionState::Presenting;
        told.or_else(|| {
            locked(&self.displays)
                .told
                .clone()
                .filter(|_| is_presenting)
        })
    }

    /// The session's thread moves the session to `state` and tells the shell. A session
    /// that is over stays as it ended: nothing follows a failure or an end. The same state
    /// with something else to say is told again, as a lost connection is after an attempt
    /// ended for the same reason.
    pub(crate) fn set_state(&self, state: SessionState, told: Option<String>) {
        {
            let mut cell = locked(&self.state);
            if is_over(cell.state) || (cell.state == state && cell.told == told) {
                return;
            }
            cell.state = state;
            cell.told = told;
            cell.history.note(clock::now(), describe(state));
            #[cfg(feature = "development")]
            {
                cell.is_end_unobserved = is_over(state);
            }
        }
        self.log
            .notice(LogCategory::Session, format!("state {}", describe(state)));
        #[cfg(feature = "development")]
        {
            self.observe_state(state);
            if is_over(state) {
                locked(&self.state).is_end_unobserved = false;
            }
        }
        self.events.on_state(state);
    }

    /// What the join that failed found at the host's end, while the session is retrying
    /// [`FailReason::Unreachable`] or failed with it, read under the one lock with the state.
    pub(crate) fn unanswered(&self) -> Option<Unanswered> {
        let cell = locked(&self.state);
        let is_unreachable = match cell.state {
            SessionState::Connecting => cell.retrying == Some(FailReason::Unreachable),
            SessionState::Failed { reason } => reason == FailReason::Unreachable,
            _ => false,
        };
        cell.unanswered.filter(|_| is_unreachable)
    }

    /// Notes what a join that failed found at the host's end, for the retrying or the failure
    /// that follows at once on the session's thread. A host found slow stays so until it
    /// admits the session: a loaded host closes a later connection unanswered once it holds as
    /// many as it takes, while it still checks earlier ones. A session that is over keeps what
    /// it ended with.
    pub(crate) fn note_unanswered(&self, found: Option<Unanswered>) {
        let mut cell = locked(&self.state);
        if !is_over(cell.state) && cell.unanswered != Some(Unanswered::Slow) {
            cell.unanswered = found;
        }
    }

    /// The host admitted the session: what the joins before found is let go of.
    pub(crate) fn clear_unanswered(&self) {
        let mut cell = locked(&self.state);
        if !is_over(cell.state) {
            cell.unanswered = None;
        }
    }

    pub(crate) fn retrying(&self) -> Option<FailReason> {
        let cell = locked(&self.state);
        cell.retrying
            .filter(|_| cell.state == SessionState::Connecting)
    }

    /// The session's thread says that its join failed with `reason` and is tried again, or
    /// with None that it no longer is: the host admitted it. The session stays `Connecting`,
    /// and the shell is given that state again for each change of the reason, so it can say
    /// what the session now says of it. Nothing changes for a session that is over.
    pub(crate) fn set_retrying(&self, reason: Option<FailReason>) {
        {
            let mut cell = locked(&self.state);
            if cell.state != SessionState::Connecting || cell.retrying == reason {
                return;
            }
            cell.retrying = reason;
            cell.told = reason.and_then(told::retrying);
            let said = match reason {
                Some(reason) => format!("connecting, the join failed {reason:?}"),
                None => "connecting, the host answered".to_owned(),
            };
            cell.history.note(clock::now(), said);
        }
        let state = SessionState::Connecting;
        let line = match reason {
            Some(reason) => format!("state connecting, the join failed {reason:?}"),
            None => "state connecting, the host answered".to_owned(),
        };
        self.log.notice(LogCategory::Session, line);
        #[cfg(feature = "development")]
        self.dev.record(
            "state",
            serde_json::json!({
                "state": "connecting",
                "reason": reason.map(|reason| format!("{reason:?}")),
            }),
        );
        self.events.on_state(state);
    }

    /// `ViewerSession::close`, on any thread: the session is closed from this call on, and
    /// its own thread ends what runs and tells the shell.
    pub(crate) fn close(&self) {
        {
            let mut cell = locked(&self.state);
            if !is_over(cell.state) {
                cell.state = SessionState::Ended {
                    reason: EndedReason::Closed,
                };
                cell.told = None;
                cell.is_unreported = true;
                let closed = describe(cell.state);
                cell.history.note(clock::now(), closed);
                #[cfg(feature = "development")]
                {
                    cell.is_end_unobserved = true;
                }
            }
        }
        self.is_closing.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// A call of the facade panicked: the session fails, as it does when its own thread
    /// panics, and that thread ends what runs and tells the shell.
    pub(crate) fn failed_internally(&self) {
        let reason = FailReason::Internal;
        {
            let mut cell = locked(&self.state);
            if !is_over(cell.state) {
                cell.state = SessionState::Failed { reason };
                cell.told = told::failed(reason, false);
                cell.is_unreported = true;
                let failed = describe(cell.state);
                cell.history.note(clock::now(), failed);
                #[cfg(feature = "development")]
                {
                    cell.is_end_unobserved = true;
                }
            }
        }
        self.is_closing.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.is_closing.load(Ordering::Acquire)
    }

    /// Notes that the OS reported a network path transition and wakes the session thread
    /// immediately so it refreshes interfaces, metered limits, or pending rejoin timers.
    pub(crate) fn note_network_changed(&self) {
        self.network_changed.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub(crate) fn take_network_changed(&self) -> bool {
        self.network_changed.swap(false, Ordering::AcqRel)
    }

    /// The session's thread gives the shell the state `close` set, once.
    pub(crate) fn report_closed(&self) {
        let state = {
            let mut cell = locked(&self.state);
            if !std::mem::take(&mut cell.is_unreported) {
                return;
            }
            cell.state
        };
        self.log
            .notice(LogCategory::Session, format!("state {}", describe(state)));
        #[cfg(feature = "development")]
        {
            self.observe_state(state);
            locked(&self.state).is_end_unobserved = false;
        }
        self.events.on_state(state);
    }

    // ---- what the shell is told ---------------------------------------------------------

    /// Gives the shell `told`, after everything that was put in line before it.
    pub(crate) fn tell(&self, told: Told) {
        {
            let mut line = locked(&self.line);
            // What of the clipboard the shell still waits for an end of, should the
            // session's thread not live to say it.
            match told {
                Told::Clipboard(ClipboardEvent::Started {
                    direction,
                    operation,
                }) => line.open_action = Some((direction, operation)),
                Told::Clipboard(ClipboardEvent::Ended { .. }) => line.open_action = None,
                Told::Clipboard(ClipboardEvent::Access { .. }) => line.is_access_asked = false,
                _ => {}
            }
            line.waiting.push_back(told);
        }
        self.give();
    }

    /// The session's thread panicked, and what it held of the clipboard went with it. The
    /// shell is told what the session's end would have told it: of an action under way
    /// that nothing is known, since nobody can say now how far it got, and of a request
    /// for access that it failed. Then everything else that waits in line is given.
    pub(crate) fn settle_unwound(&self) {
        let (open_action, is_access_asked) = {
            let line = locked(&self.line);
            (line.open_action, line.is_access_asked)
        };
        if let Some((direction, operation)) = open_action {
            let status = ClipboardStatus::Unknown;
            self.tell(Told::Clipboard(ClipboardEvent::Ended {
                direction,
                status,
                bytes: 0,
                operation,
            }));
        }
        if is_access_asked {
            let status = ClipboardStatus::Failed;
            self.tell(Told::Clipboard(ClipboardEvent::Access { status }));
        }
        // A notice shown is withdrawn, as the session's end would have withdrawn it.
        self.quality_over();
    }

    /// Gives the shell what waits in line, oldest first, unless another thread is at it:
    /// that thread then gives what this one put in line as well. One event is given at a
    /// time and no lock is held meanwhile, so the shell may call the session from inside
    /// its callback; what that call puts in line is given once the callback returned.
    fn give(&self) {
        /// Lets the next thread give, also when the shell's callback panicked.
        struct Giving<'a>(&'a Mutex<Line>);
        impl Drop for Giving<'_> {
            fn drop(&mut self) {
                locked(self.0).is_giving = false;
            }
        }
        loop {
            let next = {
                let mut line = locked(&self.line);
                if line.is_giving {
                    return;
                }
                let Some(next) = line.waiting.pop_front() else {
                    return;
                };
                line.is_giving = true;
                next
            };
            let _giving = Giving(&self.line);
            match next {
                Told::Cursor(event) => self.events.on_cursor(event),
                Told::Clipboard(event) => {
                    locked(&self.numbers).clipboard = Some(event);
                    let line = format!("clipboard {event:?}").to_lowercase();
                    self.log.notice(LogCategory::Session, line);
                    self.events.on_clipboard(event);
                }
                Told::Input(state) => {
                    let line = format!("input {state:?}").to_lowercase();
                    self.log.notice(LogCategory::Input, line);
                    self.events.on_input(state);
                }
                Told::Path(path) => self.events.on_path(path),
                Told::Quality(status) => self.events.on_quality(status),
                Told::Notice(notice) => {
                    let line = match notice {
                        Some(notice) => format!(
                            "quality notice {}",
                            crate::facade::condition_word(notice.reason)
                        ),
                        None => "quality notice withdrawn".to_owned(),
                    };
                    self.log.notice(LogCategory::Session, line);
                    self.events.on_notice(notice);
                }
                Told::Audio(state) => {
                    let line = format!("audio {}", crate::audio::word(state));
                    self.log.notice(LogCategory::Audio, line);
                    self.events.on_audio(state);
                }
                Told::Mic(state, watchers) => {
                    let line = format!("mic {}", mic::word(state));
                    self.log.notice(LogCategory::Audio, line);
                    crate::facade::give_mic(&*self.events, state);
                    mic::notify_watchers(&watchers, state);
                }
                Told::Displays(list) => crate::facade::give_displays(&*self.events, list),
                Told::DisplaySwitched(switch) => {
                    crate::facade::give_display_switch(&*self.events, switch);
                }
                Told::AppWindow(window) => crate::facade::give_app_window(&*self.events, window),
            }
        }
    }

    // ---- what admission settled ---------------------------------------------------------

    /// The host answered: what it settled is the session's from here on, and the shell is
    /// told whether the session has input.
    pub(crate) fn admitted(&self, admitted: Admitted) {
        let names = admitted.features.join(" ");
        let host = admitted.host_platform.map(|platform| match platform {
            HostPlatform::Macos => Platform::Macos,
            HostPlatform::Windows => Platform::Windows,
            HostPlatform::Linux => Platform::Linux,
        });
        let has_input = admitted.has_input;
        locked(&self.numbers).admitted = Some(admitted);
        self.log
            .notice(LogCategory::Session, format!("admitted, features: {names}"));
        self.with_input(|input| {
            input.lane.set_host(host);
            input.has_input = Some(has_input);
        });
    }

    pub(crate) fn features(&self) -> Vec<String> {
        let numbers = locked(&self.numbers);
        let admitted = numbers.admitted.as_ref();
        admitted.map_or_else(Vec::new, |admitted| admitted.features.clone())
    }

    pub(crate) fn host_platform(&self) -> Option<HostPlatform> {
        let numbers = locked(&self.numbers);
        numbers.admitted.as_ref()?.host_platform
    }

    pub(crate) fn is_this_device(&self) -> bool {
        let numbers = locked(&self.numbers);
        let admitted = numbers.admitted.as_ref();
        admitted.is_some_and(|admitted| admitted.is_this_device)
    }

    pub(crate) fn cursor_mode(&self) -> CursorMode {
        match self.cursor_mode.load(Ordering::Acquire) {
            0 => CursorMode::Local,
            _ => CursorMode::Remote,
        }
    }

    /// The shell chose who draws the cursor: the session's thread tells the host.
    pub(crate) fn set_cursor_mode(&self, mode: CursorMode) {
        let code = match mode {
            CursorMode::Local => 0,
            CursorMode::Remote => 1,
        };
        if self.cursor_mode.swap(code, Ordering::AcqRel) != code {
            self.wake.notify_one();
        }
    }

    // ---- what a facade call asks of the session's thread --------------------------------

    /// Leaves `ask` for the session's thread. One that the thread will not take, because
    /// the session is over or too many wait, is refused here and now.
    pub(crate) fn ask(&self, ask: Ask) {
        let refused = {
            let mut asks = locked(&self.asks);
            if asks.is_refusing {
                Some((ask, true))
            } else if asks.waiting.len() >= ASKS {
                Some((ask, false))
            } else {
                // Noted before the session's thread can take the ask, and so answer it.
                if matches!(ask, Ask::ClipboardAccess) {
                    locked(&self.line).is_access_asked = true;
                }
                asks.waiting.push_back(ask);
                None
            }
        };
        match refused {
            Some((ask, is_over)) => self.refuse_as(ask, is_over),
            None => self.wake.notify_one(),
        }
    }

    /// What the session's thread is asked to do, oldest first.
    pub(crate) fn asked(&self) -> Vec<Ask> {
        locked(&self.asks).waiting.drain(..).collect()
    }

    /// The session's thread takes no more asks: what waits is refused, and so is every
    /// later one.
    pub(crate) fn refuse_asks(&self) {
        let waiting: Vec<Ask> = {
            let mut asks = locked(&self.asks);
            asks.is_refusing = true;
            asks.waiting.drain(..).collect()
        };
        for ask in waiting {
            self.refuse(ask);
        }
    }

    /// Says of an ask that it came to nothing, in the words of the event it would have had.
    pub(crate) fn refuse(&self, ask: Ask) {
        self.refuse_as(ask, true);
    }

    /// [`Self::refuse`], for a session that is over (`is_over`) or for too many asks: a still
    /// hears that the session ended, or that it is busy.
    fn refuse_as(&self, ask: Ask, is_over: bool) {
        let status = ClipboardStatus::Failed;
        let event = match ask {
            Ask::Still(_, call) => {
                let error = if is_over {
                    crate::facade::StillError::SessionEnded
                } else {
                    crate::facade::StillError::Busy
                };
                return call.give(Err(error));
            }
            Ask::Clipboard(direction, own) => ClipboardEvent::Ended {
                direction,
                status,
                bytes: 0,
                operation: crate::clipboard::operation_of(own.as_ref()),
            },
            Ask::ClipboardAccess => ClipboardEvent::Access { status },
            // There was nothing to cancel, and the shell never heard of the automatic one.
            Ask::ClipboardCancel
            | Ask::ClipboardCancelFor(_)
            | Ask::ClipboardAutomatic(_)
            | Ask::Keys(_)
            | Ask::ClipboardSync(_)
            | Ask::StillCancel(_) => return,
        };
        self.tell(Told::Clipboard(event));
    }

    /// Writes down what an automatic clipboard action came to, as a log line and as the
    /// clipboard line of the diagnostics. The shell is not told: the person did not ask for
    /// it, and has no notice to see for it. Direction, size and result, never the text.
    pub(crate) fn note_automatic_clipboard(&self, note: Note) {
        let Note {
            direction,
            status,
            bytes,
            is_unchanged,
            is_local_unsent,
        } = note;
        let line = if is_local_unsent {
            format!("clipboard automatic {direction:?} kept, this computer's text was not sent")
        } else if is_unchanged {
            format!("clipboard automatic {direction:?} unchanged")
        } else {
            let event = ClipboardEvent::Ended {
                direction,
                status,
                bytes,
                operation: 0,
            };
            locked(&self.numbers).clipboard = Some(event);
            format!("clipboard automatic {event:?}")
        };
        self.log.notice(LogCategory::Session, line.to_lowercase());
    }

    // ---- diagnostics --------------------------------------------------------------------

    /// What Copy Diagnostics copies.
    pub(crate) fn diagnostics(&self) -> String {
        let input = locked(&self.input).told;
        let (stats, admitted, clipboard) = {
            let numbers = locked(&self.numbers);
            (numbers.stats, numbers.admitted.clone(), numbers.clipboard)
        };
        let cell = locked(&self.state);
        diagnostics::render(&diagnostics::Snapshot {
            history: &cell.history,
            stats,
            features: admitted.as_ref().map(|admitted| &admitted.features[..]),
            host_platform: admitted
                .as_ref()
                .and_then(|admitted| admitted.host_platform),
            input,
            clipboard,
        })
    }

    // ---- input --------------------------------------------------------------------------

    /// Runs `call` on the input lane and its endpoint, and puts the input state in line for
    /// the shell when the call changed it. The state is given once the lock is let go of.
    fn with_input<T>(&self, call: impl FnOnce(&mut Input) -> T) -> T {
        let made = self.input_in_line(call);
        self.give();
        made
    }

    /// [`Self::with_input`] without the giving: the input state waits in line.
    fn input_in_line<T>(&self, call: impl FnOnce(&mut Input) -> T) -> T {
        let mut input = locked(&self.input);
        let made = call(&mut input);
        let state = input.has_input.map(|has_input| match has_input {
            true => input.lane.state(),
            false => InputState::ViewOnly,
        });
        if let Some(state) = state.filter(|state| input.told != Some(*state)) {
            input.told = Some(state);
            locked(&self.line).waiting.push_back(Told::Input(state));
        }
        made
    }

    /// Runs one call on the input lane and sends what it made on the endpoint whose lane
    /// is ready. Without one, nothing was made: the lane holds no lease.
    pub(crate) fn input(&self, call: impl FnOnce(&mut InputLane, Duration, &mut dyn FnMut(&[u8]))) {
        #[cfg(feature = "development")]
        let dev = &self.dev;
        let (is_earlier, notes) = self.with_input(|input| {
            let Input { lane, endpoint, .. } = input;
            let before = lane.next_deadline();
            if let Some(endpoint) = endpoint.as_deref() {
                lane.set_pressure(endpoint.input_lane_pressure());
            }
            let mut sent_any = false;
            call(lane, clock::now(), &mut |packet: &[u8]| {
                if let Some(endpoint) = endpoint.as_deref() {
                    sent_any = true;
                    // The input stage's t0: the packet is handed to the endpoint.
                    #[cfg(feature = "development")]
                    let handed_at = clock::now_us();
                    // A refusal is the lane's: it then fails its attempt, which ends the lease.
                    let sent = endpoint.send_input(packet);
                    #[cfg(feature = "development")]
                    if sent.is_ok() {
                        dev.input_sent(handed_at);
                    }
                    #[cfg(not(feature = "development"))]
                    let _ = sent;
                }
            });
            if sent_any && lane.has_pending_wheel() {
                if let Some(endpoint) = endpoint.as_deref() {
                    lane.set_pressure(endpoint.input_lane_pressure());
                }
            }
            let earlier = match (before, lane.next_deadline()) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(before), Some(after)) => after < before,
            };
            (earlier, lane.take_keys_notes())
        });
        for note in notes {
            self.ask(Ask::Keys(note));
        }
        if is_earlier {
            self.wake.notify_one();
        }
    }

    /// [`Self::input`] for the probe's press: when its first packet was handed to the
    /// endpoint (t0), None where it sent none. The stamp is cleared and read in the same
    /// hold of the input lock that sends, because every send stamps from inside it: a
    /// heartbeat of the session's thread then cannot give a press that sent nothing a t0.
    #[cfg(feature = "development")]
    pub(crate) fn input_stamped(
        &self,
        call: impl FnOnce(&mut InputLane, Duration, &mut dyn FnMut(&[u8])),
    ) -> Option<i64> {
        let mut stamp = None;
        self.input(|lane, now, send| {
            self.dev.reset_input_stamp();
            call(lane, now, send);
            stamp = self.dev.input_stamp();
        });
        stamp
    }

    /// A setting of the lane that sends nothing: the swap.
    pub(crate) fn input_setting<T>(&self, call: impl FnOnce(&mut InputLane) -> T) -> T {
        self.with_input(|input| call(&mut input.lane))
    }

    /// The input lease held now, read under the input lock: it sends nothing and tells the
    /// shell nothing.
    pub(crate) fn input_lease(&self) -> Option<crate::facade::InputLease> {
        locked(&self.input).lane.lease()
    }

    pub(crate) fn input_deadline(&self) -> Option<Duration> {
        let mut input = locked(&self.input);
        if input.lane.has_pending_wheel() {
            if let Some(endpoint) = input.endpoint.as_deref() {
                let pressure = endpoint.input_lane_pressure();
                input.lane.set_pressure(pressure);
            }
        }
        input.lane.next_deadline()
    }

    /// The lane of `endpoint`'s attempt is ready: grants may be given from here on.
    pub(crate) fn input_ready(&self, endpoint: Arc<ViewerEndpoint>) {
        let before = self.with_input(|input| input.endpoint.replace(endpoint));
        // Never under the lock: see `input_ended`.
        drop(before);
    }

    pub(crate) fn is_input_ready(&self) -> bool {
        locked(&self.input).endpoint.is_some()
    }

    /// The attempt ended: its lease is gone, and the lane lets go of its endpoint. The
    /// reference is handed back and never let go of under the lock: dropping an endpoint
    /// joins its receive thread, and nothing of the core may be held while that waits.
    pub(crate) fn input_ended(&self) -> Option<Arc<ViewerEndpoint>> {
        self.with_input(|input| {
            input.lane.revoked();
            input.endpoint.take()
        })
    }

    /// [`Self::input_ended`] for a session whose thread panicked: no code of the shell's
    /// runs under it, so the endpoint always comes back to its caller. What the shell is
    /// to be told of its input waits for [`Self::settle_unwound`].
    pub(crate) fn input_cut(&self) -> Option<Arc<ViewerEndpoint>> {
        self.input_in_line(|input| {
            input.lane.revoked();
            input.endpoint.take()
        })
    }

    // ---- viewport -----------------------------------------------------------------------

    pub(crate) fn viewport(&self) -> MutexGuard<'_, ViewportSender> {
        locked(&self.viewport)
    }

    // ---- numbers ------------------------------------------------------------------------

    pub(crate) fn stats(&self) -> SessionStats {
        locked(&self.numbers).stats
    }

    pub(crate) fn selected_path(&self) -> Option<PathClass> {
        locked(&self.numbers).selected_path
    }

    pub(crate) fn tailscale_path(&self) -> Option<TailscalePath> {
        locked(&self.numbers).tailscale_path
    }

    pub(crate) fn host_key(&self) -> Option<Vec<u8>> {
        locked(&self.numbers).host_key.clone()
    }

    pub(crate) fn set_host_key(&self, key: Option<Vec<u8>>) {
        locked(&self.numbers).host_key = key;
    }

    pub(crate) fn set_selected_path(&self, path: Option<PathClass>) {
        locked(&self.numbers).selected_path = path;
    }

    pub(crate) fn set_tailscale_path(&self, path: Option<TailscalePath>) {
        locked(&self.numbers).tailscale_path = path;
    }

    /// The session's thread sampled its numbers. With `is_reported` they also go to the
    /// shell.
    pub(crate) fn set_stats(&self, stats: SessionStats, is_reported: bool) {
        locked(&self.numbers).stats = stats;
        if is_reported {
            #[cfg(feature = "development")]
            {
                self.dev
                    .record("stats", crate::observe::stats_record(&stats));
                // The sound's numbers are a record of their own: both fit 512 bytes apart.
                if stats.audio_packets_received.is_some() {
                    let record = crate::journal::audio_stats_record(&stats);
                    self.dev.record("audio_stats", record);
                }
            }
            self.events.on_stats(stats);
        }
    }

    // ---- the application's window -------------------------------------------------------

    /// Runs `call` on the application window's cell.
    pub(crate) fn with_app_window<T>(&self, call: impl FnOnce(&mut AppWindowCell) -> T) -> T {
        call(&mut locked(&self.app_window))
    }

    /// `ViewerSession::app_window`.
    pub(crate) fn app_window(&self) -> Option<AppWindow> {
        locked(&self.app_window).window.clone()
    }

    /// `ViewerSession::is_app_stream`.
    pub(crate) fn is_app_stream(&self) -> bool {
        locked(&self.app_window).app.is_some()
    }

    /// `ViewerSession::app_stream_id`.
    pub(crate) fn app_stream_id(&self) -> Option<String> {
        locked(&self.app_window).app.clone()
    }

    /// `ViewerSession::app_window_icon`.
    pub(crate) fn app_window_icon(&self) -> Option<Vec<u8>> {
        locked(&self.app_window).icon.clone()
    }

    /// `ViewerSession::request_app_window_size`: the size is the session thread's to send.
    pub(crate) fn request_app_window_size(
        &self,
        width_pt: u16,
        height_pt: u16,
    ) -> Result<(), AppWindowError> {
        let size = Size {
            width_pt,
            height_pt,
        };
        locked(&self.app_window).ask(size, clock::now())?;
        self.wake.notify_one();
        Ok(())
    }

    // ---- displays -----------------------------------------------------------------------

    /// Runs `call` on the displays' cell.
    pub(crate) fn with_displays<T>(&self, call: impl FnOnce(&mut DisplayCell) -> T) -> T {
        call(&mut locked(&self.displays))
    }

    /// `ViewerSession::displays`.
    pub(crate) fn display_list(&self) -> DisplayList {
        locked(&self.displays).list()
    }

    /// `ViewerSession::select_display`: the choice is the session thread's to send, and from
    /// here no input goes out until the switch is over.
    pub(crate) fn select_display(&self, id: u8) -> Result<(), DisplayError> {
        let is_presenting = self.state() == SessionState::Presenting;
        let now = clock::now();
        let is_made = locked(&self.displays).select(id, is_presenting, now)?;
        if is_made {
            self.pause_input_while_switching();
            self.mic.force_off(None);
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Holds the input lane while a switch is under way, and lets it go after: what the
    /// person held is released, and nothing is sent meanwhile. The switch is read under the
    /// input lock, so whichever thread changed it last leaves the lane as it now stands.
    pub(crate) fn pause_input_while_switching(&self) {
        self.input(|lane, now, send| {
            let is_switching = locked(&self.displays).is_switching;
            lane.pause(is_switching, now, send);
        });
    }

    // ---- quality ------------------------------------------------------------------------

    /// What the session asks for until the saved settings are read: the shell's flags, else
    /// the defaults. Called once, before the session's thread starts.
    pub(crate) fn quality_options(&self, flags: Option<QualitySettings>, forgets: bool) {
        let requested = flags.unwrap_or_default();
        *locked(&self.quality) = QualityCell::new(requested, forgets);
        self.frames.set_filter(filter_code(requested.filter));
    }

    /// Runs `call` on the quality cell, and gives the shell what it put in line. A status
    /// that changed in more than its age goes in line after what `call` put there.
    fn with_quality<T>(&self, call: impl FnOnce(&mut QualityCell, &mut Vec<Told>) -> T) -> T {
        let made = {
            let mut cell = locked(&self.quality);
            let mut told = Vec::new();
            let made = call(&mut cell, &mut told);
            if let Some(status) = cell.changed_status(clock::now()) {
                told.push(Told::Quality(status));
            }
            if !told.is_empty() {
                locked(&self.line).waiting.extend(told);
            }
            made
        };
        self.give();
        made
    }

    /// `ViewerSession::set_quality`.
    pub(crate) fn set_quality(&self, settings: QualitySettings) -> Result<(), QualityError> {
        if !crate::facade::is_in_range(&settings) {
            return Err(QualityError::Invalid);
        }
        if is_over(self.state()) {
            return Err(QualityError::Unavailable);
        }
        self.with_quality(|cell, told| {
            if cell.is_over {
                return Err(QualityError::Unavailable);
            }
            let before = cell.requested;
            cell.choose(settings);
            cell.is_chosen = true;
            if !cell.forgets && (settings != before || !cell.saves_settings) {
                cell.saves_settings = true;
                cell.wants_save = true;
            }
            // The notice offered this switch: it is taken down, and its reason is not
            // silenced, so harm that goes on under auto may raise it again in its time.
            let is_to_auto =
                before.mode == QualityMode::Manual && settings.mode == QualityMode::Auto;
            let offered = cell.shown.map(|notice| notice.action);
            if is_to_auto && offered == Some(NoticeAction::SwitchToAuto) {
                cell.machine.withdraw();
                cell.shown = None;
                told.push(Told::Notice(None));
            }
            Ok(())
        })?;
        self.frames.set_filter(filter_code(settings.filter));
        self.wake.notify_one();
        Ok(())
    }

    pub(crate) fn quality_status(&self) -> QualityStatus {
        locked(&self.quality).status(clock::now())
    }

    /// `ViewerSession::quality_panel`: the notice follows at once.
    pub(crate) fn quality_panel(&self, open: bool) {
        self.with_quality(|cell, told| {
            cell.is_panel_open = open;
            retick(cell, told);
        });
    }

    /// `ViewerSession::toolbar_shown`: the notice follows at once.
    pub(crate) fn toolbar_shown(&self, shown: bool) {
        self.with_quality(|cell, told| {
            cell.is_toolbar_shown = shown;
            retick(cell, told);
        });
    }

    /// `ViewerSession::dismiss_notice`. The notice machine silences what it showed; a
    /// dismissal for the host is also saved for it, even with nothing shown any more.
    pub(crate) fn dismiss_notice(&self, scope: NoticeScope) {
        let is_saved = self.with_quality(|cell, told| {
            cell.machine.dismiss(scope);
            if cell.shown.take().is_some() {
                told.push(Told::Notice(None));
            }
            let is_saved = scope == NoticeScope::Host && !cell.are_host_notices_off;
            if scope == NoticeScope::Host {
                cell.are_host_notices_off = true;
                cell.wants_save = true;
            }
            is_saved
        });
        if is_saved {
            self.wake.notify_one();
        }
    }

    /// The host answered, with `quality` or without it. On a signaling rejoin, clears
    /// session-scoped state from the lost connection (`is_resolved`, `has_sent`, `received`)
    /// so no uncapped request fires before saved settings finish loading and no stale
    /// `QUALITY_STATE` from the earlier session leaks into the new one.
    pub(crate) fn quality_admitted(&self, has_quality: bool) {
        self.with_quality(|cell, _| {
            cell.availability = match has_quality {
                true => QualityAvailability::Available,
                false => QualityAvailability::HostUnsupported,
            };
            cell.is_resolved = false;
            cell.has_sent = false;
            cell.received = None;
        });
    }

    /// The starting settings are settled. A choice the shell made meanwhile stands.
    pub(crate) fn quality_resolved(&self, start: Start) {
        let filter = self.with_quality(|cell, _| {
            cell.is_resolved = true;
            cell.fallback = start.fallback;
            cell.are_host_notices_off |= start.are_notices_off;
            if cell.is_chosen {
                return None;
            }
            cell.choose(start.settings);
            cell.saves_settings = start.saves_settings;
            cell.wants_save |= start.saves_settings;
            Some(start.settings.filter)
        });
        if let Some(filter) = filter {
            self.frames.set_filter(filter_code(filter));
        }
    }

    /// The settings to send and their serial: only toward a host that answered with
    /// `quality`, once they are settled, and while the session is not over.
    pub(crate) fn quality_wanted(&self) -> Option<(QualitySettings, u16)> {
        let cell = locked(&self.quality);
        let is_sendable = cell.is_resolved
            && !cell.is_over
            && cell.availability == QualityAvailability::Available;
        is_sendable.then_some((cell.requested, cell.serial))
    }

    /// A request went out.
    pub(crate) fn quality_sent(&self) {
        self.with_quality(|cell, _| cell.has_sent = true);
    }

    /// The session refused to carry a request: the host does not take them after all.
    pub(crate) fn quality_refused(&self) {
        self.with_quality(|cell, _| {
            cell.availability = QualityAvailability::HostUnsupported;
        });
    }

    /// A QUALITY_STATE arrived at `now`. True when it differs from the one before in
    /// anything but the age of the last change, which grows in every resend.
    pub(crate) fn quality_state(&self, state: State, now: Duration) -> bool {
        self.with_quality(|cell, _| {
            let ageless = |state: State| State {
                last_change_age_ms: 0,
                ..state
            };
            let before = cell.received.map(|received| ageless(received.state));
            let is_new = before != Some(ageless(state));
            cell.received = Some(Received { state, at: now });
            is_new
        })
    }

    /// The session's thread ticks the notice, with the view's size where the host takes it.
    pub(crate) fn quality_tick(&self, facts: Facts, view: Option<(u16, u16)>) {
        self.with_quality(|cell, told| {
            cell.view = view;
            let inputs = cell.notice_inputs(&facts);
            tick(cell, inputs, told);
        });
    }

    /// What is to be saved for the host, once: None while nothing is.
    pub(crate) fn quality_take_save(&self) -> Option<Saved> {
        let mut cell = locked(&self.quality);
        if !std::mem::take(&mut cell.wants_save) {
            return None;
        }
        Some(Saved {
            settings: cell.saves_settings.then_some(cell.requested),
            are_notices_off: cell.are_host_notices_off,
            fallback: cell.fallback,
        })
    }

    /// The session's numbers gain what the host's newest state says.
    pub(crate) fn quality_fill(&self, stats: &mut SessionStats) {
        locked(&self.quality).fill(stats, clock::now());
    }

    /// The session is over: nothing more is sent or saved, and a notice shown is withdrawn.
    pub(crate) fn quality_over(&self) {
        self.with_quality(|cell, told| {
            cell.is_over = true;
            if cell.shown.take().is_some() {
                told.push(Told::Notice(None));
            }
        });
    }
}

/// The notice machine's tick with `inputs`; a change of what is shown goes in line.
fn tick(cell: &mut QualityCell, inputs: NoticeInputs, told: &mut Vec<Told>) {
    cell.inputs = inputs;
    if let Some(shown) = cell.machine.tick(&inputs) {
        if cell.shown != shown {
            cell.shown = shown;
            told.push(Told::Notice(shown));
        }
    }
}

/// A tick between the session thread's own, for a change of the panel or the pill: the
/// inputs of the last tick, at the time now.
fn retick(cell: &mut QualityCell, told: &mut Vec<Told>) {
    let inputs = NoticeInputs {
        now_us: clock::now_us(),
        is_panel_open: cell.is_panel_open,
        is_toolbar_shown: cell.is_toolbar_shown,
        ..cell.inputs
    };
    tick(cell, inputs, told);
}

fn filter_code(filter: QualityFilter) -> u32 {
    match filter {
        QualityFilter::Auto => RDX_FRAME_FILTER_AUTO,
        QualityFilter::Bilinear => RDX_FRAME_FILTER_BILINEAR,
        QualityFilter::Sharp => RDX_FRAME_FILTER_SHARP,
    }
}

#[cfg(feature = "development")]
impl Shared {
    /// The session journal's `state` record; a session that is over closes its journal.
    fn observe_state(&self, state: SessionState) {
        let (word, reason) = match state {
            SessionState::Connecting => ("connecting", None),
            SessionState::Presenting => ("presenting", None),
            SessionState::Recovering { reason } => ("recovering", Some(reason.name().to_owned())),
            SessionState::Failed { reason } => ("failed", Some(format!("{reason:?}"))),
            SessionState::Ended { reason } => ("ended", Some(format!("{reason:?}"))),
        };
        self.dev.record(
            "state",
            serde_json::json!({"state": word, "reason": reason}),
        );
        if is_over(state) {
            self.dev.close_journal();
        }
    }

    /// Closes the session journal once the session's thread has written its last record, no
    /// later than `until`. The thread writes the `state` record of the end when it reports
    /// the end, so a journal closed before that would be missing it.
    pub(crate) fn finish_observation(&self, until: std::time::Instant) {
        while locked(&self.state).is_end_unobserved && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.dev.finish_journal(until);
    }

    /// Arms `fault`, and sets it on the attempt that runs where it is one of the endpoint's
    /// own kinds.
    pub(crate) fn inject_fault(&self, fault: crate::fault::Fault) {
        self.dev.faults.inject(fault, std::time::Instant::now());
        if fault.is_endpoint() {
            let faults = &self.dev.faults;
            self.frames
                .on_running(|endpoint| faults.set_kind_on(endpoint, fault.kind));
        }
        self.wake.notify_one();
    }
}

/// A state as a log line holds it: reason names, nothing else.
fn describe(state: SessionState) -> String {
    match state {
        SessionState::Connecting => "connecting".to_owned(),
        SessionState::Presenting => "presenting".to_owned(),
        SessionState::Recovering { reason } => format!("recovering {}", reason.name()),
        SessionState::Failed { reason } => format!("failed {reason:?}"),
        SessionState::Ended { reason } => format!("ended {reason:?}"),
    }
}

#[cfg(all(test, feature = "development"))]
mod tests;
