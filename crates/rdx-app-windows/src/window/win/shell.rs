//! The session window itself: its `HWND`, what it holds and what it does with each message.
//!
//! Everything here runs on the window's thread. The state is in cells, and no borrow of one
//! is held across a call that can send the window a message (`SetWindowPos`,
//! `SetWindowTextW`, `ReleaseCapture`, `DestroyWindow`) or that waits (the presenter's
//! `close`): each rule's answer is taken out first and acted on afterwards.
//!
//! An app has one of these for each session it shows. The windows of a thread are found by
//! their handles ([`SHELLS`]); what an app does when one ends is its [`Hooks`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Once};
use std::time::Instant;

use rdx_app_windows::kit::win::app_icon;
use rdx_input::viewer::{WheelAccumulator, WheelUnit};
use rdx_viewer_core::facade::{
    clipboard_notice, decodable_codec, display_words, pill_label, AgentPill, Button, CardAction,
    ClipboardEvent, CursorEvent, CursorMode, CursorShape, DisplayError, FailReason,
    HostKeyForgetting, InputState, KeyTransition, NoticeScope, PillControl, PlatformServices,
    QualityNotice, QualitySettings, SessionState, StartError, StartOptions, Target, VideoCodec,
    ViewerSession,
};
use rdx_viewer_core::frame_sink::{
    now_us, rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, RdxFrameSink, RdxViewerSession,
};
use windows::core::{w, Error, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, GetMonitorInfoW, MonitorFromWindow, ScreenToClient, ValidateRect,
    MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_F4, VK_LBUTTON, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_RBUTTON,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
    GetForegroundWindow, GetSystemMenu, GetSystemMetrics, GetWindowLongPtrW, GetWindowPlacement,
    KillTimer, LoadCursorW, ModifyMenuW, PostQuitMessage, RegisterClassExW, SetCursor, SetTimer,
    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, WindowFromPoint,
    CW_USEDEFAULT, GWL_STYLE, HCURSOR, HTCLIENT, IDC_ARROW, MF_BYCOMMAND, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, SC_KEYMENU, SIZE_MINIMIZED, SM_CXICON, SM_CXSMICON, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    WA_INACTIVE, WINDOWPLACEMENT, WINDOW_EX_STYLE, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED,
    WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_ENTERSIZEMOVE,
    WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_GETOBJECT, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCHITTEST, WM_PAINT, WM_QUERYENDSESSION,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCHAR,
    WM_SYSCOLORCHANGE, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_THEMECHANGED, WM_TIMER,
    WM_WINDOWPOSCHANGED, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_CAPTION,
    WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
};

#[cfg(feature = "agent-mcp")]
use super::agent::AgentPort;
use super::bridge::{debug_line, Event, Inbox, Reports, WM_SHELL_EVENTS};
use super::composition::Tree;
use super::key_log::{Count, KeyLog};
use super::mic::MicCapture;
use super::presenter::{Presenter, Refused, Stats};
use super::sound::{ActiveRenderEndpoint, SoundOutput};
use crate::chrome::displays::{self, DisplayVoice};
use crate::chrome::keys::{ChordModifiers, DisplayChord, InputFocus, KeyAction, KeyTracker};
use crate::chrome::layout::OUTSIDE;
use crate::chrome::model::{
    switch_to_auto, toast_choice, toast_text, Popover, QualityField, RowAction, SessionModel,
    ToastChoice, VideoHealth,
};
use crate::chrome::send_keys::{self, KeyEvent as SendKey, LatchedKeys, Transition};
use crate::chrome::settings::{saved_anchor, SettingsChange};
use crate::chrome::win::session::{CardInputs, Command, SessionChrome, TICK_MS};
use crate::chrome::win::{text_clipboard, writer};
use crate::chrome::words::visible_text;
use crate::input::cursor::{self, Held, Shown};
use crate::input::hook::{keeps_alt_f4_from_window, HookGate, HookInputs, HookStep};
use crate::input::pointer::{wheel_pixels, wire_point, Buttons, MouseButton, Rect};
use crate::input::raw_keys::{Key, RawKey, RawKeys, EXTENDED};
use crate::input::win::{
    can_register_raw_keyboard, give_back_keyboard, low_level_hooks_timeout, raw_input_event,
    register_raw_keyboard, register_raw_mouse, remove_hook_for, take_keyboard,
    unregister_raw_keyboard, unregister_raw_keyboard_for, unregister_raw_mouse, Cursor,
    RawInputEvent, RawMouse, WM_HOOK_KEY,
};
use crate::window::display::{is_moved, DeviceRecovery, DisplayEvent, MonitorTrack, RecoveryStep};
use crate::window::failures::FailureLog;
use crate::window::layout::{content_size, fill, fit, viewport, PictureChange, Placement, Size};
use crate::window::lifecycle::{opens_fullscreen, teardown, CloseStep, Closing, Parts, Step};
use crate::window::mic::{CaptureSlot, MicChordController};
use app_caption::WM_APP_CAPTION;
use app_tab::WM_APP_TAB;
use app_window::{AppWindowState, APP_TIMER, CAPTION_TIMER};

mod app_caption;
mod app_icon;
mod app_tab;
mod app_window;
mod mic_control;
mod sound_control;

/// The window's class.
pub const CLASS: PCWSTR = w!("RdxSessionWindow");
/// What shows where no picture does: `#0B0C0E`, as a `COLORREF` (blue, green, red).
const BACKGROUND: COLORREF = COLORREF(0x000E_0C0B);
/// The system menu's command for fullscreen. Below the system's own, with the low four
/// bits clear, as `WM_SYSCOMMAND` requires.
const COMMAND_FULLSCREEN: usize = 0x0010;
/// `WM_SYSCOMMAND` keeps its own use of a command's low four bits.
const COMMAND_MASK: usize = 0xFFF0;
const TIMER: usize = 1;
/// The chrome's clock: the pill's machine, the toast, the card's reason and every fade.
const CHROME_TIMER: usize = 2;
/// How often the timer looks while a new picture size waits for its frame.
const SETTLE_PERIOD_MS: u32 = 8;
/// How often it looks while only a lost device or a closing session is waited for.
const WATCH_PERIOD_MS: u32 = 100;
/// `WM_MOUSELEAVE`, which the `windows` crate does not carry in the modules this crate uses.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// The kit's message for the actions a screen reader asked for (`WM_APP + 0x50`).
const WM_KIT_ACTIONS: u32 = WM_APP + 0x50;

/// What a window is opened with.
pub struct Options {
    /// What the window's sentences call the host: what the person typed, or the word for a
    /// host the owner knows no name of. It is not the title.
    pub name: String,
    /// What the title bar says while the window is RDX's ([`session_title`](crate::chrome::words::session_title)).
    pub title: String,
    /// The content size in points.
    pub content: (u32, u32),
    /// The person's setting: the Windows key and Alt+Tab go to the host in fullscreen.
    pub has_system_shortcuts: bool,
    /// The person's setting: a desktop session opens fullscreen (an app stream never does).
    pub is_opening_fullscreen: bool,
    pub cursor_mode: CursorMode,
    pub is_modifier_swap_on: bool,
    pub is_media_inside_tailscale: bool,
    pub is_showing_statistics: bool,
    /// Where the pill's anchor stands, as a fraction of the window's width.
    pub pill_anchor: f64,
    /// The saved frame-rate cap, 0 for the display maximum, which the core reads itself.
    pub frame_rate_cap: u8,
    /// The saved codec, None for Automatic. A session asks for it only while this
    /// computer's presenter decodes it ([`Shell::start`]).
    pub codec: Option<VideoCodec>,
    /// Where the viewer's choices are saved, if anywhere.
    pub settings_root: Option<String>,
    /// This computer has a clipboard the session can use.
    pub has_clipboard_service: bool,
    /// Where the window stands, when it takes the place of another.
    pub at: Option<(i32, i32)>,
    pub ties: Ties,
    pub hooks: Option<Weak<dyn Hooks>>,
}

/// What a window is tied to in the app that shows it.
#[derive(Clone, Default)]
pub struct Ties {
    /// The number the app's owner gave the window: the session is the owner's.
    pub owner_window: Option<u64>,
    /// What starts the session again, if this window can: a window the owner opened cannot,
    /// since the terminal that asked for it decides.
    pub retry: Option<Retry>,
}

/// How a session is started, kept so that it can be started again.
#[derive(Clone)]
pub struct Retry {
    pub target: Target,
    pub options: StartOptions,
}

/// What an app does about its windows.
pub trait Hooks {
    /// A window is gone.
    fn closed(&self, closed: Closed);
    /// What the windows hold changed: one opened, or a session ended.
    fn changed(&self);
    /// The person asked to try again: the app opens the window's target in a window of its
    /// own and closes this one.
    fn retry(&self, shell: &Rc<Shell>);
    /// The person is logging off or the computer shuts down: the app drains and ends.
    fn quit(&self);
    /// The person typed, clicked or scrolled in the window `owner_window` themselves: the
    /// headed agent that drives it is paused until they resume it.
    #[cfg(feature = "agent-mcp")]
    fn mark_local_input(&self, owner_window: u64);
    /// Where the headed agent of the window `owner_window` stands: None while none drives it.
    #[cfg(feature = "agent-mcp")]
    fn agent(&self, owner_window: u64) -> Option<AgentPill>;
    /// The person pressed the pill's agent control in the window `owner_window`, which showed
    /// the agent as `shown`: Resume for a paused agent, Stop for one that acts.
    #[cfg(feature = "agent-mcp")]
    fn agent_control(&self, owner_window: u64, shown: AgentPill);
}

/// A window that is gone.
pub struct Closed {
    /// The number the owner gave the window, unless the window ended because the owner or
    /// the app asked for it: then the owner needs no notice.
    pub owner_window: Option<u64>,
    /// The session did not report its end within the bound.
    pub is_timed_out: bool,
}

/// Why no window could be opened.
#[derive(Debug)]
pub enum OpenError {
    Window(Error),
    Composition(Error),
    Keyboard(Error),
    Presenter(Refused),
    Chrome(Error),
}

impl fmt::Display for OpenError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Window(error) => write!(out, "The window could not be made ({error})."),
            Self::Composition(error) => {
                write!(out, "The window's picture could not be set up ({error}).")
            }
            Self::Keyboard(error) => write!(out, "The keyboard could not be read ({error})."),
            Self::Presenter(refused) => write!(
                out,
                "Video cannot be shown on this computer ({} {}).",
                refused.step, refused.status
            ),
            Self::Chrome(error) => {
                write!(out, "The window's controls could not be set up ({error}).")
            }
        }
    }
}

/// Why no session was started in a window.
#[derive(Debug)]
pub enum StartFailure {
    Core(StartError),
    /// `rdx_viewer_session_attach_frame_sink` refused, with this status.
    Attach(i32),
}

impl fmt::Display for StartFailure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(error) => write!(out, "The session could not be started: {error}."),
            Self::Attach(status) => write!(out, "Video could not be attached ({status})."),
        }
    }
}

/// A host's cursor shape, and the cursor made of it for the window's display.
struct Shaped {
    shape: CursorShape,
    cursor: Option<Cursor>,
}

/// What a window had before it went fullscreen.
#[derive(Clone, Copy)]
struct Restore {
    style: isize,
    placement: WINDOWPLACEMENT,
}

/// Suppresses duplicate wire pointer coordinates across `WM_INPUT` (raw mouse) and
/// `WM_MOUSEMOVE` so the core never receives the same `(x, y)` twice in a row.
#[derive(Default)]
struct PointerDedupe {
    last_sent: Cell<Option<(u16, u16)>>,
}

impl PointerDedupe {
    fn accept(&self, point: (u16, u16)) -> bool {
        if self.last_sent.get() == Some(point) {
            return false;
        }
        self.last_sent.set(Some(point));
        true
    }

    fn clear(&self) {
        self.last_sent.set(None);
    }
}

/// Where a client position is. The chrome gets its place ahead of the picture: a kit host
/// takes every pointer message it is handed for its own, so the view asks this before it
/// hands one on.
enum Hit {
    /// Over the picture, at this place in the wire's coordinates.
    Picture(u16, u16),
    /// Over the pill, a popover, a card, the toast or the statistics.
    Chrome,
    Beside,
}

pub struct Shell {
    hwnd: HWND,
    name: String,
    /// The title the window has while it is RDX's, and again when an application's window ended.
    title: String,
    has_system_shortcuts: bool,
    is_opening_fullscreen: bool,
    settings_root: Option<String>,
    arrow: HCURSOR,
    tree: RefCell<Option<Tree>>,
    /// Set when DirectComposition reports a commit failure or GPU TDR (`DeviceLost`), so the
    /// next recovery step or paint recreates the composition tree and presenter.
    needs_tree_recreate: Cell<bool>,
    /// Re-entrancy guard around `recreate_composition`.
    is_recreating_tree: Cell<bool>,
    chrome: SessionChrome,
    inbox: Arc<Inbox>,
    /// Clearing the host's saved key runs off this thread and has not answered yet.
    is_forgetting_key: Cell<bool>,
    ties: Ties,
    hooks: Option<Weak<dyn Hooks>>,
    presenter: Cell<Option<Presenter>>,
    /// What the headed agent grabs the presenter's pictures through, once the app offered
    /// the window to it, until the presenter closes.
    #[cfg(feature = "agent-mcp")]
    agent_port: RefCell<Option<Arc<AgentPort>>>,
    /// The session's handle for the frame sink, or null.
    port: Cell<*mut RdxViewerSession>,
    session: RefCell<Option<Arc<ViewerSession>>>,
    /// The session's sound output, from the moment its host settled `audio` until the
    /// session is over or the window goes (`sound_control`).
    sound: RefCell<Option<SoundOutput>>,
    /// Active WASAPI render endpoint ID shared between `sound_control` and `mic_control` for
    /// Tier-1 Windows 11 OS/APO AEC render reference binding.
    render_endpoint: Arc<ActiveRenderEndpoint>,
    /// The output was started once for this window's session: it is not started again.
    has_started_sound: Cell<bool>,
    /// Local WASAPI microphone capture and retired-worker handoff slot.
    mic: RefCell<CaptureSlot<MicCapture>>,
    /// Local Toggle / Hold-to-Talk state machine for `ShortcutKeys + M`.
    mic_chord: RefCell<MicChordController>,
    state: Cell<Option<SessionState>>,
    input: Cell<Option<InputState>>,
    /// The session settled `cursor`, the person wants the host's cursor shown and this
    /// computer draws it.
    has_cursor_feature: Cell<bool>,
    /// The poor-connection notice the core shows, which the toast says.
    notice: Cell<Option<QualityNotice>>,
    /// Whether the session was last told that the quality popover is open.
    is_quality_panel_told: Cell<bool>,
    /// Which of the core's sentences about the displays the person has been shown.
    display_voice: RefCell<DisplayVoice>,
    /// The toast on show, if any, says something about the displays or the clipboard and not
    /// about the connection, so the notice neither withdraws it nor is dismissed by closing it.
    shows_display_toast: Cell<bool>,
    /// The mode the host was last told.
    sent_cursor_mode: Cell<CursorMode>,
    has_focus: Cell<bool>,
    is_active: Cell<bool>,
    is_minimised: Cell<bool>,
    client: Cell<Size>,
    resize_generation: Cell<u64>,
    placement: Cell<Option<Placement>>,
    restore: Cell<Option<Restore>>,
    keys: RefCell<RawKeys>,
    tracker: RefCell<KeyTracker>,
    focus: RefCell<InputFocus>,
    latch: RefCell<LatchedKeys>,
    gate: RefCell<HookGate>,
    key_log: KeyLog,
    buttons: RefCell<Buttons>,
    wheel: RefCell<WheelAccumulator>,
    /// Where the pointer last was over the picture, for a button let go without a place.
    last_point: Cell<(u16, u16)>,
    /// Deduplicates identical wire pointer points across raw mouse `WM_INPUT` and `WM_MOUSEMOVE`.
    pointer_dedupe: PointerDedupe,
    /// The pointer was over the chrome at its last move.
    was_over_chrome: Cell<bool>,
    is_tracking_leave: Cell<bool>,
    picture: RefCell<PictureChange>,
    monitor: RefCell<MonitorTrack>,
    recovery: RefCell<DeviceRecovery>,
    closing: RefCell<Closing>,
    cursors: RefCell<HashMap<u32, Shaped>>,
    /// The shape the host showed last, or None for its arrow.
    current_cursor: Cell<Option<u32>>,
    /// The timer's period, while it runs.
    timer: Cell<Option<u32>>,
    /// The chrome's clock period, while it runs.
    chrome_timer: Cell<Option<u32>>,
    /// The chrome's failures that were written to the log.
    chrome_failures: RefCell<FailureLog>,
    /// The session did not report its end within the bound.
    is_timed_out: Cell<bool>,
    /// The session showed its desktop once.
    has_shown_desktop: Cell<bool>,
    /// The window ends because another takes its place or because the owner or the app
    /// asked: the owner is told nothing of it.
    is_replaced: Cell<bool>,
    /// `WM_DESTROY` was handled.
    is_gone: Cell<bool>,
    /// One application's window, while the session shows one.
    app: AppWindowState,
}

thread_local! {
    /// The windows of this thread, by handle, from when each is whole until its message loop
    /// ended.
    static SHELLS: RefCell<HashMap<isize, Rc<Shell>>> = RefCell::new(HashMap::new());
}

fn now_ms() -> u64 {
    u64::try_from(now_us() / 1000).unwrap_or(0)
}

fn low_word(value: isize) -> u32 {
    (value & 0xffff) as u32
}

/// A client position from a mouse message's `lparam`: two signed 16-bit numbers.
fn client_point(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from(lparam.0 as u16 as i16),
        i32::from((lparam.0 >> 16) as u16 as i16),
    )
}

/// The wheel's turn from a wheel message's `wparam`: its high word, signed.
fn wheel_delta(wparam: WPARAM) -> i16 {
    (wparam.0 >> 16) as u16 as i16
}

fn wire_button(button: MouseButton) -> Button {
    match button {
        MouseButton::Primary => Button::Primary,
        MouseButton::Secondary => Button::Secondary,
        MouseButton::Middle => Button::Middle,
        MouseButton::Back => Button::Back,
        MouseButton::Forward => Button::Forward,
    }
}

fn xbutton_from_wparam(wparam: WPARAM) -> Option<MouseButton> {
    const XBUTTON1_ID: u16 = 0x0001;
    const XBUTTON2_ID: u16 = 0x0002;
    match ((wparam.0 >> 16) & 0xffff) as u16 {
        XBUTTON1_ID => Some(MouseButton::Back),
        XBUTTON2_ID => Some(MouseButton::Forward),
        _ => None,
    }
}

/// A point that is outside any window, as a mouse message's `lparam`.
fn outside_lparam() -> LPARAM {
    let packed = |v: f64| (v as i16 as u16) as isize;
    LPARAM(packed(OUTSIDE.0) | (packed(OUTSIDE.1) << 16))
}

fn register_class() -> windows::core::Result<()> {
    static ONCE: Once = Once::new();
    let mut result = Ok(());
    ONCE.call_once(|| {
        // SAFETY: a class of this module with this module's procedure.
        result = unsafe {
            GetModuleHandleW(None).and_then(|module| {
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(window_procedure),
                    hInstance: module.into(),
                    hbrBackground: CreateSolidBrush(BACKGROUND),
                    hIcon: app_icon(GetSystemMetrics(SM_CXICON)),
                    hIconSm: app_icon(GetSystemMetrics(SM_CXSMICON)),
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                if RegisterClassExW(&class) == 0 {
                    Err(Error::from_thread())
                } else {
                    Ok(())
                }
            })
        };
    });
    result
}

fn make_window(title: &HSTRING) -> windows::core::Result<HWND> {
    register_class()?;
    // SAFETY: one window of the class above on this thread; every pointer is to a value that
    // lives for its call.
    unsafe {
        let module = GetModuleHandleW(None)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            title,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            Some(module.into()),
            None,
        )
    }
}

/// Gives the window the content size `points` on the display it stands on, and puts it at
/// `at` when it takes the place of another.
fn size_window(
    hwnd: HWND,
    points: (u32, u32),
    at: Option<(i32, i32)>,
) -> windows::core::Result<()> {
    // SAFETY: a window of this thread, and a rectangle that lives for the calls.
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let size = content_size(points, dpi);
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(size.width).unwrap_or(i32::MAX),
            bottom: i32::try_from(size.height).unwrap_or(i32::MAX),
        };
        AdjustWindowRectExForDpi(
            &mut frame,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        )?;
        let (x, y, flags) = match at {
            Some((x, y)) => (x, y, SWP_NOZORDER | SWP_NOACTIVATE),
            None => (0, 0, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE),
        };
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            frame.right - frame.left,
            frame.bottom - frame.top,
            flags,
        )
    }
}

/// The system menu's word for fullscreen: the core's word for the pill's control, without the
/// switch state, which the menu shows by a check mark.
fn fullscreen_text() -> HSTRING {
    let spoken = pill_label(PillControl::Fullscreen, false).unwrap_or_default();
    HSTRING::from(visible_text(&spoken))
}

fn add_fullscreen_command(hwnd: HWND) {
    let text = fullscreen_text();
    // SAFETY: the window's own system menu, and a string that lives for the call.
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING | MF_UNCHECKED, COMMAND_FULLSCREEN, &text);
    }
}

/// The codes of the modifier keys that are down now, as raw input names them.
fn held_modifiers() -> Vec<u32> {
    let pairs = [
        (VK_LCONTROL, 0x1d),
        (VK_RCONTROL, 0x1d | EXTENDED),
        (VK_LSHIFT, 0x2a),
        (VK_RSHIFT, 0x36),
        (VK_LMENU, 0x38),
        (VK_RMENU, 0x38 | EXTENDED),
        (VK_LWIN, 0x5b | EXTENDED),
        (VK_RWIN, 0x5c | EXTENDED),
    ];
    pairs
        .into_iter()
        // SAFETY: a plain query of the keyboard.
        .filter(|(vk, _)| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
        .map(|(_, code)| code)
        .collect()
}

/// Whether any mouse button is down, whoever holds it.
fn is_mouse_pressed() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        // SAFETY: a plain query of the mouse.
        .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
}

impl Shell {
    /// Opens the window with its composition tree, its presenter and its chrome, and shows
    /// it. COM must be initialised on this thread, which becomes the window's.
    pub fn open(options: Options) -> Result<Rc<Shell>, OpenError> {
        let title = HSTRING::from(options.title.as_str());
        // A window the owner opened shows once it has its session, which may be one
        // application's window: that one shows only with the application's look.
        let is_owned = options.ties.owner_window.is_some();
        let hwnd = make_window(&title).map_err(OpenError::Window)?;
        let inbox = Arc::new(Inbox::default());
        let key_log = KeyLog::open(options.settings_root.as_deref());
        let made = Self::furnish(hwnd, &options, &inbox, &key_log);
        let (tree, presenter) = match made {
            Ok(parts) => parts,
            Err(error) => {
                inbox.shut();
                remove_hook_for(hwnd);
                let _ = unregister_raw_keyboard_for(hwnd);
                if SHELLS.with(|shells| shells.borrow().is_empty()) {
                    let _ = unregister_raw_keyboard();
                    let _ = unregister_raw_mouse();
                } else {
                    restore_raw_input_to_focused(Some(hwnd));
                }
                // SAFETY: the window made above, on its own thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(error);
            }
        };
        let model = SessionModel {
            is_swap_on: options.is_modifier_swap_on,
            pointer_mode: options.cursor_mode,
            is_media_inside_tailscale: options.is_media_inside_tailscale,
            is_showing_statistics: options.is_showing_statistics,
            frame_rate_cap: options.frame_rate_cap,
            codec: options.codec,
            decodable_codecs: presenter.sink().decoders,
            has_clipboard_service: options.has_clipboard_service,
            ..SessionModel::default()
        };
        let inputs = CardInputs {
            name: options.name.clone(),
            state_since_ms: now_ms(),
            reported: None,
            was_inside_tailscale: options.is_media_inside_tailscale,
            can_retry: options.ties.retry.is_some(),
            video: VideoHealth::Fine,
            forgetting: None,
        };
        let chrome = match SessionChrome::new(hwnd, &options.name, inputs, model) {
            Ok(chrome) => chrome,
            Err(error) => {
                inbox.shut();
                presenter.close();
                presenter.destroy();
                remove_hook_for(hwnd);
                let _ = unregister_raw_keyboard_for(hwnd);
                if SHELLS.with(|shells| shells.borrow().is_empty()) {
                    let _ = unregister_raw_keyboard();
                    let _ = unregister_raw_mouse();
                } else {
                    restore_raw_input_to_focused(Some(hwnd));
                }
                // SAFETY: the window made above, on its own thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(OpenError::Chrome(error));
            }
        };
        chrome.set_anchor(options.pill_anchor);
        add_fullscreen_command(hwnd);
        // SAFETY: loads the system's own arrow.
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
        let shell = Rc::new(Shell {
            hwnd,
            name: options.name,
            title: options.title,
            has_system_shortcuts: options.has_system_shortcuts,
            is_opening_fullscreen: options.is_opening_fullscreen,
            settings_root: options.settings_root,
            arrow,
            tree: RefCell::new(Some(tree)),
            needs_tree_recreate: Cell::new(false),
            is_recreating_tree: Cell::new(false),
            chrome,
            inbox,
            is_forgetting_key: Cell::new(false),
            ties: options.ties,
            hooks: options.hooks,
            presenter: Cell::new(Some(presenter)),
            #[cfg(feature = "agent-mcp")]
            agent_port: RefCell::default(),
            port: Cell::new(null_mut()),
            session: RefCell::default(),
            sound: RefCell::default(),
            render_endpoint: Arc::new(ActiveRenderEndpoint::default()),
            has_started_sound: Cell::default(),
            mic: RefCell::default(),
            mic_chord: RefCell::default(),
            state: Cell::default(),
            input: Cell::default(),
            has_cursor_feature: Cell::default(),
            notice: Cell::default(),
            is_quality_panel_told: Cell::default(),
            display_voice: RefCell::default(),
            shows_display_toast: Cell::default(),
            sent_cursor_mode: Cell::new(options.cursor_mode),
            has_focus: Cell::default(),
            is_active: Cell::default(),
            is_minimised: Cell::default(),
            client: Cell::new(Size {
                width: 0,
                height: 0,
            }),
            resize_generation: Cell::new(0),
            placement: Cell::default(),
            restore: Cell::default(),
            keys: RefCell::default(),
            tracker: RefCell::default(),
            focus: RefCell::default(),
            latch: RefCell::default(),
            gate: RefCell::default(),
            key_log,
            buttons: RefCell::default(),
            wheel: RefCell::default(),
            last_point: Cell::default(),
            pointer_dedupe: PointerDedupe::default(),
            was_over_chrome: Cell::default(),
            is_tracking_leave: Cell::default(),
            picture: RefCell::default(),
            monitor: RefCell::default(),
            recovery: RefCell::default(),
            closing: RefCell::default(),
            cursors: RefCell::default(),
            current_cursor: Cell::default(),
            timer: Cell::default(),
            chrome_timer: Cell::new(Some(TICK_MS)),
            chrome_failures: RefCell::default(),
            is_timed_out: Cell::default(),
            has_shown_desktop: Cell::default(),
            is_replaced: Cell::default(),
            is_gone: Cell::default(),
            app: AppWindowState::default(),
        });
        SHELLS.with(|shells| {
            shells
                .borrow_mut()
                .insert(hwnd.0 as isize, Rc::clone(&shell))
        });
        shell.resized(false);
        shell.moved();
        // SAFETY: a timer of this thread's own window.
        unsafe { SetTimer(Some(hwnd), CHROME_TIMER, TICK_MS, None) };
        if !is_owned {
            // SAFETY: the window made above, on its own thread.
            let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        }
        Ok(shell)
    }

    /// What the window needs before it is whole: its size, the tree, the keyboard and the
    /// presenter. The display is made before the presenter, both here on the window's
    /// thread and on one clock.
    fn furnish(
        hwnd: HWND,
        options: &Options,
        inbox: &Arc<Inbox>,
        key_log: &KeyLog,
    ) -> Result<(Tree, Presenter), OpenError> {
        size_window(hwnd, options.content, options.at).map_err(OpenError::Window)?;
        let tree = Tree::new(hwnd).map_err(OpenError::Composition)?;
        // Register process-wide raw input up front only for the sole, immediately-shown window
        // when no low-level keyboard hook is held: hidden owned windows and additional windows
        // register on `WM_SETFOCUS` (`Shell::focused`) so opening a second window never steals
        // raw input from a focused window or disables an active `WH_KEYBOARD_LL` hook.
        let is_sole_visible = options.ties.owner_window.is_none()
            && SHELLS.with(|shells| shells.borrow().is_empty())
            && can_register_raw_keyboard(hwnd);
        if is_sole_visible {
            let registered = register_raw_keyboard(hwnd);
            key_log.raw_registration(
                registered
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| error.code().0),
            );
            registered.map_err(OpenError::Keyboard)?;
            // Registered independently of keyboard raw input / WH_KEYBOARD_LL so mouse motion
            // keeps bypassing WM_MOUSEMOVE coalescing even in fullscreen with system shortcuts
            // enabled. Failure is non-fatal: WM_MOUSEMOVE still delivers pointer moves.
            let _ = register_raw_mouse(hwnd);
        }
        inbox.open(hwnd);
        let presenter = Presenter::open(hwnd, &tree, inbox).map_err(OpenError::Presenter)?;
        Ok((tree, presenter))
    }

    pub fn ties(&self) -> &Ties {
        &self.ties
    }

    /// What the session reports to, for a session the app's owner admitted.
    pub fn events(&self) -> Arc<Reports> {
        Arc::new(Reports(Arc::clone(&self.inbox)))
    }

    /// The codec a session of this window asks for: the saved one while the presenter
    /// decodes it, and Automatic once it does not.
    pub fn asked_codec(&self) -> Option<VideoCodec> {
        self.chrome
            .model_snapshot(|model| decodable_codec(model.codec, model.decodable_codecs))
    }

    /// Starts the one session of this window, asking for [`Self::asked_codec`] and merging
    /// the saved / fail-closed `media_inside_tailscale` setting, and attaches the presenter.
    pub fn start(
        &self,
        target: Target,
        mut options: StartOptions,
        services: Arc<dyn PlatformServices>,
    ) -> Result<(), StartFailure> {
        options.codec = self.asked_codec();
        options.media_inside_tailscale |= self
            .chrome
            .model_snapshot(|model| model.is_media_inside_tailscale);
        let session = ViewerSession::start(target, options, services, self.events())
            .map_err(StartFailure::Core)?;
        self.adopt(session)
    }

    /// Takes a session the app's owner admitted and started: the window shows it from here
    /// and closes it with the window.
    pub fn adopt(&self, session: Arc<ViewerSession>) -> Result<(), StartFailure> {
        let port = Arc::clone(&session).presenter_port() as usize as *mut RdxViewerSession;
        self.port.set(port);
        self.session.replace(Some(Arc::clone(&session)));
        self.pointer_dedupe.clear();
        let state = session.state();
        self.state.set(Some(state));
        let sink = self.sink().ok_or(StartFailure::Attach(-1))?;
        // SAFETY: the handle is the session's own, and the sink a live presenter's, which
        // is closed and detached before it is freed (`take_down`).
        let status = unsafe { rdx_viewer_session_attach_frame_sink(port, &sink) };
        if status != 0 {
            return Err(StartFailure::Attach(status));
        }
        // The shapes of `on_cursor` are drawn from the first one on, so the choice is made
        // at once.
        let (mode, is_swap_on) = self
            .chrome
            .model_snapshot(|model| (model.pointer_mode, model.is_swap_on));
        session.cursor_mode(mode);
        session.set_modifier_swap(is_swap_on);
        // The chords are the session's own, as its settings said when it started.
        let shortcut_keys = session.shortcut_keys();
        self.tracker
            .borrow_mut()
            .set_chord(ChordModifiers::from(shortcut_keys));
        self.chrome
            .with_model(|model| model.shortcut_keys = shortcut_keys);
        let quality = session.quality();
        self.chrome
            .with_model(|model| model.quality = Some(quality));
        // The core holds its notice back while the pill shows, which it does not know yet.
        session.toolbar_shown(self.chrome.toolbar_is_shown());
        if self.has_focus.get() && self.focus.borrow().window_got_keyboard() {
            session.focus(true);
        }
        self.send_viewport();
        self.watch_mic(&session);
        self.chrome_state(state);
        self.after_adopt(session.is_app_stream());
        Ok(())
    }

    /// What the headed agent grabs this window's pictures through, while the presenter
    /// stands. The window lets go of it before its presenter closes. A presenter has one port,
    /// asked for again: the close waits only for the grabs of the port it holds, so a grab on
    /// a port it replaced could still run as the presenter is destroyed.
    #[cfg(feature = "agent-mcp")]
    pub fn agent_port(&self) -> Option<Arc<AgentPort>> {
        let presenter = self.presenter.get()?;
        let mut kept = self.agent_port.borrow_mut();
        let port = kept
            .get_or_insert_with(|| Arc::new(AgentPort::new(presenter, Arc::clone(&self.inbox))));
        Some(Arc::clone(port))
    }

    /// The window's headed agent attached, was paused or resumed, or let go: the pill shows
    /// it, and the session's input follows it.
    ///
    /// An agent that acts drives a window that need not be in front: the session holds its
    /// input for the agent, as a window the person typed in would, and nothing raises,
    /// activates or gives the keyboard to the window. The person's own keys, the keyboard
    /// hook and the system's shortcuts stay with whatever they are using. Once the agent stops
    /// acting, the session holds input only where the window itself does.
    #[cfg(feature = "agent-mcp")]
    pub fn agent_changed(&self) {
        let (Some(window), Some(hooks)) = (self.ties.owner_window, self.hooks()) else {
            return;
        };
        let agent = hooks.agent(window);
        self.chrome.with_model(|model| model.agent = agent);
        if let Some(session) = self.session() {
            if !self.closing.borrow().is_closing() {
                let is_window_held =
                    self.has_focus.get() && self.focus.borrow().window_got_keyboard();
                session.focus(is_window_held || agent == Some(AgentPill::Controlling));
            }
        }
        self.refresh_chrome();
    }

    /// The pill shows a headed agent that acts: the session keeps its input whatever the
    /// window holds. Never in a build without the agent, whose pill shows none.
    fn is_agent_controlling(&self) -> bool {
        self.chrome
            .model_snapshot(|model| model.agent == Some(AgentPill::Controlling))
    }

    /// The person typed, clicked or scrolled in the window themselves.
    fn mark_local_input(&self) {
        #[cfg(feature = "agent-mcp")]
        if let (Some(window), Some(hooks)) = (self.ties.owner_window, self.hooks()) {
            hooks.mark_local_input(window);
        }
    }

    /// The pill's agent control: Resume once the person's own input paused the agent, Stop
    /// while it acts, which lets the agent go of the window.
    fn agent_control(&self) {
        #[cfg(feature = "agent-mcp")]
        if let (Some(window), Some(hooks), Some(shown)) = (
            self.ties.owner_window,
            self.hooks(),
            self.chrome.model_snapshot(|model| model.agent),
        ) {
            hooks.agent_control(window, shown);
        }
    }

    /// The presenter's frame sink, while the presenter stands.
    pub fn sink(&self) -> Option<RdxFrameSink> {
        self.presenter.get().map(Presenter::sink)
    }

    pub fn stats(&self) -> Stats {
        self.presenter
            .get()
            .map(Presenter::stats)
            .unwrap_or_default()
    }

    /// Where the picture stands in the client area, once a picture size was placed.
    pub fn placement(&self) -> Option<Placement> {
        self.placement.get()
    }

    /// There is a session, it has not failed or ended, and the window is not closing.
    pub fn is_running(&self) -> bool {
        self.is_live()
    }

    /// Where the window stands, for the window that takes its place.
    pub fn position(&self) -> Option<(i32, i32)> {
        let mut rect = RECT::default();
        // SAFETY: a rectangle that lives for the call, and this thread's own window.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.hwnd, &mut rect) }
            .ok()
            .map(|()| (rect.left, rect.top))
    }

    /// The window ends because another takes its place or because the owner or the app asked,
    /// not because the person closed it.
    pub fn mark_replaced(&self) {
        self.is_replaced.set(true);
    }

    fn session(&self) -> Option<Arc<ViewerSession>> {
        self.session.borrow().clone()
    }

    fn is_fullscreen(&self) -> bool {
        self.restore.get().is_some()
    }

    /// The core said that the session failed or ended.
    fn is_over(&self) -> bool {
        matches!(
            self.state.get(),
            Some(SessionState::Failed { .. } | SessionState::Ended { .. })
        )
    }

    /// There is a session, it has not failed or ended, and the window is not closing.
    fn is_live(&self) -> bool {
        self.state.get().is_some() && !self.is_over() && !self.closing.borrow().is_closing()
    }

    /// The view has the keyboard, and input was not given up or refused.
    fn holds_input(&self) -> bool {
        self.has_focus.get()
            && !self.chrome.has_keyboard()
            && matches!(
                self.input.get(),
                Some(InputState::Controlling | InputState::Paused)
            )
    }

    fn hooks(&self) -> Option<Rc<dyn Hooks>> {
        self.hooks.as_ref().and_then(Weak::upgrade)
    }

    /// Handles one message and notes how long that took, for the key log: a window slow to
    /// handle its messages reads the keys the hook posted late.
    fn message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let started = Instant::now();
        let answer = self.handle_message(msg, wparam, lparam);
        self.key_log.handled(started.elapsed());
        answer
    }

    fn handle_message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let done = Some(LRESULT(0));
        self.key_log.tick();
        if let Some(answer) = self.chrome_message(msg, wparam, lparam) {
            return Some(answer);
        }
        match msg {
            // Raw input is cleaned up by the default procedure.
            WM_INPUT => self.raw_input(lparam),
            WM_HOOK_KEY => {
                self.key_log.count(Count::HookMessage);
                self.key(Key {
                    code: wparam.0 as u32,
                    is_down: lparam.0 != 0,
                });
                return done;
            }
            WM_SHELL_EVENTS => {
                self.events_arrived();
                return done;
            }
            WM_TIMER if wparam.0 == CHROME_TIMER => {
                self.chrome_tick();
                return done;
            }
            WM_APP_TAB => {
                self.app_tab_pressed();
                return done;
            }
            WM_APP_CAPTION => {
                self.app_caption_command(wparam.0);
                return done;
            }
            WM_TIMER if wparam.0 == CAPTION_TIMER => {
                self.app_caption_follow();
                return done;
            }
            WM_TIMER if wparam.0 == APP_TIMER => {
                self.app_window_changed();
                return done;
            }
            WM_TIMER => {
                self.tick();
                return done;
            }
            WM_PAINT => {
                self.repaint_chrome(now_ms());
                // SAFETY: tells Windows the window is painted; the picture and the chrome
                // are the composition tree's.
                let _ = unsafe { ValidateRect(Some(self.hwnd), None) };
                return done;
            }
            WM_SETFOCUS => self.focused(true),
            WM_KILLFOCUS => self.focused(false),
            WM_ACTIVATE => {
                let is_active = low_word(wparam.0 as isize) != WA_INACTIVE;
                self.is_active.set(is_active);
                self.key_log
                    .event("active", if is_active { "on" } else { "off" });
                self.settle_hook();
                self.app_focus_changed(is_active);
            }
            WM_SIZE => self.resized(wparam.0 as u32 == SIZE_MINIMIZED),
            WM_WINDOWPOSCHANGED => self.moved(),
            WM_DISPLAYCHANGE => self.display_reconfigured(),
            WM_DPICHANGED => {
                self.dpi_changed(wparam, lparam);
                return done;
            }
            WM_CAPTURECHANGED => self.capture_lost(),
            WM_NCCALCSIZE if self.is_app_look() => return Some(self.app_frame(wparam, lparam)),
            WM_NCHITTEST if self.is_app_look() => return Some(self.app_hit_test(wparam, lparam)),
            WM_GETMINMAXINFO if self.is_app_look() => {
                self.app_min_size(lparam);
                return done;
            }
            WM_ENTERSIZEMOVE => self.live_resize(true),
            WM_EXITSIZEMOVE => self.live_resize(false),
            WM_SETCURSOR if low_word(lparam.0) == HTCLIENT => {
                self.refresh_cursor();
                return Some(LRESULT(1));
            }
            WM_SYSCOMMAND => return self.system_command(wparam),
            WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR => return self.system_key(msg, wparam),
            WM_KEYDOWN | WM_KEYUP if self.chrome.has_keyboard() => {
                let (is_handled, commands) = self.chrome.key(msg, wparam, lparam);
                self.run_commands(commands);
                if is_handled {
                    return done;
                }
            }
            WM_QUERYENDSESSION => return Some(LRESULT(1)),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    self.session_ends_with_the_user();
                }
                return done;
            }
            WM_CLOSE => {
                self.close_requested();
                return done;
            }
            WM_DESTROY => {
                self.destroyed();
                return done;
            }
            _ => return self.mouse(msg, wparam, lparam),
        }
        None
    }

    /// What the kit makes of a message of the window, ahead of everything else: automation,
    /// its own looks and size, focus. Only automation's answers are the kit's alone.
    fn chrome_message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if !matches!(
            msg,
            WM_GETOBJECT
                | WM_KIT_ACTIONS
                | WM_SIZE
                | WM_SETFOCUS
                | WM_KILLFOCUS
                | WM_SETTINGCHANGE
                | WM_THEMECHANGED
                | WM_SYSCOLORCHANGE
                | WM_DESTROY
        ) {
            return None;
        }
        let (result, commands) = self.chrome.message(msg, wparam, lparam);
        self.run_commands(commands);
        result.filter(|_| matches!(msg, WM_GETOBJECT | WM_KIT_ACTIONS))
    }

    fn mouse(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let at = client_point(lparam);
        match msg {
            WM_MOUSEMOVE => self.pointer_moved(at, wparam, lparam),
            WM_MOUSELEAVE => self.pointer_left(),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                self.button_down(MouseButton::Primary, at, msg, wparam, lparam);
            }
            WM_RBUTTONDOWN => self.button_down(MouseButton::Secondary, at, msg, wparam, lparam),
            WM_MBUTTONDOWN => self.button_down(MouseButton::Middle, at, msg, wparam, lparam),
            WM_LBUTTONUP => self.button_up(MouseButton::Primary, at, msg, wparam, lparam),
            WM_RBUTTONUP => self.button_up(MouseButton::Secondary, at, msg, wparam, lparam),
            WM_MBUTTONUP => self.button_up(MouseButton::Middle, at, msg, wparam, lparam),
            WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
                if let Some(button) = xbutton_from_wparam(wparam) {
                    self.button_down(button, at, msg, wparam, lparam);
                    return Some(LRESULT(1));
                }
                return None;
            }
            WM_XBUTTONUP => {
                if let Some(button) = xbutton_from_wparam(wparam) {
                    self.button_up(button, at, msg, wparam, lparam);
                    return Some(LRESULT(1));
                }
                return None;
            }
            // A wheel message's position is on the screen.
            WM_MOUSEWHEEL => self.wheel_turned(wheel_delta(wparam), false, at),
            WM_MOUSEHWHEEL => self.wheel_turned(wheel_delta(wparam), true, at),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    // Keys.

    fn raw_input(&self, lparam: LPARAM) {
        match raw_input_event(lparam) {
            Some(RawInputEvent::Keyboard(record)) => self.raw_keyboard(record),
            Some(RawInputEvent::Mouse(mouse)) => self.raw_mouse_moved(mouse),
            None => {}
        }
    }

    fn raw_keyboard(&self, record: RawKey) {
        if !self.has_focus.get() {
            return;
        }
        self.key_log.count(Count::RawEvent);
        let read = self.keys.borrow_mut().read(record);
        let Some(key) = read else {
            return;
        };
        // While the hook is held the process is not registered for raw input, so a record
        // that arrives meanwhile was queued before the hook went on, and the hook did not see
        // its key: it is forwarded like any other. Counted, as a registration that came back
        // would show here.
        if self.gate.borrow().is_installed() {
            self.key_log.count(Count::RawWhileHooked);
        }
        self.key(key);
    }

    /// Feeds uncoalesced raw mouse motion directly into [`Self::pointer_moved`] while the window
    /// is focused and the cursor is over the video picture (or captured by a picture drag),
    /// bypassing Windows' display-refresh `WM_MOUSEMOVE` coalescing.
    fn raw_mouse_moved(&self, mouse: RawMouse) {
        if !mouse.has_motion() || !self.has_focus.get() || self.chrome.is_capturing() {
            return;
        }
        if self.title_press_moved() {
            return;
        }
        let is_captured = self.buttons.borrow().is_any_down();
        let mut point = POINT::default();
        // SAFETY: plain queries with a point that lives for the calls, for this thread's window.
        let is_ours = unsafe {
            GetCursorPos(&mut point).is_ok()
                && (WindowFromPoint(point) == self.hwnd || is_captured)
                && ScreenToClient(self.hwnd, &mut point).as_bool()
        };
        if !is_ours {
            return;
        }
        let client = self.client.get();
        let is_in_client = (0..i64::from(client.width)).contains(&i64::from(point.x))
            && (0..i64::from(client.height)).contains(&i64::from(point.y));
        if !is_in_client && !is_captured {
            return;
        }
        let at = (point.x, point.y);
        if self.chrome.hit(at) {
            return;
        }
        let Some((x, y)) = self.wire(at) else {
            return;
        };
        if let Some(session) = self.session() {
            self.last_point.set((x, y));
            if self.pointer_dedupe.accept((x, y)) {
                session.pointer(x, y);
            }
        }
    }

    /// Every key goes to the core while the window has the keyboard, whether or not input
    /// is being sent: the core reads the release chord from them. A key the system repeats
    /// arrives as a press again, which the core takes for a repeat. A few keys are the
    /// shell's own ([`KeyTracker`]), and none goes to the core while the keyboard is in the
    /// pill.
    fn key(&self, key: Key) {
        if !self.has_focus.get() {
            return;
        }
        if self.session().is_none() {
            self.key_log.count(Count::WithoutSession);
            return;
        }
        let is_released = !self.view_holds_focus();
        let action = {
            let mut tracker = self.tracker.borrow_mut();
            tracker.set_forwarding(!self.chrome.has_keyboard());
            tracker.key(key.code, key.is_down, is_released)
        };
        // Release Hold-to-Talk when `M` (scan code 0x32) goes up, even though KeyTracker
        // swallows the key-up locally.
        if !key.is_down && key.code == 0x32 {
            self.mic_chord_up();
        }
        match action {
            KeyAction::Swallow => self.key_log.count(Count::Swallowed),
            KeyAction::PillChord => self.pill_chord(),
            KeyAction::FullscreenChord => self.set_fullscreen(!self.is_fullscreen()),
            KeyAction::MicToggleChord => self.mic_chord_down(),
            KeyAction::DisplayChord(chord) => self.display_chord(chord),
            KeyAction::TakeInput => self.take_input(),
            KeyAction::Forward {
                is_release_chord,
                is_repeat,
            } => {
                if is_release_chord {
                    self.focus.borrow_mut().release_chord_typed();
                    self.latch.borrow_mut().cancel_serving();
                }
                self.forward_key(key, is_repeat);
            }
        }
    }

    /// Whether the remote view holds input focus locally, tracked synchronously ahead of the
    /// core's asynchronous `InputState::Controlling` callback.
    fn view_holds_focus(&self) -> bool {
        self.has_focus.get()
            && self.focus.borrow().window_got_keyboard()
            && !self.chrome.has_keyboard()
    }

    /// A typed key. Modifiers latched in the Send Keys menu go down with the first key after
    /// they were latched and up with that key.
    fn forward_key(&self, key: Key, is_repeat: bool) {
        let Some(session) = self.session() else {
            return;
        };
        self.key_log.count(Count::Forwarded);
        let accepts_input = self.view_holds_focus();
        // A key let go of is no new use: the person may let go of what they held as an
        // agent starts. Keys typed while input is released neither pause a headed agent nor
        // consume latched modifiers.
        if accepts_input && key.is_down {
            self.mark_local_input();
            let downs = self.latch.borrow_mut().begin(key.code, is_repeat);
            if !downs.is_empty() {
                self.send(&downs, false);
                self.sync_latched();
            }
        }
        let transition = if key.is_down {
            KeyTransition::Down
        } else {
            KeyTransition::Up
        };
        // Raw input is believed to bring AltGr as the right Alt alone, without the left
        // Control the message queue makes up, so no key is marked as AltGr's here.
        session.platform_key(key.code, transition, false);
        if !key.is_down {
            let ups = self.latch.borrow_mut().end(key.code);
            self.send(&ups, false);
        }
    }

    fn sync_latched(&self) {
        let latched = self.latch.borrow().modifiers().clone();
        self.chrome.with_model(|model| model.latched = latched);
    }

    /// Keys named by what the host sees: the modifier swap does not apply to them.
    ///
    /// The pill may have the keyboard while an explicit Send Keys chord runs, and then input
    /// is given up (`borrow_lease = true`). Latched modifiers during typed keys pass
    /// `borrow_lease = false` so focus stays active across modifier-down and the typed key.
    fn send(&self, events: &[SendKey], borrow_lease: bool) {
        let Some(session) = self.session() else {
            return;
        };
        if events.is_empty() {
            return;
        }
        let borrows_lease =
            borrow_lease && !self.view_holds_focus() && !self.is_agent_controlling();
        if borrows_lease {
            session.focus(true);
        }
        let bypasses_swap = self
            .chrome
            .model_snapshot(|model| model.is_swap_offered && model.is_swap_on);
        if bypasses_swap {
            session.set_modifier_swap(false);
        }
        for event in events {
            let transition = match event.transition {
                Transition::Down => KeyTransition::Down,
                Transition::Up => KeyTransition::Up,
            };
            session.key(event.usage, transition);
        }
        if bypasses_swap {
            session.set_modifier_swap(true);
        }
        if borrows_lease {
            session.focus(false);
        }
    }

    fn system_key(&self, msg: u32, wparam: WPARAM) -> Option<LRESULT> {
        // Alt+F4 is the host's alone while the hook is held: it must not reach
        // `DefWindowProc`, which would turn it into a close. The hook forwards the key itself
        // and swallows it, so this is for an F4 the system got all the same. Outside
        // fullscreen it still closes the window.
        let is_hook_held = self.gate.borrow().is_installed();
        if msg != WM_SYSCHAR && keeps_alt_f4_from_window(is_hook_held, wparam.0 as u32) {
            return Some(LRESULT(0));
        }
        if !self.holds_input() {
            return None;
        }
        // Outside the hook's time Alt+F4 still closes the window; every other Alt
        // combination is the host's alone and opens no menu here.
        let is_close = msg == WM_SYSKEYDOWN && wparam.0 == usize::from(VK_F4.0);
        (!is_close).then_some(LRESULT(0))
    }

    fn system_command(&self, wparam: WPARAM) -> Option<LRESULT> {
        match wparam.0 & COMMAND_MASK {
            COMMAND_FULLSCREEN => {
                self.set_fullscreen(!self.is_fullscreen());
                Some(LRESULT(0))
            }
            command if command == SC_KEYMENU as usize && self.holds_input() => Some(LRESULT(0)),
            _ => None,
        }
    }

    // Who has the keyboard.

    /// The view takes input, or gives it up. Taking it needs the window to have the
    /// keyboard.
    fn focus_view(&self, is_held: bool) {
        if is_held && !self.has_focus.get() {
            return;
        }
        if is_held {
            self.focus.borrow_mut().input_taken();
        } else {
            self.latch.borrow_mut().cancel_serving();
            self.tracker.borrow_mut().release_all();
        }
        if let Some(session) = self.session() {
            if !self.closing.borrow().is_closing() {
                session.focus(is_held || self.is_agent_controlling());
            }
        }
        self.settle_hook();
    }

    /// A click, or Tab, takes input back after the release chord, which leaves it released
    /// until the shell says the view holds it again.
    fn take_input(&self) {
        if self.input.get() == Some(InputState::Released) || !self.view_holds_focus() {
            self.focus_view(true);
        }
    }

    /// The pill chord (T with the session's shortcut keys): pins the pill and moves the
    /// keyboard into it, or unpins it and moves the keyboard back.
    fn pill_chord(&self) {
        // Control, Alt and Shift went down on the remote computer with the chord: put them
        // up before the keyboard leaves.
        self.focus_view(false);
        self.wheel.borrow_mut().clear();
        let outcome = self.chrome.chord(now_ms());
        if outcome.enters_pill {
            self.focus.borrow_mut().entered_pill();
        } else {
            self.leave_pill();
        }
        self.sync_keyboard();
        // Settle `WH_KEYBOARD_LL` *after* `chrome.chord()` has flipped `has_keyboard()` so
        // the low-level hook is removed before pill navigation keys arrive (also while a
        // headed agent keeps `session.focus(true)`).
        self.settle_hook();
        self.refresh_chrome();
    }

    /// The session's shortcut keys with Left, Right or a digit: the host's next, previous or
    /// numbered display. The core releases what the person holds as the switch starts.
    fn display_chord(&self, chord: DisplayChord) {
        let target = self.chrome.model_snapshot(|model| {
            let list = model.displays.as_ref()?;
            displays::target(list, chord)
        });
        if let Some(id) = target {
            self.select_display(id);
        }
    }

    fn select_display(&self, id: u8) {
        let Some(session) = self.session() else {
            return;
        };
        // The list this was chosen from can be older than the core's: a display gone since
        // is refused, and the person is told why.
        match session.select_display(id) {
            Ok(()) => {}
            Err(DisplayError::HostUnsupported) => {
                self.show_display_toast(display_words().unsupported);
            }
            // The core's `told` says why it asked the host for nothing.
            Err(DisplayError::UnknownDisplay | DisplayError::NotSelectable) => {
                self.displays_changed(true);
            }
            Err(error @ DisplayError::NotPresenting) => debug_line("display", &error.to_string()),
        }
    }

    /// The keyboard goes back to the desktop, which takes input. One application's window
    /// takes its pill down with it.
    fn leave_pill(&self) {
        self.chrome.escape();
        if self.is_app_look() && self.chrome.unpin(now_ms()) {
            self.refresh_chrome();
        } else {
            self.repaint_chrome(now_ms());
        }
        self.focus.borrow_mut().left_pill();
        self.sync_keyboard();
        self.focus_view(true);
    }

    fn sync_keyboard(&self) {
        self.tracker
            .borrow_mut()
            .set_forwarding(!self.chrome.has_keyboard());
    }

    fn focused(&self, is_held: bool) {
        self.has_focus.set(is_held);
        self.key_log
            .event("has_focus", if is_held { "on" } else { "off" });
        if is_held {
            // A process has one raw keyboard target, the window registered last: a second
            // session window took it from this one when it opened, or the hook's time ended
            // it. The window that gets the keyboard takes it back. A refusal leaves the
            // earlier registration, made with these same arguments when the window opened.
            // While the hook is held there is none, by design: one now would stop Windows
            // calling the hook.
            if !self.gate.borrow().is_installed() && can_register_raw_keyboard(self.hwnd) {
                let retaken = register_raw_keyboard(self.hwnd);
                self.key_log
                    .raw_registration(retaken.map_err(|error| error.code().0));
            }
            // Re-target raw mouse to this window unconditionally: a second session window took
            // the process's mouse target when it opened, and mouse raw input stays active even
            // while the keyboard hook is held.
            let _ = register_raw_mouse(self.hwnd);
            self.tracker.borrow_mut().resync_modifiers(held_modifiers());
            let retakes = self.focus.borrow().window_got_keyboard();
            if retakes && !self.closing.borrow().is_closing() {
                if let Some(session) = self.session() {
                    session.focus(true);
                }
            }
        } else {
            // Release raw keyboard registration if this window held it so an unfocused window
            // never receives process-wide raw keyboard messages meant for another window.
            let _ = unregister_raw_keyboard_for(self.hwnd);
            // Losing the keyboard releases on the host whatever is held.
            self.mic_focus_lost();
            self.pointer_dedupe.clear();
            self.wheel.borrow_mut().clear();
            self.tracker.borrow_mut().release_all();
            self.latch.borrow_mut().cancel_serving();
            if !self.closing.borrow().is_closing() {
                if let Some(session) = self.session() {
                    session.focus(self.is_agent_controlling());
                }
            }
        }
        self.settle_hook();
    }

    /// Installs or removes the low-level keyboard hook as the rule says now. Called after
    /// everything the rule reads has changed. While the hook is held the window has its keys
    /// from it alone, and raw input is off ([`take_keyboard`]).
    fn settle_hook(&self) {
        // SAFETY: a plain query.
        let is_foreground = self.is_active.get() && unsafe { GetForegroundWindow() } == self.hwnd;
        let inputs = HookInputs {
            is_enabled: self.has_system_shortcuts,
            is_fullscreen: self.is_fullscreen(),
            is_foreground,
            is_minimised: self.is_minimised.get(),
            has_focus: self.has_focus.get() && !self.chrome.has_keyboard(),
            held: self.held(),
            is_session_live: self.is_live(),
        };
        let step = self.gate.borrow_mut().settle(inputs);
        let mut install = None;
        match step {
            Some(HookStep::Install) => {
                let taking = take_keyboard(self.hwnd);
                self.key_log.raw_removal(taking.removal);
                if let Some(restored) = taking.restored {
                    self.key_log.raw_registration(restored);
                }
                let timeout = low_level_hooks_timeout()
                    .map_or_else(|| "unset".to_string(), |ms| ms.to_string());
                self.key_log.event("low_level_hooks_timeout", &timeout);
                if !taking.is_held() {
                    self.gate.borrow_mut().install_failed();
                }
                install = Some(taking.outcome());
            }
            Some(HookStep::Remove) => self.release_hook(),
            None => {}
        }
        self.key_log.settle(inputs, step, install);
    }

    /// Lets go of the hook. A window that still has the keyboard gets raw input back at once;
    /// one that lost it registers again when it gets it back ([`Self::focused`]), so that it
    /// does not take the process's one raw target from a session window that has the
    /// keyboard now.
    fn release_hook(&self) {
        if self.has_focus.get() {
            let restored = give_back_keyboard(self.hwnd);
            self.key_log.raw_registration(restored);
        } else {
            remove_hook_for(self.hwnd);
            restore_raw_input_to_focused(Some(self.hwnd));
        }
    }

    // The pointer.

    fn picture_rect(&self) -> Option<Rect> {
        self.placement().map(|placement| Rect {
            x: f64::from(placement.x),
            y: f64::from(placement.y),
            width: f64::from(placement.width),
            height: f64::from(placement.height),
        })
    }

    /// A client position on the wire. While a button is held the position outside the
    /// picture is its nearest edge.
    fn wire(&self, at: (i32, i32)) -> Option<(u16, u16)> {
        let is_clamped = self.buttons.borrow().is_any_down();
        wire_point(
            self.picture_rect()?,
            f64::from(at.0),
            f64::from(at.1),
            is_clamped,
        )
    }

    fn hit(&self, at: (i32, i32)) -> Hit {
        if self.chrome.hit(at) {
            return Hit::Chrome;
        }
        let over = self
            .picture_rect()
            .and_then(|picture| wire_point(picture, f64::from(at.0), f64::from(at.1), false));
        over.map_or(Hit::Beside, |(x, y)| Hit::Picture(x, y))
    }

    /// Asks Windows to say when the pointer leaves the window.
    fn track_leave(&self) {
        if self.is_tracking_leave.replace(true) {
            return;
        }
        let mut request = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.hwnd,
            dwHoverTime: 0,
        };
        // SAFETY: a request with its size set, for this thread's own window.
        if unsafe { TrackMouseEvent(&mut request) }.is_err() {
            self.is_tracking_leave.set(false);
        }
    }

    fn is_any_button_held(&self) -> bool {
        self.buttons.borrow().is_any_down() || self.chrome.is_capturing()
    }

    fn pointer_moved(&self, at: (i32, i32), wparam: WPARAM, lparam: LPARAM) {
        self.track_leave();
        if self.title_press_moved() {
            return;
        }
        let now = now_ms();
        self.chrome
            .pointer_moved(Some(at), self.is_any_button_held(), now);
        self.chrome.set_pointer_over_toast(Some(at));
        // The pointer belongs to the chrome where it shows, and to the kit while a press that
        // began there is held.
        if self.chrome.hit(at) || self.chrome.is_capturing() {
            self.pointer_dedupe.clear();
            self.was_over_chrome.set(true);
            let commands = self.chrome.pointer(WM_MOUSEMOVE, wparam, lparam, now);
            self.run_commands(commands);
            return;
        }
        if self.was_over_chrome.replace(false) {
            let _ = self
                .chrome
                .pointer(WM_MOUSEMOVE, WPARAM(0), outside_lparam(), now);
            self.repaint_chrome(now);
        }
        if let (Some(session), Some((x, y))) = (self.session(), self.wire(at)) {
            self.last_point.set((x, y));
            if self.pointer_dedupe.accept((x, y)) {
                session.pointer(x, y);
            }
        }
    }

    fn pointer_left(&self) {
        self.is_tracking_leave.set(false);
        self.pointer_dedupe.clear();
        let now = now_ms();
        self.chrome
            .pointer_moved(None, self.is_any_button_held(), now);
        self.chrome.set_pointer_over_toast(None);
        if self.was_over_chrome.replace(false) {
            let commands = self
                .chrome
                .pointer(WM_MOUSELEAVE, WPARAM(0), LPARAM(0), now);
            self.run_commands(commands);
        }
    }

    fn button_down(
        &self,
        button: MouseButton,
        at: (i32, i32),
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) {
        let now = now_ms();
        // A click that is not on a popover closes it.
        if self.chrome.is_popover_open() && !self.chrome.hit(at) {
            self.chrome.close_popover();
            self.run_commands(vec![Command::PopoverChanged(false)]);
        }
        let (x, y) = match self.hit(at) {
            Hit::Chrome => {
                // Only the primary button works the chrome, and the click is not the remote
                // desktop's: it takes no key focus from the video either.
                if button == MouseButton::Primary {
                    let commands = self.chrome.pointer(msg, wparam, lparam, now);
                    self.run_commands(commands);
                }
                return;
            }
            Hit::Picture(x, y) => (x, y),
            Hit::Beside => return,
        };
        let Some(session) = self.session() else {
            return;
        };
        // A click takes input back after the release chord or after the pill had the
        // keyboard.
        if self.chrome.is_in_pill() {
            self.leave_pill();
        } else if self.is_app_look() && self.chrome.unpin(now) {
            // One application's window takes down a pill that a click into it left behind.
            self.refresh_chrome();
        }
        self.take_input();
        self.chrome.desktop_clicked(now);
        if button == MouseButton::Primary && self.starts_title_press(at, (x, y)) {
            return;
        }
        let is_first = self.buttons.borrow_mut().press(button);
        if is_first {
            // SAFETY: this thread's own window takes the pointer.
            unsafe { SetCapture(self.hwnd) };
        }
        self.last_point.set((x, y));
        self.pointer_dedupe.accept((x, y));
        self.mark_local_input();
        session.button(wire_button(button), true, x, y);
    }

    fn button_up(
        &self,
        button: MouseButton,
        at: (i32, i32),
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) {
        if button == MouseButton::Primary && self.title_press_released() {
            return;
        }
        if button == MouseButton::Primary && self.chrome.is_capturing() {
            let commands = self.chrome.pointer(msg, wparam, lparam, now_ms());
            self.run_commands(commands);
            return;
        }
        let (x, y) = self.wire(at).unwrap_or(self.last_point.get());
        let released = self.buttons.borrow_mut().release(button);
        let Some(is_last) = released else {
            return;
        };
        if let Some(session) = self.session() {
            session.button(wire_button(button), false, x, y);
        }
        if is_last {
            // SAFETY: lets go of the capture this window took.
            let _ = unsafe { ReleaseCapture() };
        }
    }

    /// The capture went elsewhere: the buttons that were down are down no more.
    fn capture_lost(&self) {
        self.title_press_lost();
        if self.chrome.is_capturing() {
            let commands = self
                .chrome
                .pointer(WM_CAPTURECHANGED, WPARAM(0), LPARAM(0), now_ms());
            self.run_commands(commands);
        }
        let down = self.buttons.borrow_mut().take_all();
        let (x, y) = self.last_point.get();
        if let Some(session) = self.session() {
            for button in down {
                session.button(wire_button(button), false, x, y);
            }
        }
    }

    fn wheel_turned(&self, delta: i16, is_horizontal: bool, on_screen: (i32, i32)) {
        let mut point = POINT {
            x: on_screen.0,
            y: on_screen.1,
        };
        // SAFETY: a point that lives for the call, and this thread's own window.
        if !unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool() {
            return;
        }
        if !is_horizontal {
            match self.chrome.scroll_wheel(delta, (point.x, point.y)) {
                None => {}
                Some(false) => return,
                Some(true) => {
                    self.run_commands(vec![Command::PopoverChanged(true)]);
                    return;
                }
            }
        } else if self.chrome.scroll_wheel(0, (point.x, point.y)).is_some() {
            // The pointer is on the menu. A sideways wheel stays there.
            return;
        }
        let Hit::Picture(x, y) = self.hit((point.x, point.y)) else {
            return;
        };
        let pixels = wheel_pixels(delta, is_horizontal);
        let (across, down) = if is_horizontal {
            (pixels, 0.0)
        } else {
            (0.0, pixels)
        };
        let step = self
            .wheel
            .borrow_mut()
            .accumulate(across, down, WheelUnit::Pixel, 0.0);
        if let (Some(session), Some((dx, dy))) = (self.session(), step) {
            self.mark_local_input();
            session.wheel(x, y, dx, dy);
        }
    }

    // The cursor.

    fn held(&self) -> Held {
        match self.input.get() {
            Some(InputState::ViewOnly) => Held::ViewOnly,
            Some(InputState::Controlling) => Held::Controlling,
            Some(InputState::Paused) => Held::Paused,
            Some(InputState::Released) | None => Held::Released,
        }
    }

    /// Sets the system cursor for where the pointer is, when it is over this window's
    /// client area or captured by it.
    fn refresh_cursor(&self) {
        let mut point = POINT::default();
        // SAFETY: plain queries with a point that lives for the calls.
        let is_ours = unsafe {
            GetCursorPos(&mut point).is_ok()
                && WindowFromPoint(point) == self.hwnd
                && ScreenToClient(self.hwnd, &mut point).as_bool()
        };
        let is_captured = self.buttons.borrow().is_any_down();
        if !is_ours && !is_captured {
            return;
        }
        let client = self.client.get();
        let is_in_client = (0..i64::from(client.width)).contains(&i64::from(point.x))
            && (0..i64::from(client.height)).contains(&i64::from(point.y));
        if !is_in_client && !is_captured {
            return;
        }
        let is_over_picture =
            is_captured || matches!(self.hit((point.x, point.y)), Hit::Picture(..));
        let shown = cursor::shown(
            is_over_picture,
            self.held(),
            self.has_cursor_feature.get(),
            self.current_cursor.get(),
        );
        let handle = match shown {
            Shown::Arrow => Some(self.arrow),
            Shown::Hidden => None,
            Shown::Shape(id) => {
                let made = self
                    .cursors
                    .borrow()
                    .get(&id)
                    .and_then(|shaped| shaped.cursor.as_ref().map(Cursor::handle));
                Some(made.unwrap_or(self.arrow))
            }
        };
        // SAFETY: a cursor that lives until another is set: the arrow, or one of the map,
        // which lets go of a cursor only after this ran again.
        unsafe { SetCursor(handle) };
    }

    fn make_cursor(&self, shape: &CursorShape) -> Option<Cursor> {
        // SAFETY: a plain query of this thread's own window.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let pixels = cursor::for_display(
            cursor::Shape {
                width: shape.width,
                height: shape.height,
                hotspot_x: shape.hotspot_x,
                hotspot_y: shape.hotspot_y,
                scale: shape.scale,
                rgba: &shape.rgba,
            },
            dpi,
        )?;
        Cursor::new(&pixels)
    }

    fn cursor_event(&self, event: CursorEvent) {
        match event {
            CursorEvent::Shape { id, shape } => {
                let cursor = self.make_cursor(&shape);
                let replaced = self
                    .cursors
                    .borrow_mut()
                    .insert(id, Shaped { shape, cursor });
                self.current_cursor.set(Some(id));
                // The cursor that was replaced is let go only once another is set.
                self.refresh_cursor();
                drop(replaced);
            }
            CursorEvent::Show { id } => self.current_cursor.set(Some(id)),
            CursorEvent::Default => self.current_cursor.set(None),
            CursorEvent::Forget { id } => {
                if self.current_cursor.get() == Some(id) {
                    self.current_cursor.set(None);
                }
                let forgotten = self.cursors.borrow_mut().remove(&id);
                self.refresh_cursor();
                drop(forgotten);
            }
        }
    }

    /// Makes every cursor again for the display the window is on now.
    fn remake_cursors(&self) {
        let shapes: Vec<(u32, CursorShape)> = self
            .cursors
            .borrow()
            .iter()
            .map(|(id, shaped)| (*id, shaped.shape.clone()))
            .collect();
        let remade = shapes
            .into_iter()
            .map(|(id, shape)| {
                let cursor = self.make_cursor(&shape);
                (id, Shaped { shape, cursor })
            })
            .collect();
        let old = self.cursors.replace(remade);
        self.refresh_cursor();
        drop(old);
    }

    /// The host's cursor is drawn here only while the person chose it and the host sends
    /// shapes.
    fn settle_cursor_policy(&self) {
        let (has_cursor, mode) = self
            .chrome
            .model_snapshot(|model| (model.has_cursor(), model.pointer_mode));
        self.has_cursor_feature
            .set(has_cursor && mode == CursorMode::Local);
    }

    /// The core sends the host a MODE message only when the choice changes; this keeps even
    /// the call to one per change, well below the 64 control signals a second a host takes.
    fn send_cursor_mode(&self, mode: CursorMode) {
        if mode == self.sent_cursor_mode.get() {
            return;
        }
        self.sent_cursor_mode.set(mode);
        if let Some(session) = self.session() {
            session.cursor_mode(mode);
        }
    }

    // What other threads told.

    fn events_arrived(&self) {
        for event in self.inbox.take() {
            // A state may have ended the window: what was told after it is for nobody.
            if self.is_gone.get() {
                return;
            }
            match event {
                Event::State(state) => self.state_changed(state),
                Event::Stats(stats) => self.chrome.with_model(|model| model.stats = Some(*stats)),
                Event::Path(path) => self.chrome.with_model(|model| model.path = Some(path)),
                Event::Clipboard(event) => self.clipboard_event(event),
                Event::Input(input) => {
                    self.input.set(Some(input));
                    self.key_log.event("input", &format!("{input:?}"));
                    self.chrome.with_model(|model| model.input = Some(input));
                    self.host_answered();
                }
                Event::Cursor(event) => self.cursor_event(event),
                Event::PictureSize(size) => self.picture_announced(size),
                Event::DeviceLost => self.device_lost(),
                // The session's own status is read, not the report's: the report may be
                // older than a later one that is already waiting.
                Event::Quality => {
                    if let Some(session) = self.session() {
                        let quality = session.quality();
                        self.chrome
                            .with_model(|model| model.quality = Some(quality));
                    }
                }
                Event::Notice(notice) => self.notice_changed(notice),
                Event::Displays => self.displays_changed(false),
                Event::DisplaySwitched(switch) => self.displays_changed(switch.refused.is_some()),
                Event::SettingsSaved { is_saved } => self
                    .chrome
                    .with_model(|model| model.is_settings_unsaved = !is_saved),
                Event::KeyForgetting(forgetting) => self.key_forgotten(forgetting),
                Event::AppWindow => self.app_window_changed(),
                Event::Audio => self.audio_changed(),
                Event::SoundOutput(word) => self.sound_output_said(word),
                Event::MicState(state) => self.mic_state_changed(state),
                Event::MicAec(generation, decision) => self.mic_aec_decided(generation, decision),
                Event::MicError(generation, error) => self.mic_error_reported(generation, error),
                Event::MicInterrupted(generation) => self.mic_interrupted_reported(generation),
                Event::MicDevices(devices) => self.mic_devices_updated(devices),
                #[cfg(feature = "agent-mcp")]
                Event::AgentChanged => self.agent_changed(),
            }
        }
        if self.is_gone.get() {
            return;
        }
        self.poll_retired_mic();
        self.settle_hook();
        self.refresh_cursor();
        self.refresh_chrome();
        self.arm();
    }

    /// The core shows a poor-connection notice, or withdraws the one it showed.
    fn notice_changed(&self, notice: Option<QualityNotice>) {
        self.notice.set(notice);
        match notice.and_then(toast_text) {
            Some(text) => {
                self.shows_display_toast.set(false);
                self.chrome.show_toast(text.message, text.actions);
            }
            None if self.shows_display_toast.get() => {}
            None => self.chrome.withdraw_toast(),
        }
    }

    /// The host's displays, or what the core says of them, changed: the pill follows the
    /// core's list, and a sentence the person was not shown yet is toasted.
    fn displays_changed(&self, is_refusal: bool) {
        let Some(session) = self.session() else {
            return;
        };
        let list = session.displays();
        self.chrome.with_model(|model| model.displays = Some(list));
        // Before the session presents `told` is the state's sentence, which the card says.
        if self.state.get() != Some(SessionState::Presenting) {
            return;
        }
        let fresh = self
            .display_voice
            .borrow_mut()
            .fresh(session.told(), is_refusal);
        if let Some(sentence) = fresh {
            self.show_display_toast(sentence);
        }
    }

    fn show_display_toast(&self, sentence: String) {
        self.shows_display_toast.set(true);
        self.chrome.show_toast(sentence, Vec::new());
    }

    /// A display or clipboard sentence's toast is gone, closed or expired: the poor-connection
    /// notice the core still holds, which it replaced, shows again.
    fn display_toast_ended(&self) {
        if self.shows_display_toast.replace(false) {
            self.notice_changed(self.notice.get());
        }
    }

    /// One of the toast's actions: the notice's own, which opens the pill with the quality
    /// popover (after Switch to Auto has asked the core), or not showing notices again for
    /// this host.
    fn toast_action(&self, index: usize) {
        let choice = self
            .notice
            .get()
            .and_then(|notice| toast_choice(notice, index));
        self.chrome.withdraw_toast();
        match choice {
            Some(ToastChoice::SwitchToAuto) => {
                let settings = self.chrome.model_snapshot(SessionModel::settings);
                self.apply_quality(switch_to_auto(settings));
                self.chrome.open_popover(Popover::Quality);
            }
            Some(ToastChoice::OpenSettings) => self.chrome.open_popover(Popover::Quality),
            Some(ToastChoice::DontShowForHost) => {
                self.with_session(|session| session.dismiss_notice(NoticeScope::Host));
            }
            None => {}
        }
    }

    /// The person closed the toast: its reason is not raised again in this session.
    fn dismiss_toast(&self) {
        self.chrome.withdraw_toast();
        if self.shows_display_toast.get() {
            self.display_toast_ended();
        } else {
            self.with_session(|session| session.dismiss_notice(NoticeScope::Session));
        }
    }

    /// Asks the core for `settings` and shows them at once. A request the core refuses
    /// (a session that is over) changes nothing.
    fn apply_quality(&self, settings: QualitySettings) {
        let current = self.chrome.model_snapshot(SessionModel::settings);
        if settings == current {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        if session.set_quality(settings).is_ok() {
            self.chrome
                .with_model(|model| model.wanted = Some(settings));
        }
    }

    fn slide(&self, field: QualityField, value: u32) {
        let current = self.chrome.model_snapshot(SessionModel::settings);
        self.apply_quality(field.apply(current, value));
    }

    /// The core is told when the pill shows or hides, and when the quality popover opens or
    /// closes: it shows no notice while either is open.
    fn report_chrome_to_session(&self) {
        let is_open = self.chrome.open_popover_kind() == Some(Popover::Quality);
        let report = self.chrome.take_toolbar_report();
        let Some(session) = self.session() else {
            return;
        };
        if let Some(is_shown) = report {
            session.toolbar_shown(is_shown);
        }
        if self.is_quality_panel_told.replace(is_open) != is_open {
            session.quality_panel(is_open);
        }
    }

    fn clipboard_event(&self, event: ClipboardEvent) {
        match event {
            ClipboardEvent::KeysNotice { notice } => {
                self.show_display_toast(clipboard_notice(notice));
            }
            _ => self.chrome.with_model(|model| model.clipboard.apply(event)),
        }
    }

    fn state_changed(&self, state: SessionState) {
        self.state.set(Some(state));
        self.chrome_state(state);
        if matches!(state, SessionState::Presenting) {
            // A sentence the core said before the session presented is told now.
            self.displays_changed(false);
        }
        let is_first_picture =
            matches!(state, SessionState::Presenting) && !self.has_shown_desktop.replace(true);
        let is_app_stream = self
            .session()
            .is_some_and(|session| session.is_app_stream());
        if opens_fullscreen(self.is_opening_fullscreen, is_app_stream, is_first_picture) {
            self.set_fullscreen(true);
        }
        if let Some(hooks) = self.hooks() {
            hooks.changed();
        }
        if !self.is_over() {
            return;
        }
        // An ended or failed session plays nothing, whatever its sound last said.
        self.stop_mic();
        self.stop_sound();
        self.app_session_over(state);
        // Nothing is sent any more, and the cursor over a card is the arrow.
        self.refresh_cursor();
        // A window that was not asked to close stays, to say why the session is over.
        let step = self.closing.borrow_mut().session_over();
        if step.is_some() {
            self.finish();
        }
    }

    /// The chrome follows the session's state.
    fn chrome_state(&self, state: SessionState) {
        let reported = self.session().and_then(|session| session.told());
        self.chrome
            .set_card_inputs(|inputs| inputs.reported = reported);
        self.chrome.state_changed(state, now_ms());
        self.refresh_chrome();
    }

    /// What is known of the session once its host answered.
    fn host_answered(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let features = session.features();
        let platform = session.host_platform();
        let is_this_device = session.is_this_device();
        let is_swap_offered = session.is_modifier_swap_offered();
        // The core read the saved choice as the session started: its word is what the
        // switch shows.
        let is_clipboard_syncing = session.clipboard_sync();
        self.chrome.with_model(|model| {
            model.features = features;
            model.host_platform = platform;
            model.is_this_device = is_this_device;
            model.is_swap_offered = is_swap_offered;
            model.is_clipboard_syncing = is_clipboard_syncing;
        });
        self.settle_cursor_policy();
        // The host draws its cursor into the video until a shell that shows shapes says
        // otherwise. This one does, from here on: the cursor controller is already listening.
        let (has_cursor, mode) = self
            .chrome
            .model_snapshot(|model| (model.has_cursor(), model.pointer_mode));
        if has_cursor {
            self.send_cursor_mode(mode);
        }
        self.start_sound_if_settled();
    }

    /// The presenter told a picture size, as the key frame of that size arrived and before
    /// it is decoded: the visual is placed for it when `PictureChange` says so, not now.
    fn picture_announced(&self, size: Size) {
        let presented = self.stats().presented;
        let placed = self
            .picture
            .borrow_mut()
            .announced(size, now_ms(), presented);
        if placed.is_some() {
            self.place();
            // One application's window shows once a picture came.
            self.app_window_changed();
        }
    }

    fn device_lost(&self) {
        self.needs_tree_recreate.set(true);
        let (now, presented) = (now_ms(), self.stats().presented);
        self.recovery.borrow_mut().lost(now, presented);
        self.recover(now, presented);
    }

    /// Asks the presenter for a device again when the bounded retry says so.
    fn recover(&self, now_ms: u64, presented: u64) {
        let step = self.recovery.borrow_mut().tick(now_ms, presented);
        if step == Some(RecoveryStep::AskAgain) {
            self.ask_display(true);
        }
        let video = {
            let recovery = self.recovery.borrow();
            if recovery.is_retrying() {
                VideoHealth::Retrying
            } else if recovery.has_given_up() {
                VideoHealth::GaveUp
            } else {
                VideoHealth::Fine
            }
        };
        self.chrome.set_card_inputs(|inputs| inputs.video = video);
    }

    fn is_tree_healthy(&self) -> bool {
        !self.needs_tree_recreate.get()
            && self
                .tree
                .borrow()
                .as_ref()
                .is_some_and(|tree| tree.commit().is_ok())
    }

    /// Recreates the DirectComposition `Tree` (and any presenter attached to it) after a GPU
    /// TDR / device-lost failure so `DeviceRecovery` and `VIDEO_STOPPED` cards paint on a live
    /// composition device.
    fn recreate_composition(&self) -> bool {
        if self.is_gone.get()
            || self.closing.borrow().is_closing()
            || self.is_recreating_tree.replace(true)
        {
            return false;
        }
        let was_hook_installed = self.gate.borrow().is_installed();
        if was_hook_installed {
            self.release_hook();
            self.gate.borrow_mut().suspended();
        }

        // 1. Detach and destroy any presenter bound to the old tree first, keeping `port`
        //    open so a recreated presenter can re-attach to the live session.
        let had_presenter = self.presenter.get().is_some();
        let port = self.port.get();
        if let Some(old) = self.presenter.take() {
            old.display_lost();
            #[cfg(feature = "agent-mcp")]
            let agent = self.agent_port.borrow().clone();
            #[cfg(feature = "agent-mcp")]
            if let Some(agent) = &agent {
                agent.close();
            }
            old.close();
            #[cfg(feature = "agent-mcp")]
            if let Some(agent) = &agent {
                agent.wait_idle();
            }
            if !port.is_null() {
                // SAFETY: detaches the old sink before destroying it while retaining `port`.
                unsafe { rdx_viewer_session_detach_frame_sink(port) };
            }
            old.destroy();
        }

        // 2. Release chrome visuals and drop the old DirectComposition target before creating
        //    a replacement target on the same HWND.
        self.chrome.reset_surfaces();
        self.tree.replace(None);

        let new_tree = match Tree::new(self.hwnd) {
            Ok(tree) => tree,
            Err(error) => {
                debug_line(
                    "composition",
                    &format!(
                        "tree recreation failed: {} ({:#010X})",
                        error.message(),
                        error.code().0
                    ),
                );
                self.needs_tree_recreate.set(true);
                self.is_recreating_tree.set(false);
                if was_hook_installed {
                    self.settle_hook();
                }
                return false;
            }
        };

        // 3. Re-open and re-attach the presenter on the fresh tree when a session was active.
        if had_presenter || !port.is_null() {
            match Presenter::open(self.hwnd, &new_tree, &self.inbox) {
                Ok(fresh) => {
                    let mut attached = true;
                    if !port.is_null() {
                        let sink = fresh.sink();
                        // SAFETY: the session's live port and freshly opened sink.
                        let status = unsafe { rdx_viewer_session_attach_frame_sink(port, &sink) };
                        if status != 0 {
                            debug_line(
                                "composition",
                                &format!("presenter re-attach refused ({status})"),
                            );
                            fresh.close();
                            fresh.destroy();
                            attached = false;
                        }
                    }
                    if attached {
                        self.presenter.set(Some(fresh));
                        #[cfg(feature = "agent-mcp")]
                        if let Some(agent) = self.agent_port.borrow().as_ref() {
                            agent.reopen(fresh);
                        }
                    }
                }
                Err(error) => {
                    debug_line(
                        "composition",
                        &format!(
                            "presenter recreation failed at {} ({})",
                            error.step, error.status
                        ),
                    );
                }
            }
        }

        self.tree.replace(Some(new_tree));
        self.needs_tree_recreate.set(false);
        self.place();
        self.is_recreating_tree.set(false);
        if was_hook_installed {
            self.settle_hook();
        }
        true
    }

    /// `rdx_presenter_windows_display_changed`. With `moved` it asks for a device and can
    /// block this thread for long. The hook runs on its own thread and survives that, but it
    /// is taken away first, with raw input given back as outside the hook's time, and settled
    /// again afterwards, so that the keys of that time are not all swallowed to wait in this
    /// window's queue.
    fn ask_display(&self, is_moved: bool) {
        let needs_recreate = !self.is_tree_healthy()
            || (is_moved && self.presenter.get().is_none() && !self.port.get().is_null());
        if is_moved && needs_recreate {
            self.recreate_composition();
            return;
        }
        let Some(presenter) = self.presenter.get() else {
            return;
        };
        if is_moved && self.gate.borrow().is_installed() {
            self.release_hook();
            self.gate.borrow_mut().suspended();
        }
        presenter.display_changed(is_moved);
        if is_moved {
            self.settle_hook();
        }
    }

    fn tick(&self) {
        let (now, presented) = (now_ms(), self.stats().presented);
        let settled = self.picture.borrow_mut().settle(now, presented);
        if settled.is_some() {
            self.place();
        }
        self.recover(now, presented);
        self.poll_retired_mic();
        let step = self.closing.borrow_mut().tick(now);
        if let Some(CloseStep::Finish { is_timed_out }) = step {
            self.is_timed_out.set(is_timed_out);
            self.finish();
            return;
        }
        self.refresh_chrome();
        self.arm();
    }

    /// Runs the timer while something is waited for, and stops it otherwise.
    fn arm(&self) {
        let (has_retired_mic, wants_mic) = {
            let mic = self.mic.borrow();
            (mic.has_retired(), mic.is_wanted())
        };
        let is_settling = self.picture.borrow().is_pending() || (has_retired_mic && wants_mic);
        let is_watching = self.recovery.borrow().is_watching()
            || self.closing.borrow().is_waiting()
            || has_retired_mic;
        let period = if is_settling {
            Some(SETTLE_PERIOD_MS)
        } else {
            is_watching.then_some(WATCH_PERIOD_MS)
        };
        if self.timer.replace(period) == period {
            return;
        }
        // SAFETY: a timer of this thread's own window.
        unsafe {
            match period {
                Some(period) => {
                    SetTimer(Some(self.hwnd), TIMER, period, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), TIMER);
                }
            }
        }
    }

    // The chrome.

    /// The one clock of the chrome: the pill's machine, the toast, the card's reason and the
    /// fades follow it.
    fn chrome_tick(&self) {
        self.poll_mic_level();
        let now = now_ms();
        let ticked = self.chrome.tick(now, is_mouse_pressed());
        if self.shows_display_toast.get() && !self.chrome.is_toast_active() {
            self.display_toast_ended();
        }
        self.report_chrome_to_session();
        if ticked.is_err() && !self.is_recreating_tree.get() && !self.is_tree_healthy() {
            self.needs_tree_recreate.set(true);
            if self.recreate_composition() {
                self.repaint_chrome(now);
            }
        }
        // A clock that failed runs on: the next tick may work.
        let period = self.chrome_outcome("tick", ticked).unwrap_or(Some(TICK_MS));
        if self.chrome_timer.replace(period) == period {
            return;
        }
        if let Some(period) = period {
            // SAFETY: a timer of this thread's own window, set again with its new period.
            unsafe { SetTimer(Some(self.hwnd), CHROME_TIMER, period, None) };
        } else {
            // SAFETY: stops this thread's own window's timer: nothing animates or is due.
            let _ = unsafe { KillTimer(Some(self.hwnd), CHROME_TIMER) };
        }
    }

    /// Starts the chrome's clock again when something of the window made it due. Run after
    /// each message, so a pointer, a key or a state that arrived is seen whatever it was.
    fn wake_chrome(&self) {
        if self.is_gone.get() || self.chrome_timer.get().is_some() {
            return;
        }
        if self.chrome.wants_tick(now_ms()) {
            self.chrome_timer.set(Some(TICK_MS));
            // SAFETY: a timer of this thread's own window.
            unsafe { SetTimer(Some(self.hwnd), CHROME_TIMER, TICK_MS, None) };
        }
    }

    fn repaint_chrome(&self, now: u64) {
        if self.tree.borrow().is_none()
            && !self.is_recreating_tree.get()
            && !self.recovery.borrow().is_retrying()
        {
            self.recreate_composition();
        }
        let painted = {
            let tree = self.tree.borrow();
            match tree.as_ref() {
                Some(tree) => self.chrome.repaint(tree.surfaces(), now),
                None => return,
            }
        };
        if painted.is_err() && !self.is_recreating_tree.get() {
            let commit_failed = self
                .tree
                .borrow()
                .as_ref()
                .is_none_or(|tree| tree.commit().is_err());
            if commit_failed {
                self.needs_tree_recreate.set(true);
                if self.recreate_composition() {
                    let retried = {
                        let tree = self.tree.borrow();
                        tree.as_ref()
                            .map(|tree| self.chrome.repaint(tree.surfaces(), now))
                    };
                    if let Some(retried) = retried {
                        self.chrome_outcome("repaint", retried);
                        return;
                    }
                }
            }
        }
        self.chrome_outcome("repaint", painted);
    }

    /// Makes the chrome what the model says now.
    fn refresh_chrome(&self) {
        let now = now_ms();
        let refreshed = self.chrome.refresh(now);
        self.chrome_outcome("refresh", refreshed);
        self.sync_keyboard();
        self.settle_hook();
        // What was built is drawn at once, rather than at the next paint message.
        self.repaint_chrome(now);
        self.report_chrome_to_session();
        self.app_tab_follow();
    }

    /// What a step of the chrome came to, with a failure written to the log: once, until it
    /// changes or the step works, since the chrome runs many times a second.
    fn chrome_outcome<T>(
        &self,
        step: &'static str,
        outcome: windows::core::Result<T>,
    ) -> Option<T> {
        let failure = outcome.as_ref().err().map(|error| error.code().0);
        let is_written = self
            .chrome_failures
            .borrow_mut()
            .should_write(step, failure);
        match outcome {
            Ok(value) => Some(value),
            Err(error) => {
                if is_written {
                    let code = error.code().0;
                    debug_line(
                        "chrome",
                        &format!("{step} failed: {} ({code:#010X})", error.message()),
                    );
                }
                None
            }
        }
    }

    fn run_commands(&self, commands: Vec<Command>) {
        if commands.is_empty() {
            return;
        }
        let now = now_ms();
        for command in commands {
            match command {
                Command::Row(action) => self.row_action(action),
                Command::Slide(field, value) => self.slide(field, value),
                Command::Volume(percent) => self.set_volume(percent),
                Command::Card(action) => self.card_action(action),
                Command::ToggleFullscreen => self.set_fullscreen(!self.is_fullscreen()),
                Command::Disconnect => self.close_requested(),
                Command::AgentControl => self.agent_control(),
                Command::CopyDiagnostics => self.copy_diagnostics(),
                Command::DismissToast => self.dismiss_toast(),
                Command::ToastAction(index) => self.toast_action(index),
                Command::PopoverChanged(is_open) => {
                    if is_open && self.chrome.open_popover_kind() == Some(Popover::Microphone) {
                        self.refresh_mic_devices_async();
                    }
                }
                Command::LeavePill => self.leave_pill(),
                Command::PeekPill => self.chrome.menu_command_ran(now),
                // The refresh below stands the anchor and the pill where the machine says.
                Command::AnchorMoved => {}
                Command::AnchorPlaced(fraction) => {
                    self.persist(SettingsChange::PillAnchor(saved_anchor(fraction)));
                }
            }
            // A command that closed the window leaves nothing to draw or commit.
            if self.is_gone.get() {
                return;
            }
        }
        self.chrome
            .set_popover_open(self.chrome.is_popover_open(), now);
        self.refresh_chrome();
    }

    fn row_action(&self, action: RowAction) {
        match action {
            RowAction::None => {}
            RowAction::SetSwap(is_on) => {
                self.chrome.with_model(|model| model.is_swap_on = is_on);
                if let Some(session) = self.session() {
                    session.set_modifier_swap(is_on);
                }
                self.persist(SettingsChange::ModifierSwap(is_on));
            }
            RowAction::SetPointer(mode) => {
                self.chrome.with_model(|model| model.pointer_mode = mode);
                self.send_cursor_mode(mode);
                self.settle_cursor_policy();
                self.refresh_cursor();
                self.persist(SettingsChange::CursorMode(mode));
            }
            RowAction::SendKeys(index) => {
                let host = self.chrome.model_snapshot(|model| model.host_kind());
                if let Some(item) = send_keys::items(host).get(index) {
                    self.mark_local_input();
                    self.send(&send_keys::events(&item.chord), true);
                }
            }
            RowAction::SetLatched(modifier, is_on) => {
                self.latch.borrow_mut().set(modifier, is_on);
                self.sync_latched();
            }
            RowAction::SetClipboardSync(is_on) => {
                self.with_session(|session| session.set_clipboard_sync(is_on));
                self.chrome
                    .with_model(|model| model.is_clipboard_syncing = is_on);
                self.persist(SettingsChange::ClipboardSync(is_on));
            }
            RowAction::ClipboardCancel => self.with_session(ViewerSession::clipboard_cancel),
            RowAction::ClipboardAllowAccess => {
                self.with_session(ViewerSession::clipboard_request_access);
            }
            RowAction::SetMediaInsideTailscale(is_on) => {
                // For the next connection: the session in hand keeps the route it was
                // started with.
                self.chrome
                    .with_model(|model| model.is_media_inside_tailscale = is_on);
                self.persist(SettingsChange::MediaInsideTailscale(is_on));
            }
            RowAction::SetStatistics(is_on) => {
                self.chrome
                    .with_model(|model| model.is_showing_statistics = is_on);
                self.persist(SettingsChange::ShowStatistics(is_on));
            }
            RowAction::SetQuality(settings) => self.apply_quality(settings),
            // A slider's value arrives with the kit's signal, as `Command::Slide`.
            RowAction::Slide(_) => {}
            RowAction::SetMuted(is_muted) => self.set_muted(is_muted),
            // Its value arrives with the kit's signal, as `Command::Volume`.
            RowAction::SlideVolume => {}
            RowAction::SetMicEnabled(enabled) => self.set_mic_enabled(enabled),
            RowAction::SetMicMode(mode) => self.set_mic_mode(mode),
            RowAction::SelectMicDevice(device_id) => self.select_mic_device(device_id),
            RowAction::SetMicNoiseSuppression(enabled) => {
                self.with_session(|session| session.set_mic_noise_suppression(enabled));
                self.chrome
                    .with_model(|model| model.mic_noise_suppression = enabled);
                self.persist(SettingsChange::MicNoiseSuppression(enabled));
            }
            RowAction::SelectDisplay(id) => self.select_display(id),
            // For the next session: the one in hand keeps what it was started with.
            RowAction::SetFrameRateCap(cap) => {
                self.chrome.with_model(|model| model.frame_rate_cap = cap);
                self.persist(SettingsChange::FrameRateCap(cap));
            }
            RowAction::SetCodec(codec) => {
                self.chrome.with_model(|model| model.codec = codec);
                self.persist(SettingsChange::Codec(codec));
            }
            RowAction::SetScaleMode(mode) => {
                self.chrome.with_model(|model| model.scale_mode = mode);
                self.place();
            }
        }
    }

    fn with_session(&self, call: impl FnOnce(&ViewerSession)) {
        if let Some(session) = self.session() {
            call(&session);
        }
    }

    fn card_action(&self, action: CardAction) {
        match action {
            CardAction::Cancel | CardAction::Close => self.close_requested(),
            CardAction::TryAgain => self.start_again(),
            CardAction::ForgetHostKey => self.forget_host_key(),
        }
    }

    fn start_again(&self) {
        if let (Some(hooks), Some(shell)) = (self.hooks(), self.me()) {
            hooks.retry(&shell);
        }
    }

    /// Clears the saved key that refused the session's host, off this thread: the call may
    /// wait while another change of the file ends. What it came to arrives as an event, and
    /// the card then says it and offers Try Again, or the button again. A press while one runs
    /// starts no second.
    fn forget_host_key(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if self.is_forgetting_key.replace(true) {
            return;
        }
        let inbox = Arc::clone(&self.inbox);
        let forget = move || inbox.push(Event::KeyForgetting(session.forget_host_key()));
        let started = std::thread::Builder::new()
            .name("rdx-forget-key".into())
            .spawn(forget);
        if started.is_err() {
            self.is_forgetting_key.set(false);
        }
    }

    /// What clearing the host's saved key came to, for the card of the failure it was asked
    /// for: a state that followed it has a card of its own.
    fn key_forgotten(&self, forgetting: HostKeyForgetting) {
        self.is_forgetting_key.set(false);
        let is_key_refusal = matches!(
            self.state.get(),
            Some(SessionState::Failed {
                reason: FailReason::HostKeyMismatch | FailReason::HostKeysUnreadable
            })
        );
        if is_key_refusal {
            self.chrome
                .set_card_inputs(|inputs| inputs.forgetting = Some(forgetting));
        }
    }

    /// This window as the registry holds it.
    fn me(&self) -> Option<Rc<Shell>> {
        SHELLS.with(|shells| shells.borrow().get(&(self.hwnd.0 as isize)).cloned())
    }

    fn copy_diagnostics(&self) {
        let Some(text) = self.session().map(|session| session.diagnostics()) else {
            return;
        };
        if !text.is_empty() && text_clipboard::set_text(self.hwnd, &text) {
            self.chrome.mark_diagnostics_copied(now_ms());
        }
    }

    /// Saves a choice, off this thread. A window with nowhere to save it keeps it for its
    /// own life.
    fn persist(&self, change: SettingsChange) {
        if let Some(root) = &self.settings_root {
            writer::persist(root, change, Arc::clone(&self.inbox));
        }
    }

    // The window and its display.

    /// Fits the picture into the client area as it is now. One application's window has the
    /// picture's shape, which fills it.
    fn place(&self) {
        let Some(picture) = self.picture.borrow().placed() else {
            return;
        };
        let client = self.client.get();
        let placement = if self.is_app_look() {
            fill(client, picture)
        } else {
            let mode = self.chrome.model_snapshot(|model| model.scale_mode);
            crate::window::layout::place_for_mode(client, picture, mode)
        };
        let Some(placement) = placement else {
            return;
        };
        self.placement.set(Some(placement));
        let place_err = self
            .tree
            .borrow()
            .as_ref()
            .and_then(|tree| tree.place(placement).err());
        if let Some(error) = place_err {
            debug_line(
                "composition",
                &format!(
                    "place commit failed: {} ({:#010X})",
                    error.message(),
                    error.code().0
                ),
            );
            self.needs_tree_recreate.set(true);
            if !self.is_recreating_tree.get() {
                self.device_lost();
            }
        }
        // SAFETY: a plain query of this thread's own window.
        let scale = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.0;
        let vis_x0 = placement.x.max(0.0);
        let vis_y0 = placement.y.max(0.0);
        let vis_x1 = (placement.x + placement.width).min(client.width as f32);
        let vis_y1 = (placement.y + placement.height).min(client.height as f32);
        self.chrome.picture_placed(rdx_app_windows::kit::Rect::new(
            vis_x0 / scale,
            vis_y0 / scale,
            (vis_x1 - vis_x0).max(0.0) / scale,
            (vis_y1 - vis_y0).max(0.0) / scale,
        ));
    }

    fn send_viewport(&self) {
        if let (Some(session), Some((width, height))) =
            (self.session(), viewport(self.client.get()))
        {
            session.viewport(width, height);
        }
    }

    fn resized(&self, is_minimised: bool) {
        self.is_minimised.set(is_minimised);
        let mut client = RECT::default();
        // SAFETY: a rectangle that lives for the call, and this thread's own window.
        let is_read = unsafe { GetClientRect(self.hwnd, &mut client) }.is_ok();
        if is_read && !is_minimised {
            let size = Size {
                width: u32::try_from(client.right - client.left).unwrap_or(0),
                height: u32::try_from(client.bottom - client.top).unwrap_or(0),
            };
            self.client.set(size);
            self.resize_generation
                .set(self.resize_generation.get().wrapping_add(1));
            self.place();
            self.send_viewport();
            self.app_resized(size);
            let picture = self.placement().map(|placement| {
                let scale = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.0;
                rdx_app_windows::kit::Rect::new(
                    placement.x / scale,
                    placement.y / scale,
                    placement.width / scale,
                    placement.height / scale,
                )
            });
            let resized = self.chrome.resized(
                (
                    i32::try_from(size.width).unwrap_or(0),
                    i32::try_from(size.height).unwrap_or(0),
                ),
                picture,
                now_ms(),
            );
            self.chrome_outcome("resize", resized);
            self.refresh_chrome();
        }
        self.settle_hook();
    }

    fn display(&self, event: DisplayEvent) {
        self.ask_display(is_moved(event));
    }

    fn moved(&self) {
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        let is_other = self.monitor.borrow_mut().seen(monitor.0 as isize);
        if is_other {
            self.display(DisplayEvent::MonitorChanged);
        }
        self.app_tab_follow();
    }

    fn display_reconfigured(&self) {
        self.display(DisplayEvent::DisplayReconfigured);
        if self.is_fullscreen() {
            self.cover_monitor();
        }
    }

    fn dpi_changed(&self, wparam: WPARAM, lparam: LPARAM) {
        let dpi = u32::from(wparam.0 as u16);
        let before_resize = self.resize_generation.get();
        let suggested = unsafe { *(lparam.0 as *const RECT) };
        let apply_suggested = || {
            let _ = unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
        };
        if self.is_fullscreen() {
            let client = self.client.get();
            let rescaled = self.chrome.scale_changed(
                dpi,
                (
                    i32::try_from(client.width).unwrap_or(0),
                    i32::try_from(client.height).unwrap_or(0),
                ),
                now_ms(),
            );
            self.chrome_outcome("scale", rescaled);
            self.place();
            self.repaint_chrome(now_ms());
        } else {
            self.chrome.set_scale(dpi);
            if self.is_app_look() {
                self.app_rescaled(apply_suggested);
            } else {
                apply_suggested();
            }
            if self.resize_generation.get() == before_resize {
                let client = self.client.get();
                let rescaled = self.chrome.scale_changed(
                    dpi,
                    (
                        i32::try_from(client.width).unwrap_or(0),
                        i32::try_from(client.height).unwrap_or(0),
                    ),
                    now_ms(),
                );
                self.chrome_outcome("scale", rescaled);
                self.place();
                self.repaint_chrome(now_ms());
            }
        }
        self.remake_cursors();
        self.display(DisplayEvent::DpiChanged);
    }

    /// Makes the window cover the monitor it is on.
    fn cover_monitor(&self) {
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: a struct that says its size and lives for the call; this thread's window.
        let is_known = unsafe {
            GetMonitorInfoW(
                MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
        }
        .as_bool();
        if !is_known {
            return;
        }
        let area = monitor.rcMonitor;
        // SAFETY: this thread's own window.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            )
        };
    }

    /// Fullscreen is where the low-level hook may be held. The pill has the control, the
    /// window's system menu the same command, and the fullscreen chord (F with the session's
    /// shortcut keys) switches it.
    fn set_fullscreen(&self, is_on: bool) {
        // One application's window has none: it has the application's size.
        if is_on == self.is_fullscreen() || (is_on && self.is_app_look()) {
            return;
        }
        if is_on {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // SAFETY: this thread's own window, and a struct that says its size.
            let style = unsafe {
                if GetWindowPlacement(self.hwnd, &mut placement).is_err() {
                    return;
                }
                GetWindowLongPtrW(self.hwnd, GWL_STYLE)
            };
            self.restore.set(Some(Restore { style, placement }));
            let bare = style & !((WS_CAPTION | WS_THICKFRAME).0 as isize);
            // SAFETY: this thread's own window.
            unsafe { SetWindowLongPtrW(self.hwnd, GWL_STYLE, bare) };
            self.cover_monitor();
        } else if let Some(restore) = self.restore.take() {
            // SAFETY: this thread's own window, and the placement it had.
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, restore.style);
                let _ = SetWindowPlacement(self.hwnd, &restore.placement);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
        }
        let check = if is_on { MF_CHECKED } else { MF_UNCHECKED };
        let text = fullscreen_text();
        // SAFETY: the window's own system menu, and a string that lives for the call.
        unsafe {
            let menu = GetSystemMenu(self.hwnd, false);
            let _ = ModifyMenuW(
                menu,
                COMMAND_FULLSCREEN as u32,
                MF_BYCOMMAND | MF_STRING | check,
                COMMAND_FULLSCREEN,
                &text,
            );
        }
        self.chrome.with_model(|model| model.is_fullscreen = is_on);
        self.key_log
            .event("fullscreen", if is_on { "on" } else { "off" });
        // A command of the menu or the pill peeks the pill, as a menu command does.
        self.chrome.menu_command_ran(now_ms());
        self.refresh_chrome();
        if is_on {
            self.take_input_for_fullscreen();
        }
        self.settle_hook();
    }

    /// Going fullscreen takes all keystrokes: the view takes input as a click in the picture
    /// would, and the keyboard leaves the pill, whose Fullscreen button may have had it.
    /// Leaving fullscreen does not give input up.
    fn take_input_for_fullscreen(&self) {
        let is_presenting = self.state.get() == Some(SessionState::Presenting) && self.is_live();
        let is_taken = self
            .focus
            .borrow_mut()
            .fullscreen_entered(is_presenting, self.has_focus.get());
        if is_taken {
            self.chrome.escape();
            self.repaint_chrome(now_ms());
            self.sync_keyboard();
            self.focus_view(true);
        }
    }

    // The end.

    fn close_requested(&self) {
        let has_session = self.session.borrow().is_some();
        let steps = self
            .closing
            .borrow_mut()
            .request(now_ms(), has_session, self.is_over());
        for step in steps {
            match step {
                CloseStep::EndSession => self.end_session(),
                CloseStep::Finish { is_timed_out } => {
                    self.is_timed_out.set(is_timed_out);
                    self.finish();
                    return;
                }
            }
        }
        self.arm();
    }

    /// Gives input up and asks the core to end the session. The window goes once the core
    /// said that it is over, or after the bound.
    fn end_session(&self) {
        self.settle_hook();
        if self.buttons.borrow().is_any_down() {
            // SAFETY: lets go of the capture this window took.
            let _ = unsafe { ReleaseCapture() };
        }
        if let Some(session) = self.session() {
            session.focus(false);
            session.close();
        }
    }

    /// The person is logging off or the computer shuts down: the session is asked to end, so
    /// the host hears of it rather than waiting for a timeout.
    fn session_ends_with_the_user(&self) {
        remove_hook_for(self.hwnd);
        let _ = unregister_raw_keyboard_for(self.hwnd);
        if let Some(session) = self.session() {
            session.focus(false);
            session.close();
        }
        if let Some(hooks) = self.hooks() {
            hooks.quit();
        }
    }

    /// Closes the presenter. The headed agent's port is shut first, so that no grab starts on
    /// it, and a grab that waited, which the close ended, is over before the presenter can be
    /// destroyed. No borrow is held across the close.
    fn close_presenter(&self, presenter: Presenter) {
        #[cfg(feature = "agent-mcp")]
        let port = self.agent_port.borrow_mut().take();
        #[cfg(feature = "agent-mcp")]
        if let Some(port) = &port {
            port.close();
        }
        presenter.close();
        #[cfg(feature = "agent-mcp")]
        if let Some(port) = &port {
            port.wait_idle();
        }
    }

    /// Lets go of the presenter and the session's handle in the order the frame sink's
    /// header gives. No borrow is held: the presenter's `close` waits for its threads.
    fn take_down(&self, is_window_gone: bool) {
        self.stop_mic();
        self.stop_sound();
        let presenter = self.presenter.take();
        let port = self.port.replace(null_mut());
        let parts = Parts {
            has_presenter: presenter.is_some(),
            has_port: !port.is_null(),
            is_window_gone,
        };
        for step in teardown(parts) {
            match (step, presenter) {
                (Step::DisplayLost, Some(presenter)) => presenter.display_lost(),
                (Step::ClosePresenter, Some(presenter)) => self.close_presenter(presenter),
                (Step::DestroyPresenter, Some(presenter)) => presenter.destroy(),
                // SAFETY: the handle this window took from its session, detached once.
                (Step::DetachSink, _) => unsafe { rdx_viewer_session_detach_frame_sink(port) },
                (Step::ReleasePort, _) => {
                    let _ = rdx_viewer_session_release_presenter_port(port);
                }
                (_, None) => {}
            }
        }
        let session = self.session.borrow_mut().take();
        drop(session);
    }

    /// Takes everything down and destroys the window. The window is hidden first: letting
    /// go of the presenter waits for its threads, for seconds, on this thread.
    pub fn finish(&self) {
        remove_hook_for(self.hwnd);
        let _ = unregister_raw_keyboard_for(self.hwnd);
        restore_raw_input_to_focused(Some(self.hwnd));
        // SAFETY: this thread's own window.
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        // A session whose presenter could not be attached was never asked to end. Asking
        // again is nothing to one that was, and returns at once.
        if let Some(session) = self.session() {
            session.close();
        }
        self.take_down(false);
        self.inbox.shut();
        // SAFETY: this thread's own window.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }

    /// The window is gone, by `finish` or by any other way.
    fn destroyed(&self) {
        self.is_gone.set(true);
        self.inbox.shut();
        remove_hook_for(self.hwnd);
        let _ = unregister_raw_keyboard_for(self.hwnd);
        self.key_log.close();
        self.app_window_gone();
        self.caption_gone();
        if let Some(session) = self.session() {
            session.close();
        }
        self.take_down(true);
        // SAFETY: this thread's own window; the arrow outlives every cursor made.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER);
            let _ = KillTimer(Some(self.hwnd), CHROME_TIMER);
            let _ = KillTimer(Some(self.hwnd), APP_TIMER);
            SetCursor(Some(self.arrow));
        }
        let cursors = self.cursors.take();
        drop(cursors);
        let closed = Closed {
            owner_window: self.ties.owner_window.filter(|_| !self.is_replaced.get()),
            is_timed_out: self.is_timed_out.get(),
        };
        // The window procedure holds its own reference for the rest of this message, so the
        // shell is not dropped under it; the app counts the windows that are left.
        forget_window(self.hwnd.0 as isize);
        if SHELLS.with(|shells| shells.borrow().is_empty()) {
            let _ = unregister_raw_keyboard();
            let _ = unregister_raw_mouse();
        } else {
            restore_raw_input_to_focused(Some(self.hwnd));
        }
        match self.hooks() {
            Some(hooks) => hooks.closed(closed),
            // A window with no app around it is the whole program: its end ends the loop.
            // SAFETY: ends this thread's message loop.
            None => unsafe { PostQuitMessage(0) },
        }
    }

    /// The name the person gave the host.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Restores process-wide raw keyboard and mouse registration to any remaining focused session
/// window that is not holding `WH_KEYBOARD_LL`, e.g. after another window releases the hook
/// or closes.
fn restore_raw_input_to_focused(excluding: Option<HWND>) {
    let focused = SHELLS.with(|shells| {
        shells
            .borrow()
            .values()
            .find(|shell| {
                Some(shell.hwnd) != excluding
                    && !shell.is_gone.get()
                    && shell.has_focus.get()
                    && !shell.gate.borrow().is_installed()
            })
            .cloned()
    });
    if let Some(shell) = focused {
        if can_register_raw_keyboard(shell.hwnd) {
            let retaken = register_raw_keyboard(shell.hwnd);
            shell
                .key_log
                .raw_registration(retaken.map_err(|error| error.code().0));
        }
        let _ = register_raw_mouse(shell.hwnd);
    }
}

/// Every window of this thread, for an app that closes them all.
pub fn all() -> Vec<Rc<Shell>> {
    SHELLS.with(|shells| shells.borrow().values().cloned().collect())
}

/// The window of a handle, if it is one of this thread's.
pub fn of(handle: isize) -> Option<Rc<Shell>> {
    SHELLS.with(|shells| shells.borrow().get(&handle).cloned())
}

/// Lets go of a window that was destroyed, on the thread that made its composition objects.
pub fn forget_window(handle: isize) {
    let shell = SHELLS.with(|shells| shells.borrow_mut().remove(&handle));
    drop(shell);
}

/// Lets go of this thread's windows once its message loop ended, on the thread that made
/// their composition objects.
pub fn forget() {
    let shells = SHELLS.with(|shells| std::mem::take(&mut *shells.borrow_mut()));
    drop(shells);
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let shell = of(hwnd.0 as isize);
    if let Some(shell) = shell {
        let handled = catch_unwind(AssertUnwindSafe(|| {
            let answer = shell.message(msg, wparam, lparam);
            shell.wake_chrome();
            answer
        }));
        match handled {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(_) => {
                // A panic must not cross into the system, and must not leave the hook: the
                // window's state cannot be trusted any more, so the process ends here.
                remove_hook_for(hwnd);
                std::process::exit(101);
            }
        }
    }
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::PointerDedupe;

    /// Consecutive identical wire coordinates from raw mouse `WM_INPUT` followed by coalesced
    /// `WM_MOUSEMOVE` are deduplicated, while moving to another point or revisiting after a
    /// move or reset (`clear`) is forwarded.
    #[test]
    fn pointer_dedupe_suppresses_consecutive_duplicates_and_resets_on_clear() {
        let dedupe = PointerDedupe::default();
        assert!(dedupe.accept((1000, 2000)));
        assert!(!dedupe.accept((1000, 2000)));
        assert!(dedupe.accept((1001, 2000)));
        assert!(!dedupe.accept((1001, 2000)));
        assert!(dedupe.accept((1000, 2000)));

        dedupe.clear();
        assert!(dedupe.accept((1000, 2000)));
        assert!(!dedupe.accept((1000, 2000)));
    }
}
