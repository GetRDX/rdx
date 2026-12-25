//! From the core's and the presenter's threads to the window's thread.
//!
//! A callback puts what it was told into a queue and posts one message; it never waits for
//! the window's thread and never calls back into the core. The queue's lock is held only to
//! push or to take, never across a call.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rdx_app_chrome::model::MicInputDevice;
use rdx_viewer_core::facade::{
    AppWindow, AudioState, ClipboardEvent, CursorEvent, DisplayList, DisplaySwitch,
    HostKeyForgetting, InputState, LogCategory, LogLevel, LogSink, MicEvents, MicInputError,
    MicUiState, PathInfo, QualityNotice, QualityStatus, SessionEvents, SessionState, SessionStats,
};
use windows::core::HSTRING;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::window::layout::Size;
use crate::window::mic::AecDecision;
use crate::window::sound::OutputWord;

/// Posted to the session window when the queue has something. The kit's own message is
/// `WM_APP + 0x50`.
pub const WM_SHELL_EVENTS: u32 = WM_APP + 0x10;

pub enum Event {
    State(SessionState),
    /// Boxed: the numbers are several times the size of every other event.
    Stats(Box<SessionStats>),
    Path(PathInfo),
    Clipboard(ClipboardEvent),
    Input(InputState),
    Cursor(CursorEvent),
    /// The presenter's `picture_size`.
    PictureSize(Size),
    /// The presenter's `device_lost`.
    DeviceLost,
    /// Where quality stands changed: the window reads the session's own, which is never
    /// older than the report.
    Quality,
    /// The poor-connection notice the core shows, or the withdrawal of the one it showed.
    Notice(Option<QualityNotice>),
    /// The host's displays changed: the window reads the session's own list.
    Displays,
    /// A switch of the displays ended, or the host refused the one asked for.
    DisplaySwitched(DisplaySwitch),
    /// The settings writer saved a change, or could not.
    SettingsSaved {
        is_saved: bool,
    },
    /// Clearing the host's saved key, which ran off this thread, came to this.
    KeyForgetting(HostKeyForgetting),
    /// The host's state of the one application's window changed: the window reads the
    /// session's own, which is never older than the report.
    AppWindow,
    /// Where the session's sound stands changed: the window reads the session's own.
    Audio,
    /// The sound output's thread says where its device stands, for the core.
    SoundOutput(OutputWord),
    /// Where viewer-to-host microphone forwarding stands, as the core reported.
    MicState(MicUiState),
    /// The microphone capture thread (tagged by capture generation ID) probed Windows 11 OS/APO
    /// AEC vs software fallback.
    MicAec(u64, AecDecision),
    /// Local microphone capture failed (permission denied or no input device) for this generation.
    MicError(u64, MicInputError),
    /// Active microphone capture device was lost or changed for this generation; turn off cleanly
    /// without auto-resume.
    MicInterrupted(u64),
    /// Updated active Windows audio capture endpoints for the Microphone popover.
    MicDevices(Vec<MicInputDevice>),
    /// The window's headed agent attached, was paused or resumed, or let go: the window
    /// reads where it stands from the app.
    #[cfg(feature = "agent-mcp")]
    AgentChanged,
}

/// What other threads told the window, in order.
#[derive(Default)]
pub struct Inbox {
    queue: Mutex<VecDeque<Event>>,
    /// A message is on its way and nothing took the queue since.
    is_posted: AtomicBool,
    /// The window to wake, or 0 before there is one and once it is gone.
    window: AtomicIsize,
}

impl Inbox {
    pub fn open(&self, hwnd: HWND) {
        self.window.store(hwnd.0 as isize, Ordering::SeqCst);
    }

    /// The window is gone: what is told from now on is dropped.
    pub fn shut(&self) {
        self.window.store(0, Ordering::SeqCst);
    }

    pub fn push(&self, event: Event) {
        let window = self.window.load(Ordering::SeqCst);
        if window == 0 {
            return;
        }
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(event);
        if self.is_posted.swap(true, Ordering::SeqCst) {
            return;
        }
        // SAFETY: posting returns at once, and a window that is gone refuses.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(window as *mut _)),
                WM_SHELL_EVENTS,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if posted.is_err() {
            self.is_posted.store(false, Ordering::SeqCst);
        }
    }

    /// Everything told so far. Window thread.
    pub fn take(&self) -> Vec<Event> {
        self.is_posted.store(false, Ordering::SeqCst);
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

/// The session's events, handed to the window's thread.
pub struct Reports(pub Arc<Inbox>);

impl SessionEvents for Reports {
    fn on_state(&self, state: SessionState) {
        self.0.push(Event::State(state));
    }

    fn on_stats(&self, stats: SessionStats) {
        self.0.push(Event::Stats(Box::new(stats)));
    }

    fn on_cursor(&self, event: CursorEvent) {
        self.0.push(Event::Cursor(event));
    }

    fn on_clipboard(&self, event: ClipboardEvent) {
        self.0.push(Event::Clipboard(event));
    }

    fn on_input(&self, state: InputState) {
        self.0.push(Event::Input(state));
    }

    fn on_path(&self, path: PathInfo) {
        self.0.push(Event::Path(path));
    }

    fn on_quality(&self, _status: QualityStatus) {
        self.0.push(Event::Quality);
    }

    fn on_notice(&self, notice: Option<QualityNotice>) {
        self.0.push(Event::Notice(notice));
    }

    fn on_audio(&self, _state: AudioState) {
        self.0.push(Event::Audio);
    }

    fn on_displays(&self, _list: DisplayList) {
        self.0.push(Event::Displays);
    }

    fn on_display_switched(&self, switch: DisplaySwitch) {
        self.0.push(Event::DisplaySwitched(switch));
    }

    fn on_app_window(&self, _window: AppWindow) {
        self.0.push(Event::AppWindow);
    }
}

/// The session's microphone state reports, handed to the window's thread.
pub struct MicReports(pub Arc<Inbox>);

impl MicEvents for MicReports {
    fn on_mic_state(&self, state: MicUiState) {
        self.0.push(Event::MicState(state));
    }
}

/// The core's log lines of the two levels that are always logged, to the debugger's output.
pub struct DebugLog;

impl LogSink for DebugLog {
    fn log(&self, level: LogLevel, category: LogCategory, message: String) {
        if !matches!(level, LogLevel::Error | LogLevel::Notice) {
            return;
        }
        debug_line(category.name(), &message);
    }
}

/// One line of the log, as the core's are written: to the debugger's output.
pub fn debug_line(category: &str, message: &str) {
    let line = HSTRING::from(format!("rdx {category}: {message}\n"));
    // SAFETY: a terminated string that lives for the call.
    unsafe { OutputDebugStringW(&line) };
}

#[cfg(test)]
mod tests {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };

    use rdx_viewer_core::facade::{NoticeAction, QualityCondition};

    use super::*;
    use crate::chrome::model::status;

    /// A window that only receives messages, which the queue wakes.
    fn message_window() -> HWND {
        // SAFETY: a message-only window of a system class, made and destroyed by the test
        // on its own thread.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("a message-only window")
    }

    /// What the core says of quality reaches the window's thread, and in the order it was
    /// said: a notice that was withdrawn must not outlive the one that replaced it.
    #[test]
    fn the_cores_quality_reports_and_notices_reach_the_windows_thread_in_order() {
        let hwnd = message_window();
        let inbox = Arc::new(Inbox::default());
        inbox.open(hwnd);
        let reports = Reports(Arc::clone(&inbox));
        let shown = QualityNotice {
            reason: QualityCondition::Lossy,
            action: NoticeAction::OpenQualitySettings,
        };
        reports.on_notice(Some(shown));
        reports.on_quality(status(
            rdx_viewer_core::facade::QualityAvailability::Available,
            rdx_viewer_core::facade::QualitySettings::default(),
        ));
        reports.on_notice(None);
        let events = inbox.take();
        inbox.shut();
        // SAFETY: destroys the window made above.
        let _ = unsafe { DestroyWindow(hwnd) };
        match events.as_slice() {
            [Event::Notice(Some(first)), Event::Quality, Event::Notice(None)] => {
                assert_eq!(*first, shown);
            }
            other => panic!("{} events, not the three told", other.len()),
        }
    }
}
