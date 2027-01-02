//! The way from the core's threads, the decode thread and the instance's to GTK's thread.
//!
//! What another thread has for a window goes into the window's mailbox, in order, and one call
//! is posted to the main loop to empty it; the call finds the window by its number in this
//! thread's list, so a window that closed meanwhile is simply not found. Nothing of GTK is
//! touched off its thread.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gtk::glib;
use rdx_viewer_core::facade::{
    display_stat, AppWindow, AudioOutputState, AudioState, ClipboardEvent, CursorEvent,
    DisplayList, HostKeyForgetting, InputState, MicEvents, MicInputError, MicUiState, PathInfo,
    QualityNotice, QualityStatus, SessionEvents, SessionState, SessionStats,
};

use super::stats;
use super::window::SessionWindow;
use crate::audio::{InputSource, LinuxAecDecision};

/// Runs `call` on GTK's thread, later, at the priority of input: never at once, also when
/// asked from that thread, so no caller is re-entered.
pub fn on_main_thread(call: impl FnOnce() + Send + 'static) {
    let mut call = Some(call);
    glib::idle_add_full(glib::Priority::DEFAULT, move || {
        if let Some(call) = call.take() {
            call();
        }
        glib::ControlFlow::Break
    });
}

/// What a window is told from another thread.
pub enum Message {
    State(SessionState),
    Cursor(CursorEvent),
    Input(InputState),
    /// A decoded picture waits to be drawn.
    Picture,
    /// The session's sound changed: the window asks the core where it stands.
    Audio,
    /// Where the window's sound output stands, as its thread found.
    SoundOutput(AudioOutputState),
    /// Where viewer-to-host microphone forwarding stands, as the core reported.
    MicState(MicUiState),
    /// Active Linux AEC decision (`software_aec` enabled by default; bypassed on `echo_cancel`),
    /// tagged by capture generation ID.
    MicAec(u64, LinuxAecDecision),
    /// Local capture failed to open (missing `libpulse.so.0` or no capture source) for this
    /// capture generation.
    MicError(u64, MicInputError),
    /// Active capture stream was lost for this capture generation; turn microphone OFF cleanly
    /// without auto-resume.
    MicInterrupted(u64),
    /// Filtered non-monitor input sources for the Microphone popover.
    MicSources(Vec<InputSource>),
    Stats(Box<SessionStats>),
    Path(PathInfo),
    Clipboard(ClipboardEvent),
    /// Quality changed: the window reads the session's own status, which may be newer.
    Quality,
    Notice(Option<QualityNotice>),
    /// The host's displays changed: the window reads the session's list.
    Displays,
    /// Whether the last change to the viewer's settings was saved.
    SettingsSaved(bool),
    /// What clearing the host's saved key came to.
    KeyForgetting(HostKeyForgetting),
    AppWindow(AppWindow),
    AgentChanged,
}

/// A window's messages, in the order they came.
pub struct Mailbox {
    window: u64,
    queue: Mutex<VecDeque<Message>>,
    is_posted: AtomicBool,
}

impl Mailbox {
    pub fn new() -> Arc<Mailbox> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Mailbox {
            window: NEXT.fetch_add(1, Ordering::Relaxed),
            queue: Mutex::default(),
            is_posted: AtomicBool::new(false),
        })
    }

    /// The window's number in this thread's list.
    pub fn window(&self) -> u64 {
        self.window
    }

    pub fn post(&self, message: Message) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(message);
        if !self.is_posted.swap(true, Ordering::AcqRel) {
            let window = self.window;
            on_main_thread(move || deliver(window));
        }
    }

    /// Everything that came, emptying the mailbox. A message posted while the caller handles
    /// these posts another delivery.
    pub fn take(&self) -> Vec<Message> {
        self.is_posted.store(false, Ordering::Release);
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

thread_local! {
    /// The open windows. The list holds them: a window is let go of when it finishes.
    static WINDOWS: RefCell<BTreeMap<u64, Rc<SessionWindow>>> = const { RefCell::new(BTreeMap::new()) };
}

pub fn register(window: &Rc<SessionWindow>) {
    WINDOWS.with(|windows| {
        windows
            .borrow_mut()
            .insert(window.number(), Rc::clone(window))
    });
}

pub fn forget(number: u64) {
    let forgotten = WINDOWS.with(|windows| windows.borrow_mut().remove(&number));
    drop(forgotten);
}

/// The session windows open on this thread, in the order they opened.
pub fn all() -> Vec<Rc<SessionWindow>> {
    WINDOWS.with(|windows| windows.borrow().values().cloned().collect())
}

fn deliver(number: u64) {
    let window = WINDOWS.with(|windows| windows.borrow().get(&number).cloned());
    if let Some(window) = window {
        window.deliver();
    }
}

/// A session's events as a window takes them: what the window shows goes through its
/// mailbox; `--stats` is printed here, on the core's thread, one line written whole.
pub struct Reports {
    mailbox: Arc<Mailbox>,
    prints_stats: bool,
    displays: Mutex<Option<DisplayList>>,
}

impl Reports {
    pub fn new(mailbox: Arc<Mailbox>, prints_stats: bool) -> Arc<Reports> {
        Arc::new(Reports {
            mailbox,
            prints_stats,
            displays: Mutex::default(),
        })
    }
}

impl SessionEvents for Reports {
    fn on_state(&self, state: SessionState) {
        self.mailbox.post(Message::State(state));
    }

    fn on_stats(&self, stats: SessionStats) {
        self.mailbox.post(Message::Stats(Box::new(stats)));
        if !self.prints_stats {
            return;
        }
        let list = self
            .displays
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let display = list.map_or_else(|| "-".to_owned(), display_stat);
        eprintln!("{}", stats::line(&stats, &display));
    }

    fn on_cursor(&self, event: CursorEvent) {
        self.mailbox.post(Message::Cursor(event));
    }

    fn on_clipboard(&self, event: ClipboardEvent) {
        self.mailbox.post(Message::Clipboard(event));
    }

    fn on_input(&self, state: InputState) {
        self.mailbox.post(Message::Input(state));
    }

    fn on_path(&self, path: PathInfo) {
        self.mailbox.post(Message::Path(path));
    }

    fn on_quality(&self, _status: QualityStatus) {
        self.mailbox.post(Message::Quality);
    }

    fn on_notice(&self, notice: Option<QualityNotice>) {
        self.mailbox.post(Message::Notice(notice));
    }

    fn on_audio(&self, _state: AudioState) {
        self.mailbox.post(Message::Audio);
    }

    fn on_displays(&self, list: DisplayList) {
        *self.displays.lock().unwrap_or_else(PoisonError::into_inner) = Some(list);
        self.mailbox.post(Message::Displays);
    }

    fn on_app_window(&self, window: AppWindow) {
        self.mailbox.post(Message::AppWindow(window));
    }
}

/// The session's microphone state watcher, forwarding updates onto GTK's thread.
pub struct MicReports(pub Arc<Mailbox>);

impl MicEvents for MicReports {
    fn on_mic_state(&self, state: MicUiState) {
        self.0.post(Message::MicState(state));
    }
}
