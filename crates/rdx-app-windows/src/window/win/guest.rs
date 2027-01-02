//!
//! The tree is the session window's ([`Tree`]): the presenter's visual, and above it on the
//! chrome's visual the JPEG picture ([`picture`]) and over that the card, which says that the
//! session is connecting until its first picture shows (the session window's words, where the
//! macOS window has a spinner) and how the session ended at its end. The JPEG picture is made
//! transparent while the video is the picture ([`video`]), so the video shows only then. The
//! video's visual stands outside the client area until a frame of the current attempt is
//! decoded, and under the opaque JPEG picture from then until the video is the picture, so
//! what the presenter's surface keeps of an earlier attempt never shows. The last video frame
//! stays under the card.
//!
//! Everything here runs on the UI thread. The core's events and the presenter's come in by
//! [`mailbox`] and the presenter's own inbox; nothing of the window is touched on their
//! threads. No borrow of a cell is held across a call that sends the window a message
//! (`SetCapture`, `ReleaseCapture`, `ShowWindow`, `DestroyWindow`) or that waits (the
//! presenter's `close`).

mod mailbox;
mod picture;
mod quality;
mod video;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::{Arc, Once};

use rdx_app_windows::kit::win::{app_icon, backdrop, Host};
use rdx_app_windows::kit::{ControlId, KitEvent, Rect, Signal, Variant, SHADOW_REACH};
use rdx_viewer_core::facade::{
    card_title, guest_reconnecting_sentence, remote_desktop_of, window_title, AudioOutputState,
    GuestError, GuestSession, GuestState, MicInputError, QualityAvailability, QualitySettings,
    SessionState,
};
use rdx_viewer_core::frame_sink::{
    now_us, rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, RdxViewerSession,
};
use windows::core::{w, Error, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateSolidBrush, InvalidateRect, MonitorFromWindow, ValidateRect,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
    GetForegroundWindow, GetSystemMenu, GetSystemMetrics, KillTimer, LoadCursorW, ModifyMenuW,
    RegisterClassExW, SetTimer, SetWindowPos, ShowWindow, CW_USEDEFAULT, IDC_ARROW, MF_BYCOMMAND,
    MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MINMAXINFO,
    SM_CXICON, SM_CXSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    WINDOW_EX_STYLE, WM_APP, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_GETMINMAXINFO, WM_GETOBJECT, WM_INITMENUPOPUP, WM_KILLFOCUS,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETFOCUS,
    WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOLORCHANGE, WM_SYSCOMMAND, WM_THEMECHANGED, WM_TIMER,
    WM_UNINITMENUPOPUP, WM_WINDOWPOSCHANGED, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use zeroize::Zeroizing;

use self::mailbox::{guest_mic_state, Mailbox, MicReports, Reports, SoundReports, WM_GUEST_EVENTS};
use self::picture::PictureVisual;
use self::quality::QualityMenu;
use self::video::{OwnedWatch, Watch};
use super::bridge::{debug_line, Event, Inbox, WM_SHELL_EVENTS};
use super::composition::Tree;
use super::mic::MicCapture;
use super::presenter::Presenter;
use super::sound::{output_state, ActiveRenderEndpoint, SoundOutput};
use crate::chrome::model::{CardContent, PillItem, PillKind};
use crate::chrome::win::parts::{self, Built, Env, PillBuilt, PillPlace, Target, Targets};
use crate::chrome::win::session::{prefers_reduced_motion, ANIMATING_TICK_MS};
use crate::chrome::win::surface::{PartVisual, Renderer};
use crate::chrome::words::{MICROPHONE, MIC_NOISE_SUPPRESSION, MUTE};
use crate::window::display::{DeviceRecovery, MonitorTrack, RecoveryStep};
use crate::window::guest::{
    Card, GuestMicState, GuestMicStep, GuestMicWatch, MuteSwitch, PictureLayout, PointerGesture,
    PointerSend, Shown, SoundState, SoundStep, SoundWatch, Update,
};
use crate::window::layout::{content_size, fit, Size};
use crate::window::lifecycle::{teardown, CloseStep, Closing, Parts, Step};
use crate::window::mic::{mic_dot_pulse_alpha, AecDecision, MIC_INDICATOR_SIZE};
use crate::window::sound::OutputWord;

/// The window's class.
const CLASS: PCWSTR = w!("RdxGuestWindow");
/// What shows where no picture does, as the session window's: `#0B0C0E`.
const BACKGROUND: COLORREF = COLORREF(0x000E_0C0B);
/// The content size a guest window opens with, and the least it is made, in points: the
/// macOS window's.
const CONTENT: (u32, u32) = (960, 600);
const LEAST_CONTENT: (u32, u32) = (320, 200);
const TIMER: usize = 1;
/// The timer that makes a decoded video the picture once the bound after its attempt's first
/// decode passed with no present reported (`DECODED_SHOWN_MS`). One shot: it is killed as it
/// fires and set again for the next time the watch gives.
const VIDEO_TIMER: usize = 2;
/// How often the timer looks while a closing session or a lost device is waited for.
const WATCH_PERIOD_MS: u32 = 100;
/// The system menu's command for muting the guest's sound. Below the system's own, with
/// the low four bits clear, as `WM_SYSCOMMAND` requires (the session window's rule for its
/// own fullscreen command).
const COMMAND_MUTE: usize = 0x0010;
/// The system menu's command for toggling the guest's microphone when the host offers it.
const COMMAND_MIC: usize = 0x0020;
/// The system menu's command for toggling client-side microphone noise suppression.
const COMMAND_MIC_NOISE_SUPPRESSION: usize = 0x0030;
/// `WM_SYSCOMMAND` keeps its own use of a command's low four bits.
const COMMAND_MASK: usize = 0xFFF0;
/// The kit's message for the actions a screen reader asked for (`WM_APP + 0x50`).
const WM_KIT_ACTIONS: u32 = WM_APP + 0x50;
/// What the log says this window's lines are of.
const LOG: &str = "guest";

thread_local! {
    /// The guest windows of this thread, by handle, from when each is whole until it is gone.
    static GUESTS: RefCell<HashMap<isize, Rc<GuestWindow>>> = RefCell::new(HashMap::new());
    /// What the app is told after a guest window's session is over, and after the window is
    /// gone.
    static ON_CLOSED: Cell<Option<fn()>> = const { Cell::new(None) };
}

/// Opens `link` in a window of its own and shows it, the window titled for `host`. Returns
/// once the window shows: the session reports to the window. A text the core does not take
/// for a guest link is refused with nothing sent anywhere; a window that cannot be made is
/// [`GuestError::Unavailable`]. The link is handed to the core, which wipes it; nothing here
/// keeps a copy. UI thread, with COM initialised.
pub(crate) fn open(mut link: Zeroizing<String>, host: &str) -> Result<(), GuestError> {
    let window = GuestWindow::make(host).map_err(|error| {
        debug_line(LOG, &format!("the window could not be made: {error}"));
        GuestError::Unavailable
    })?;
    window.start(std::mem::take(&mut *link))
}

/// How many guest windows are open, for the app's lifetime.
pub(crate) fn count() -> usize {
    GUESTS.with(|guests| guests.borrow().len())
}

/// How many guest windows show a session that is not over, which the app counts as running
/// sessions.
pub(crate) fn running() -> usize {
    GUESTS.with(|guests| {
        let guests = guests.borrow();
        guests.values().filter(|guest| !guest.is_over.get()).count()
    })
}

/// Asks each guest window to close, for quit: each disconnects and goes once its session
/// said it ended, or after the bound.
pub(crate) fn close_all() {
    let windows: Vec<Rc<GuestWindow>> =
        GUESTS.with(|guests| guests.borrow().values().cloned().collect());
    for window in windows {
        window.close_requested();
    }
}

/// What the app is told, on the UI thread, after each guest window's session is over and
/// after each guest window is gone.
pub(crate) fn set_on_closed(closed: fn()) {
    ON_CLOSED.with(|on_closed| on_closed.set(Some(closed)));
}

fn now_ms() -> u64 {
    u64::try_from(now_us() / 1000).unwrap_or(0)
}

/// A client position from a mouse message's `lparam`: two signed 16-bit numbers.
fn client_point(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from(lparam.0 as u16 as i16),
        i32::from((lparam.0 >> 16) as u16 as i16),
    )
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
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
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

/// The window's outer size for a content size in points, on a display of `dpi`.
fn frame_size(points: (u32, u32), dpi: u32) -> windows::core::Result<(i32, i32)> {
    let size = content_size(points, dpi);
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: i32::try_from(size.width).unwrap_or(i32::MAX),
        bottom: i32::try_from(size.height).unwrap_or(i32::MAX),
    };
    // SAFETY: a rectangle that lives for the call.
    unsafe {
        AdjustWindowRectExForDpi(
            &mut frame,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        )?
    };
    Ok((frame.right - frame.left, frame.bottom - frame.top))
}

/// A hidden window of the class, titled `title`, with its content size.
/// The Mute command in the window's system menu, greyed until a sound stands: the words
/// are the shared ones (`rdx-words`), as the session window's menu word is its control's.
fn add_mute_command(hwnd: HWND) {
    let mute_text = HSTRING::from(MUTE);
    let mic_text = HSTRING::from(MICROPHONE);
    let mic_ns_text = HSTRING::from(MIC_NOISE_SUPPRESSION);
    // SAFETY: the window's own system menu, and strings that live for the calls.
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, COMMAND_MUTE, &mute_text);
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, COMMAND_MIC, &mic_text);
        let _ = AppendMenuW(
            menu,
            MF_STRING | MF_GRAYED,
            COMMAND_MIC_NOISE_SUPPRESSION,
            &mic_ns_text,
        );
    }
}

fn make_window(title: &HSTRING) -> windows::core::Result<HWND> {
    register_class()?;
    // SAFETY: one window of the class above on this thread; every pointer is to a value that
    // lives for its call.
    let hwnd = unsafe {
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
        )?
    };
    // SAFETY: a plain query of the window made above.
    let sized =
        frame_size(CONTENT, unsafe { GetDpiForWindow(hwnd) }).and_then(|(width, height)| {
            // SAFETY: the window made above, on its own thread.
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    width,
                    height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                )
            }
        });
    if let Err(error) = sized {
        // SAFETY: the window made above, on its own thread.
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(error);
    }
    Ok(hwnd)
}

/// The presenter's part of a window: the presenter, the sink the session is given around
/// it, and the session's handle for that sink.
struct Video {
    presenter: Cell<Option<Presenter>>,
    /// Freed only after the sink is detached and the presenter destroyed.
    watch: RefCell<Option<OwnedWatch>>,
    /// The session's handle for the frame sink, or null.
    port: Cell<*mut RdxViewerSession>,
}

struct GuestWindow {
    hwnd: HWND,
    tree: RefCell<Option<Tree>>,
    host: Host,
    renderer: RefCell<Renderer>,
    /// The kit's group that names the picture for a screen reader.
    picture_group: ControlId,
    picture: RefCell<Option<PictureVisual>>,
    card: RefCell<Option<PartVisual>>,
    built_card: RefCell<Option<Built>>,
    bar: RefCell<Option<PartVisual>>,
    built_bar: RefCell<Option<PillBuilt>>,
    bar_targets: RefCell<Targets>,
    mic_indicator: RefCell<Option<PartVisual>>,
    built_mic_indicator: RefCell<Option<Built>>,
    /// What the card says: that the session is connecting, or how it ended.
    says: RefCell<Card>,
    /// The host's name, which the card says the session connects to.
    host_name: String,
    /// The presenter's events (`picture_size`, `device_lost`); it outlives the presenter.
    inbox: Arc<Inbox>,
    mailbox: Arc<Mailbox>,
    video: Video,
    session: RefCell<Option<Arc<GuestSession>>>,
    /// The session's sound output, while it plays; its thread stops its stream and gives
    /// the port back by itself.
    sound: RefCell<Option<SoundOutput>>,
    sound_inbox: RefCell<Option<Arc<Inbox>>>,
    retired_sound: RefCell<Option<SoundOutput>>,
    render_endpoint: Arc<ActiveRenderEndpoint>,
    /// When the sound's output opens and stops ([`SoundWatch`]).
    sound_watch: RefCell<SoundWatch>,
    /// The guest's local WASAPI microphone capture while forwarding is Starting/Active.
    mic: RefCell<Option<MicCapture>>,
    mic_inbox: RefCell<Option<Arc<Inbox>>>,
    retired_mic: RefCell<Option<MicCapture>>,
    /// Follows the guest session's microphone state (always default OFF).
    mic_watch: RefCell<GuestMicWatch>,
    /// The guest's mute switch: what the person chose for the sound, in the system menu.
    mute: RefCell<MuteSwitch>,
    quality: RefCell<QualityMenu>,
    /// The core said the session ended.
    is_over: Cell<bool>,
    closing: RefCell<Closing>,
    shown: RefCell<Shown>,
    gesture: RefCell<PointerGesture>,
    client: Cell<Size>,
    monitor: RefCell<MonitorTrack>,
    recovery: RefCell<DeviceRecovery>,
    needs_tree_recreate: Cell<bool>,
    is_recreating_tree: Cell<bool>,
    timer_period: Cell<Option<u32>>,
    /// A picture could not be drawn, which was logged once.
    has_logged_draw: Cell<bool>,
    /// `WM_DESTROY` was handled.
    is_gone: Cell<bool>,
    is_reduced: Cell<bool>,
}

impl GuestWindow {
    /// The window with its tree, kit, visuals and presenter, hidden and with no session. A
    /// presenter that cannot be made leaves the session on JPEG.
    fn make(host_name: &str) -> windows::core::Result<Rc<GuestWindow>> {
        let title = HSTRING::from(window_title(host_name.to_owned()));
        let hwnd = make_window(&title)?;
        let inbox = Arc::new(Inbox::default());
        match Self::furnish(hwnd, host_name, &inbox) {
            Ok(window) => Ok(window),
            Err(error) => {
                inbox.shut();
                // SAFETY: the window made above, on its own thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                Err(error)
            }
        }
    }

    fn furnish(
        hwnd: HWND,
        host_name: &str,
        inbox: &Arc<Inbox>,
    ) -> windows::core::Result<Rc<GuestWindow>> {
        let tree = Tree::new(hwnd)?;
        let host = Host::new(hwnd, Variant::AlwaysDark)?;
        backdrop::set_dark_frame(hwnd, true);
        let renderer = Renderer::new()?;
        let picture_group = host
            .update(|kit| {
                kit.add_group(
                    kit.root(),
                    remote_desktop_of(host_name.to_owned()),
                    Rect::default(),
                )
            })
            .map_err(|error| {
                Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    format!("{error:?}"),
                )
            })?;
        // The picture first, so that the card made after it stands above it.
        let picture = PictureVisual::new(tree.surfaces())?;
        let surfaces = tree.surfaces();
        let card = PartVisual::new(surfaces.device, surfaces.parent)?;
        let bar = PartVisual::new(surfaces.device, surfaces.parent)?;
        let mic_indicator = PartVisual::new(surfaces.device, surfaces.parent)?;
        add_mute_command(hwnd);
        let quality = QualityMenu::new(hwnd)?;
        let mailbox = Arc::new(Mailbox::default());
        mailbox.open(hwnd);
        inbox.open(hwnd);
        let presenter = match Presenter::open(hwnd, &tree, inbox) {
            Ok(presenter) => Some(presenter),
            Err(refused) => {
                debug_line(
                    LOG,
                    &format!(
                        "no presenter ({} {}): pictures only",
                        refused.step, refused.status
                    ),
                );
                None
            }
        };
        let watch =
            presenter.map(|presenter| Watch::around(presenter.sink(), Arc::clone(&mailbox)));
        Ok(Rc::new(GuestWindow {
            hwnd,
            tree: RefCell::new(Some(tree)),
            host,
            renderer: RefCell::new(renderer),
            picture_group,
            picture: RefCell::new(Some(picture)),
            card: RefCell::new(Some(card)),
            built_card: RefCell::default(),
            bar: RefCell::new(Some(bar)),
            built_bar: RefCell::default(),
            bar_targets: RefCell::default(),
            mic_indicator: RefCell::new(Some(mic_indicator)),
            built_mic_indicator: RefCell::default(),
            says: RefCell::default(),
            host_name: host_name.to_owned(),
            inbox: Arc::clone(inbox),
            mailbox,
            video: Video {
                presenter: Cell::new(presenter),
                watch: RefCell::new(watch),
                port: Cell::new(null_mut()),
            },
            session: RefCell::default(),
            sound: RefCell::default(),
            sound_inbox: RefCell::default(),
            retired_sound: RefCell::default(),
            render_endpoint: Arc::new(ActiveRenderEndpoint::default()),
            sound_watch: RefCell::default(),
            mic: RefCell::default(),
            mic_inbox: RefCell::default(),
            retired_mic: RefCell::default(),
            mic_watch: RefCell::default(),
            mute: RefCell::default(),
            quality: RefCell::new(quality),
            is_over: Cell::default(),
            closing: RefCell::default(),
            shown: RefCell::default(),
            gesture: RefCell::default(),
            client: Cell::new(Size {
                width: 0,
                height: 0,
            }),
            monitor: RefCell::default(),
            recovery: RefCell::default(),
            needs_tree_recreate: Cell::default(),
            is_recreating_tree: Cell::default(),
            timer_period: Cell::default(),
            has_logged_draw: Cell::default(),
            is_gone: Cell::default(),
            is_reduced: Cell::new(prefers_reduced_motion()),
        }))
    }

    /// Opens the session with `link`, attaches the presenter to it at once, so that a host's
    /// offer of H.264 finds it attached, and shows the window. A link the core refuses takes
    /// the window down unseen.
    fn start(self: Rc<Self>, link: String) -> Result<(), GuestError> {
        let events = Arc::new(Reports(Arc::clone(&self.mailbox)));
        let session = match GuestSession::open(link, events) {
            Ok(session) => session,
            Err(error) => {
                self.discard();
                return Err(error);
            }
        };
        self.attach(&session);
        // The session listens from the start, as the macOS window's does: a host that
        // offers sound sends it only to a guest that asked before the offer. Its sound
        // reports come through the mailbox, with the session's states.
        session.listen(Arc::new(SoundReports(Arc::clone(&self.mailbox))));
        session.watch_mic(Arc::new(MicReports(Arc::clone(&self.mailbox))));
        let initial_mic = guest_mic_state(session.mic_state());
        self.session.replace(Some(session));
        self.mic_changed(initial_mic);
        self.refresh_quality();
        GUESTS.with(|guests| {
            guests
                .borrow_mut()
                .insert(self.hwnd.0 as isize, Rc::clone(&self))
        });
        self.resized();
        self.moved();
        // SAFETY: this thread's own window.
        let _ = unsafe { ShowWindow(self.hwnd, SW_SHOW) };
        Ok(())
    }

    /// Attaches the presenter's sink, through the watch, to the session's port. A session
    /// whose port refuses stays on JPEG; the port is given back with the presenter either way.
    fn attach(&self, session: &GuestSession) {
        let Some(sink) = self.video.watch.borrow().as_ref().map(|watch| watch.sink()) else {
            return;
        };
        let port = session.presenter_port() as usize as *mut RdxViewerSession;
        if port.is_null() {
            return;
        }
        self.video.port.set(port);
        // SAFETY: the handle is the session's own, and the sink the watch's, which is freed
        // only after the detach and the presenter's destroy (`take_down`).
        let status = unsafe { rdx_viewer_session_attach_frame_sink(port, &sink) };
        if status != 0 {
            debug_line(
                LOG,
                &format!("the presenter was not attached ({status}): pictures only"),
            );
        }
    }

    /// Takes down a window that never showed.
    fn discard(&self) {
        self.take_down(false);
        self.mailbox.shut();
        self.inbox.shut();
        // SAFETY: this thread's own window, which no message reaches the window's state of:
        // it is not among the guests.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }

    fn session(&self) -> Option<Arc<GuestSession>> {
        self.session.borrow().clone()
    }

    fn message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let done = Some(LRESULT(0));
        if let Some(answer) = self.kit_message(msg, wparam, lparam) {
            return Some(answer);
        }
        match msg {
            WM_GUEST_EVENTS => self.events_arrived(),
            WM_SHELL_EVENTS => self.presenter_events(),
            WM_TIMER if wparam.0 == TIMER => self.tick(),
            WM_TIMER if wparam.0 == VIDEO_TIMER => {
                // SAFETY: a timer of this thread's own window.
                let _ = unsafe { KillTimer(Some(self.hwnd), VIDEO_TIMER) };
                self.video_changed();
                self.place();
            }
            WM_PAINT => {
                // A post that failed asked for this paint instead (`mailbox`).
                if self.mailbox.take_missed() {
                    self.events_arrived();
                }
                if self.is_gone.get() {
                    return done;
                }
                self.paint();
                // SAFETY: tells Windows the window is painted; what shows is the tree's.
                let _ = unsafe { ValidateRect(Some(self.hwnd), None) };
            }
            WM_SIZE => {
                self.resized();
                return None;
            }
            WM_WINDOWPOSCHANGED => {
                self.moved();
                return None;
            }
            WM_DISPLAYCHANGE => {
                self.ask_display(true);
                return None;
            }
            WM_DPICHANGED => {
                self.resized();
                self.ask_display(false);
            }
            WM_SETTINGCHANGE => {
                self.is_reduced.set(prefers_reduced_motion());
                self.refresh_card();
                self.refresh_bar();
                self.update_mic_indicator_pulse(now_ms());
                self.arm();
                return None;
            }
            WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
                self.refresh_card();
                self.refresh_bar();
                return None;
            }
            WM_GETMINMAXINFO => self.least_size(lparam),
            WM_MOUSEMOVE => self.pointer_moved(client_point(lparam), wparam, lparam),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                self.pressed(client_point(lparam), msg, wparam, lparam)
            }
            WM_LBUTTONUP => self.released(client_point(lparam), wparam, lparam),
            WM_INITMENUPOPUP if self.quality.borrow().contains(wparam.0) => {
                self.refresh_quality();
                self.quality.borrow_mut().opened();
            }
            WM_UNINITMENUPOPUP if self.quality.borrow().contains(wparam.0) => {
                self.quality.borrow_mut().closed();
            }
            WM_SYSCOMMAND if wparam.0 & COMMAND_MASK == COMMAND_MUTE => self.mute_chosen(),
            WM_SYSCOMMAND if wparam.0 & COMMAND_MASK == COMMAND_MIC => self.mic_chosen(),
            WM_SYSCOMMAND if wparam.0 & COMMAND_MASK == COMMAND_MIC_NOISE_SUPPRESSION => {
                self.mic_noise_suppression_chosen()
            }
            WM_SYSCOMMAND => {
                let settings = self.quality.borrow().action(wparam.0 & COMMAND_MASK)?;
                self.quality_chosen(settings);
            }
            WM_CAPTURECHANGED => self.capture_lost(),
            WM_CLOSE => self.close_requested(),
            WM_DESTROY => self.destroyed(),
            _ => return None,
        }
        done
    }

    /// What the kit makes of a message, ahead of the rest: automation, its looks, size and
    /// scale (it moves the window to the rectangle a new scale suggests), focus. Only
    /// automation's answers are the kit's alone.
    fn kit_message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if !matches!(
            msg,
            WM_GETOBJECT
                | WM_KIT_ACTIONS
                | WM_SIZE
                | WM_DPICHANGED
                | WM_SETFOCUS
                | WM_KILLFOCUS
                | WM_SETTINGCHANGE
                | WM_THEMECHANGED
                | WM_SYSCOLORCHANGE
                | WM_DESTROY
        ) {
            return None;
        }
        let handled = self.host.handle_message(msg, wparam, lparam);
        self.handle_kit_events(handled.events);
        handled
            .result
            .filter(|_| matches!(msg, WM_GETOBJECT | WM_KIT_ACTIONS))
    }

    // From the session and the presenter.

    /// What the core's threads left: the newest picture, the video as the watch says, then
    /// the states in order. A picture is never given after the session's end, so the end
    /// comes last.
    fn events_arrived(&self) {
        let taken = self.mailbox.take();
        if self.is_gone.get() {
            return;
        }
        for update in taken.updates {
            match update {
                Update::Picture(picture) => {
                    let drawn = self
                        .picture
                        .borrow_mut()
                        .as_mut()
                        .map(|visual| visual.draw(&picture));
                    match drawn {
                        Some(Ok(Some(size))) => self.shown.borrow_mut().jpeg(size),
                        Some(Ok(None)) | None => {}
                        Some(Err(error)) => self.log_draw(&error),
                    }
                }
                Update::Sound(sound) => self.sound_changed(sound),
                Update::Mic(mic) => self.mic_changed(mic),
                Update::State(state) => self.state_changed(state),
            }
            if self.is_gone.get() {
                return;
            }
        }
        self.video_changed();
        self.place();
    }

    fn refresh_quality(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if let Err(error) = self
            .quality
            .borrow_mut()
            .refresh(session.quality(), self.is_over.get())
        {
            debug_line(LOG, &format!("quality menu could not be updated: {error}"));
        }
        self.refresh_bar();
    }

    fn quality_chosen(&self, settings: QualitySettings) {
        let Some(session) = self.session() else {
            return;
        };
        if self.is_over.get() || session.quality().availability != QualityAvailability::Available {
            return;
        }
        if let Err(error) = session.set_quality(settings) {
            debug_line(LOG, &format!("quality settings were refused: {error:?}"));
        }
        self.refresh_quality();
    }

    /// What the core said of the session's sound: its output opens at the first word that
    /// is not `Unavailable` and stops when the sound is unavailable again ([`SoundWatch`]).
    /// A sound that cannot start is a failed one, and the session goes on without it.
    fn sound_changed(&self, state: SoundState) {
        let step = self.sound_watch.borrow_mut().heard(state);
        match step {
            SoundStep::Start => {
                self.start_sound();
                self.refresh_mute_command();
                self.refresh_bar();
            }
            SoundStep::Stop => self.stop_sound(),
            SoundStep::Nothing => {}
        }
    }

    /// Opens the session's output on its audio port, once for the session. An output that
    /// cannot start is a failed one, as a session window's is (`shell::sound_control`).
    fn start_sound(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if self.retired_sound.borrow().is_some() {
            self.arm();
            return;
        }
        let inbox = Arc::new(Inbox::default());
        inbox.open(self.hwnd);
        let port = session.audio_port();
        let started = match port {
            0 => Err(std::io::Error::other("no audio port was free")),
            port => SoundOutput::start_with_render_tracker(
                port,
                Arc::clone(&inbox),
                Some(Arc::clone(&self.render_endpoint)),
            ),
        };
        match started {
            // The thread says where its device stands as soon as it opened it or found
            // none, through the inbox, as a session window's output does.
            Ok(output) => {
                self.sound_inbox.replace(Some(inbox));
                self.sound.replace(Some(output));
            }
            Err(error) => {
                inbox.shut();
                debug_line(LOG, &format!("the sound output did not start: {error}"));
                session.audio_output(AudioOutputState::Failed);
            }
        }
    }

    /// Stops the output and tells the core. The output's thread stops its stream and gives
    /// the port back by itself, in `rdx_audio_output.h`'s order, so nothing here waits for
    /// a device.
    fn stop_sound(&self) {
        self.sound_watch.borrow_mut().stopped();
        if let Some(inbox) = self.sound_inbox.borrow_mut().take() {
            inbox.shut();
            inbox.take();
        }
        if let Some(output) = self.sound.borrow_mut().take() {
            output.stop();
            self.retired_sound.replace(Some(output));
        }
        self.render_endpoint.set(None);
        self.refresh_mute_command();
        self.refresh_bar();
        self.arm();
    }

    fn sound_retired(&self) {
        let stopped = self
            .retired_sound
            .borrow()
            .as_ref()
            .is_some_and(SoundOutput::is_stopped);
        if !stopped {
            return;
        }
        self.retired_sound.borrow_mut().take();
        if self.sound_watch.borrow().is_open()
            && !self.is_over.get()
            && !self.closing.borrow().is_closing()
        {
            self.start_sound();
        }
    }

    /// The output's thread said where its device stands: the core hears it while this
    /// window still plays, and not from an output that was already stopped.
    fn sound_output_said(&self, word: OutputWord) {
        if !self.sound_watch.borrow().is_open() || self.sound.borrow().is_none() {
            return;
        }
        if let Some(session) = self.session() {
            session.audio_output(output_state(word));
        }
    }

    /// The window's system menu said Mute: the session's sound is muted or not, as a
    /// session window's Sound popover does it — the session's alone, never saved. The menu
    /// shows the state by its check mark. While no sound stands the command is greyed and
    /// the switch leaves the choice unmade.
    fn mute_chosen(&self) {
        let stands = self.sound_watch.borrow().is_open();
        let Some(is_muted) = self.mute.borrow_mut().toggle(stands) else {
            return;
        };
        if let Some(session) = self.session() {
            session.set_muted(is_muted);
        }
        self.refresh_mute_command();
        self.refresh_bar();
    }

    /// The Mute command as the sound stands now: offered while the sound stands, checked
    /// while muted — the session window's system-menu habit for its fullscreen, here for
    /// the one control a guest window has.
    fn refresh_mute_command(&self) {
        let stands = self.sound_watch.borrow().is_open();
        let is_muted = self.mute.borrow().is_muted();
        let flags = MF_BYCOMMAND
            | MF_STRING
            | if stands { MF_ENABLED } else { MF_GRAYED }
            | if is_muted { MF_CHECKED } else { MF_UNCHECKED };
        let text = HSTRING::from(MUTE);
        // SAFETY: the window's own system menu, and a string that lives for the call.
        unsafe {
            let menu = GetSystemMenu(self.hwnd, false);
            let _ = ModifyMenuW(menu, COMMAND_MUTE as u32, flags, COMMAND_MUTE, &text);
        }
    }

    fn mic_changed(&self, state: GuestMicState) {
        let step = self.mic_watch.borrow_mut().heard(state);
        match step {
            GuestMicStep::Start => self.start_mic(),
            GuestMicStep::Stop => self.stop_mic(),
            GuestMicStep::Nothing => {}
        }
        self.refresh_mic_command();
        self.refresh_mic_indicator();
        self.refresh_bar();
        self.arm();
    }

    fn start_mic(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if self.retired_mic.borrow().is_some() {
            self.arm();
            return;
        }
        let inbox = Arc::new(Inbox::default());
        inbox.open(self.hwnd);
        let port = session.mic_port_handle();
        let started = match port {
            0 => Err(std::io::Error::other("no audio input port was free")),
            port => MicCapture::start(
                0,
                port,
                None,
                Arc::clone(&self.render_endpoint),
                Arc::clone(&inbox),
            ),
        };
        match started {
            Ok(capture) => {
                self.mic_inbox.replace(Some(inbox));
                self.mic.replace(Some(capture));
            }
            Err(error) => {
                inbox.shut();
                debug_line(LOG, &format!("guest microphone did not start: {error}"));
                session.set_mic_input_error(MicInputError::NoInputDevice);
            }
        }
    }

    fn stop_mic(&self) {
        self.mic_watch.borrow_mut().stopped();
        if let Some(inbox) = self.mic_inbox.borrow_mut().take() {
            inbox.shut();
            inbox.take();
        }
        if let Some(capture) = self.mic.borrow_mut().take() {
            capture.stop();
            self.retired_mic.replace(Some(capture));
        }
        self.refresh_mic_command();
        self.refresh_mic_indicator();
        self.refresh_bar();
        self.arm();
    }

    fn mic_retired(&self) {
        let stopped = self
            .retired_mic
            .borrow()
            .as_ref()
            .is_some_and(MicCapture::is_stopped);
        if !stopped {
            return;
        }
        self.retired_mic.borrow_mut().take();
        if self.mic_watch.borrow().is_capturing()
            && !self.is_over.get()
            && !self.closing.borrow().is_closing()
        {
            self.start_mic();
        }
    }

    fn mic_chosen(&self) {
        let Some(enable) = self.mic_watch.borrow().toggle_request() else {
            return;
        };
        let Some(session) = self.session() else {
            return;
        };
        if enable {
            session.set_mic_software_aec(true);
            session.set_mic_aec_active(true);
            session.set_mic_enabled(true);
        } else {
            self.stop_mic();
            session.set_mic_enabled(false);
        }
    }

    fn mic_aec_decided(&self, decision: AecDecision) {
        if self.mic.borrow().is_none() {
            return;
        }
        if let Some(session) = self.session() {
            session.set_mic_software_aec(decision.software_aec);
            session.set_mic_aec_active(decision.viewer_aec_active);
        }
    }

    fn mic_error_reported(&self, error: MicInputError) {
        if self.mic.borrow().is_none() {
            return;
        }
        self.stop_mic();
        if let Some(session) = self.session() {
            session.set_mic_input_error(error);
        }
    }

    fn mic_interrupted_reported(&self) {
        if self.mic.borrow().is_none() {
            return;
        }
        self.stop_mic();
        if let Some(session) = self.session() {
            session.mic_interrupted();
        }
    }

    fn mic_noise_suppression_chosen(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let next = !session.is_mic_noise_suppression_enabled();
        session.set_mic_noise_suppression(next);
        self.refresh_mic_command();
    }

    fn refresh_mic_command(&self) {
        let state = self.mic_watch.borrow().state();
        let can_toggle = !self.is_over.get() && state.can_toggle();
        let is_on = state.is_on();
        let flags = MF_BYCOMMAND
            | MF_STRING
            | if can_toggle { MF_ENABLED } else { MF_GRAYED }
            | if is_on { MF_CHECKED } else { MF_UNCHECKED };
        let ns_enabled = self
            .session()
            .is_some_and(|session| session.is_mic_noise_suppression_enabled());
        let ns_flags = MF_BYCOMMAND
            | MF_STRING
            | if can_toggle { MF_ENABLED } else { MF_GRAYED }
            | if ns_enabled { MF_CHECKED } else { MF_UNCHECKED };
        let text = HSTRING::from(MICROPHONE);
        let ns_text = HSTRING::from(MIC_NOISE_SUPPRESSION);
        // SAFETY: the window's own system menu, and strings that live for the calls.
        unsafe {
            let menu = GetSystemMenu(self.hwnd, false);
            let _ = ModifyMenuW(menu, COMMAND_MIC as u32, flags, COMMAND_MIC, &text);
            let _ = ModifyMenuW(
                menu,
                COMMAND_MIC_NOISE_SUPPRESSION as u32,
                ns_flags,
                COMMAND_MIC_NOISE_SUPPRESSION,
                &ns_text,
            );
        }
    }

    fn refresh_mic_indicator(&self) {
        let old = self.built_mic_indicator.borrow_mut().take();
        if let Some(old) = old {
            self.host.update(|kit| {
                let _ = kit.remove(old.group);
            });
        }
        let is_active = !self.is_over.get() && self.mic_watch.borrow().state().is_active();
        if !is_active {
            // SAFETY: asks for repaint to clear the visual non-blockingly.
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
            return;
        }
        let scale = self.host.view(|kit| kit.scale());
        let client = self.client.get();
        let view_w = scale.dip(i32::try_from(client.width).unwrap_or(0));
        let side = MIC_INDICATOR_SIZE;
        let rect = Rect::new(((view_w - side) / 2.0).max(8.0), 8.0, side, side);
        match parts::build_mic_indicator(&self.host, rect) {
            Ok(built) => {
                self.built_mic_indicator.replace(Some(built));
            }
            Err(error) => debug_line(LOG, &format!("guest mic indicator failed: {error}")),
        }
        // SAFETY: asks for repaint of this thread's own window.
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    fn update_mic_indicator_pulse(&self, now: u64) {
        if self.built_mic_indicator.borrow().is_none() {
            return;
        }
        let alpha = mic_dot_pulse_alpha(now, self.is_reduced.get());
        let updated = self
            .mic_indicator
            .borrow_mut()
            .as_mut()
            .map(|dot| dot.show(alpha, 0.0));
        if matches!(updated, Some(Ok(true))) {
            let committed = self.tree.borrow().as_ref().map(Tree::commit);
            if matches!(committed, Some(Err(_))) && !self.is_recreating_tree.get() {
                self.needs_tree_recreate.set(true);
                self.device_lost();
            }
        }
    }

    /// Takes what the watch says of the video now into what is shown, and sets the video
    /// timer for when the watch is to be asked again. The caller places.
    fn video_changed(&self) {
        let now = now_ms();
        let Some((view, due)) = self
            .video
            .watch
            .borrow()
            .as_ref()
            .map(|watch| watch.view_at(now))
        else {
            return;
        };
        self.shown.borrow_mut().video(view);
        let Some(due) = due else {
            // SAFETY: a timer of this thread's own window; none set is nothing to kill.
            let _ = unsafe { KillTimer(Some(self.hwnd), VIDEO_TIMER) };
            return;
        };
        let delay = u32::try_from(due.saturating_sub(now))
            .unwrap_or(u32::MAX)
            .max(1);
        // SAFETY: a timer of this thread's own window; setting it again replaces it.
        if unsafe { SetTimer(Some(self.hwnd), VIDEO_TIMER, delay, None) } == 0 {
            // The video then becomes the picture at its first present, or at the next event
            // past the bound.
            debug_line(LOG, "the video timer could not be set");
        }
    }

    fn log_draw(&self, error: &Error) {
        if !self.has_logged_draw.replace(true) {
            debug_line(LOG, &format!("a picture could not be drawn: {error}"));
        }
    }

    fn state_changed(&self, state: GuestState) {
        let sentence = match state {
            GuestState::Reconnecting => {
                self.stop_mic();
                self.mic_watch.borrow_mut().prepare();
                self.stop_sound();
                self.stop_video(false);
                self.recovery.replace(DeviceRecovery::default());
                self.shown.borrow_mut().video(Default::default());
                self.place();
                let is_changed = self.says.borrow_mut().reconnecting();
                if is_changed {
                    self.refresh_card();
                    self.host.announce(&guest_reconnecting_sentence());
                }
                self.refresh_bar();
                return;
            }
            GuestState::Connecting => {
                self.sound_watch.borrow_mut().prepare();
                self.mic_watch.borrow_mut().prepare();
                self.refresh_mic_command();
                self.refresh_mic_indicator();
                self.connect_video();
                let is_changed = self.says.borrow_mut().connecting();
                if is_changed {
                    self.refresh_card();
                }
                self.refresh_bar();
                return;
            }
            GuestState::Connected { .. } => {
                let is_changed = self.says.borrow_mut().connecting();
                if is_changed {
                    self.refresh_card();
                }
                self.refresh_bar();
                return;
            }
            GuestState::Showing => {
                let is_changed = self.says.borrow_mut().showing();
                if is_changed {
                    self.refresh_card();
                }
                self.refresh_bar();
                return;
            }
            GuestState::Ended { sentence, .. } => sentence,
        };
        self.is_over.set(true);
        // The sound was said unavailable just before the end, which stopped its output;
        // stopping again does nothing, and covers a session whose sound never spoke.
        self.stop_mic();
        self.stop_sound();
        // Nothing more is sent: the session is over.
        let session = self.session.borrow_mut().take();
        drop(session);
        // The window shows a running session no more.
        if let Some(changed) = ON_CLOSED.with(Cell::get) {
            changed();
        }
        let step = self.closing.borrow_mut().session_over();
        match step {
            Some(CloseStep::Finish { .. }) => self.finish(),
            _ => self.show_end(sentence),
        }
    }

    /// The presenter's and the sound output's events: a lost device is asked for again, as
    /// the session window asks, and the output's word of where its device stands goes to
    /// the core. The picture's size is the watch's, from each decode.
    fn presenter_events(&self) {
        for event in self.inbox.take() {
            if let Event::DeviceLost = event {
                self.device_lost();
            }
        }
        let events = self
            .sound_inbox
            .borrow()
            .as_ref()
            .map(|inbox| inbox.take())
            .unwrap_or_default();
        for event in events {
            if let Event::SoundOutput(word) = event {
                self.sound_output_said(word);
            }
        }
        let mic_events = self
            .mic_inbox
            .borrow()
            .as_ref()
            .map(|inbox| inbox.take())
            .unwrap_or_default();
        for event in mic_events {
            match event {
                Event::MicAec(_, decision) => self.mic_aec_decided(decision),
                Event::MicError(_, error) => self.mic_error_reported(error),
                Event::MicInterrupted(_) => self.mic_interrupted_reported(),
                _ => {}
            }
        }
        self.sound_retired();
        self.mic_retired();
        self.arm();
    }

    fn presented(&self) -> u64 {
        self.video
            .presenter
            .get()
            .map_or(0, |presenter| presenter.stats().presented)
    }

    fn recover(&self, now_ms: u64, presented: u64) {
        let step = self.recovery.borrow_mut().tick(now_ms, presented);
        if step == Some(RecoveryStep::AskAgain) {
            self.ask_display(true);
        }
    }

    /// `rdx_presenter_windows_display_changed`. With `is_moved` it asks for a device, which
    /// can take a while on this thread.
    fn ask_display(&self, is_moved: bool) {
        let needs_recreate =
            !self.is_tree_healthy() || (is_moved && self.needs_tree_recreate.get());
        if needs_recreate && self.recreate_composition() {
            return;
        }
        if let Some(presenter) = self.video.presenter.get() {
            presenter.display_changed(is_moved);
        }
    }

    fn tick(&self) {
        let now = now_ms();
        self.recover(now, self.presented());
        self.sound_retired();
        self.mic_retired();
        self.update_mic_indicator_pulse(now);
        let step = self.closing.borrow_mut().tick(now);
        if let Some(CloseStep::Finish { .. }) = step {
            self.finish();
            return;
        }
        self.arm();
    }

    /// Runs the timer while a closing session, a lost device, retired audio teardown, or a
    /// live pulsing guest microphone indicator is active.
    fn arm(&self) {
        if self.is_gone.get() {
            return;
        }
        let is_mic_pulsing = !self.is_over.get()
            && self.mic_watch.borrow().state().is_active()
            && !self.is_reduced.get();
        let is_watching = self.closing.borrow().is_waiting()
            || self.recovery.borrow().is_watching()
            || self.retired_sound.borrow().is_some()
            || self.retired_mic.borrow().is_some();
        let wanted = if is_mic_pulsing {
            Some(ANIMATING_TICK_MS)
        } else if is_watching {
            Some(WATCH_PERIOD_MS)
        } else {
            None
        };
        if self.timer_period.get() == wanted {
            return;
        }
        let Some(period) = wanted else {
            self.timer_period.set(None);
            // SAFETY: a timer of this thread's own window.
            let _ = unsafe { KillTimer(Some(self.hwnd), TIMER) };
            return;
        };
        // SAFETY: a timer of this thread's own window.
        let is_set = unsafe { SetTimer(Some(self.hwnd), TIMER, period, None) } != 0;
        self.timer_period.set(is_set.then_some(period));
        if is_set {
            return;
        }
        debug_line(LOG, "the timer could not be set");
        let step = self.closing.borrow_mut().tick(u64::MAX);
        if let Some(CloseStep::Finish { .. }) = step {
            self.finish();
        }
    }

    // What shows.

    /// Stands the JPEG picture and the video where they go in the client area as it is now,
    /// and shows the JPEG picture unless the video is the picture, which alone stands the
    /// video's visual inside the client area.
    fn place(&self) {
        let client = self.client.get();
        let (jpeg, video, is_jpeg_shown) = {
            let shown = self.shown.borrow();
            (
                shown.jpeg_picture(),
                shown.video_placement(client),
                shown.is_jpeg_shown(),
            )
        };
        if let Some(picture) = self.picture.borrow().as_ref() {
            if let Some(placement) = jpeg.and_then(|size| fit(client, size)) {
                let _ = picture.place(placement);
            }
            let _ = picture.set_shown(is_jpeg_shown);
        }
        let commit_result = {
            let tree = self.tree.borrow();
            match tree.as_ref() {
                Some(tree) => {
                    if let Some(placement) = video {
                        tree.place(placement)
                    } else {
                        tree.commit()
                    }
                }
                None => return,
            }
        };
        if let Err(error) = commit_result {
            debug_line(LOG, &format!("guest composition commit failed: {error}"));
            self.needs_tree_recreate.set(true);
            if !self.is_recreating_tree.get() {
                self.device_lost();
            }
        }
    }

    fn is_tree_healthy(&self) -> bool {
        !self.needs_tree_recreate.get()
            && self
                .tree
                .borrow()
                .as_ref()
                .is_some_and(|tree| tree.commit().is_ok())
    }

    fn device_lost(&self) {
        self.needs_tree_recreate.set(true);
        let (now, presented) = (now_ms(), self.presented());
        self.recovery.borrow_mut().lost(now, presented);
        self.recover(now, presented);
    }

    fn recreate_composition(&self) -> bool {
        if self.is_gone.get()
            || self.closing.borrow().is_closing()
            || self.is_recreating_tree.replace(true)
        {
            return false;
        }
        let port = self.video.port.get();
        let had_presenter = self.video.presenter.get().is_some();
        if let Some(old_presenter) = self.video.presenter.take() {
            old_presenter.display_lost();
            if !port.is_null() {
                unsafe { rdx_viewer_session_detach_frame_sink(port) };
            }
            old_presenter.close();
            old_presenter.destroy();
            let _ = self.video.watch.borrow_mut().take();
        }
        self.picture.borrow_mut().take();
        self.card.borrow_mut().take();
        self.bar.borrow_mut().take();
        self.mic_indicator.borrow_mut().take();
        self.tree.borrow_mut().take();

        let new_tree = match Tree::new(self.hwnd) {
            Ok(tree) => tree,
            Err(error) => {
                debug_line(
                    LOG,
                    &format!(
                        "guest composition recreation failed: {} ({:#010X})",
                        error.message(),
                        error.code().0
                    ),
                );
                self.needs_tree_recreate.set(true);
                self.is_recreating_tree.set(false);
                return false;
            }
        };
        if let Ok(renderer) = Renderer::new() {
            self.renderer.replace(renderer);
        }
        let surfaces = new_tree.surfaces();
        self.picture.replace(PictureVisual::new(surfaces).ok());
        self.card
            .replace(PartVisual::new(surfaces.device, surfaces.parent).ok());
        self.bar
            .replace(PartVisual::new(surfaces.device, surfaces.parent).ok());
        self.mic_indicator
            .replace(PartVisual::new(surfaces.device, surfaces.parent).ok());

        if had_presenter || !port.is_null() {
            match Presenter::open(self.hwnd, &new_tree, &self.inbox) {
                Ok(fresh) => {
                    let watch = Watch::around(fresh.sink(), Arc::clone(&self.mailbox));
                    let sink = watch.sink();
                    let mut attached = true;
                    if !port.is_null() {
                        let status = unsafe { rdx_viewer_session_attach_frame_sink(port, &sink) };
                        if status != 0 {
                            debug_line(
                                LOG,
                                &format!("guest presenter re-attach refused ({status})"),
                            );
                            attached = false;
                        }
                    }
                    if attached {
                        self.video.watch.replace(Some(watch));
                        self.video.presenter.set(Some(fresh));
                    } else {
                        fresh.close();
                        fresh.destroy();
                    }
                }
                Err(error) => {
                    debug_line(
                        LOG,
                        &format!(
                            "guest presenter recreation failed at {} ({})",
                            error.step, error.status
                        ),
                    );
                }
            }
        }

        self.tree.replace(Some(new_tree));
        self.needs_tree_recreate.set(false);
        self.place();
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        self.is_recreating_tree.set(false);
        true
    }

    fn bar_items(&self) -> Vec<PillItem> {
        if self.is_over.get() || self.session.borrow().is_none() {
            return Vec::new();
        }
        let mut items = Vec::new();
        if self.sound_watch.borrow().is_open() {
            let is_muted = self.mute.borrow().is_muted();
            items.push(PillItem {
                kind: PillKind::Sound,
                glyph: if is_muted { '\u{E74F}' } else { '\u{E767}' },
                text: None,
                spoken: MUTE.to_owned(),
                is_amber: false,
                is_live: false,
            });
        }
        let mic_state = self.mic_watch.borrow().state();
        if mic_state.can_toggle() || mic_state.is_active() {
            let is_live = mic_state.is_active();
            items.push(PillItem {
                kind: PillKind::Microphone,
                glyph: if is_live { '\u{E720}' } else { '\u{EC54}' },
                text: None,
                spoken: MICROPHONE.to_owned(),
                is_amber: matches!(
                    mic_state,
                    GuestMicState::DriverMissing
                        | GuestMicState::DriverError
                        | GuestMicState::Paused
                ),
                is_live,
            });
        }
        if let Some(session) = self.session() {
            if session.quality().availability == QualityAvailability::Available {
                items.push(PillItem {
                    kind: PillKind::Quality,
                    glyph: '\u{E9D9}',
                    text: None,
                    spoken: rdx_words::quality::QUALITY.to_owned(),
                    is_amber: false,
                    is_live: false,
                });
            }
        }
        items
    }

    fn refresh_bar(&self) {
        let old = self.built_bar.borrow_mut().take();
        if let Some(old) = old {
            self.host.update(|kit| {
                let _ = kit.remove(old.part.group);
            });
        }
        self.bar_targets.borrow_mut().clear();
        let items = self.bar_items();
        if items.is_empty() {
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
            return;
        }
        let (metrics, scale) = self.host.view(|kit| (kit.theme().metrics, kit.scale()));
        let client = self.client.get();
        let renderer = self.renderer.borrow();
        let env = Env {
            painter: &renderer.painter,
            metrics,
            view: (
                scale.dip(i32::try_from(client.width).unwrap_or(0)),
                scale.dip(i32::try_from(client.height).unwrap_or(0)),
            ),
        };
        let mut targets = Targets::new();
        let place = PillPlace {
            fraction: 0.5,
            anchor_bottom: 10.0,
        };
        match parts::build_pill(&env, &self.host, &items, None, place, &mut targets) {
            Ok(built) => {
                self.built_bar.replace(Some(built));
                self.bar_targets.replace(targets);
            }
            Err(error) => debug_line(LOG, &format!("guest controls bar failed: {error}")),
        }
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    fn hit_bar(&self, at: (i32, i32)) -> bool {
        let scale = self.host.view(|kit| kit.scale());
        self.built_bar.borrow().as_ref().is_some_and(|built| {
            let rect = scale.rect(built.part.rect);
            at.0 >= rect.left && at.0 < rect.right && at.1 >= rect.top && at.1 < rect.bottom
        })
    }

    fn handle_kit_events(&self, events: Vec<KitEvent>) {
        let mut invoked = Vec::new();
        for event in events {
            if let KitEvent::Control {
                id,
                signal: Signal::Invoked,
            } = event
            {
                if let Some(target) = self.bar_targets.borrow().get(&id).cloned() {
                    invoked.push(target);
                }
            }
        }
        for target in invoked {
            match target {
                Target::Pill(PillKind::Sound) => self.mute_chosen(),
                Target::Pill(PillKind::Microphone) => self.mic_chosen(),
                Target::Pill(PillKind::Quality) => self.open_quality_popup(),
                _ => {}
            }
        }
    }

    fn open_quality_popup(&self) {
        self.refresh_quality();
        let scale = self.host.view(|kit| kit.scale());
        let anchor_dip = self
            .built_bar
            .borrow()
            .as_ref()
            .and_then(|built| {
                built
                    .buttons
                    .iter()
                    .find(|(kind, _, _)| *kind == PillKind::Quality)
                    .map(|(_, _, rect)| (rect.x, rect.y + rect.h))
            })
            .unwrap_or((16.0, 48.0));
        let mut pt = POINT {
            x: scale.px(anchor_dip.0),
            y: scale.px(anchor_dip.1),
        };
        let _ = unsafe { ClientToScreen(self.hwnd, &mut pt) };
        let chosen = self.quality.borrow_mut().show_popup(self.hwnd, pt.x, pt.y);
        if let Some(settings) = chosen {
            self.quality_chosen(settings);
        }
    }

    /// Says how the session ended, over the last picture, and to a screen reader.
    fn show_end(&self, sentence: String) {
        self.host.announce(&sentence);
        let is_changed = self.says.borrow_mut().ended(sentence);
        if is_changed {
            self.refresh_card();
        }
        self.refresh_bar();
    }

    /// What the card says now, in the core's words: the session window's "Connecting to …"
    /// while connecting, how the session ended at its end, and nothing in between.
    fn card_content(&self) -> Option<CardContent> {
        let (title, sentence) = match &*self.says.borrow() {
            Card::Opening | Card::Showing => return None,
            Card::Connecting => (
                card_title(SessionState::Connecting, self.host_name.clone()),
                None,
            ),
            Card::Reconnecting => (None, Some(guest_reconnecting_sentence())),
            Card::Ended(sentence) => (None, Some(sentence.clone())),
        };
        Some(CardContent {
            title,
            sentence,
            buttons: Vec::new(),
        })
    }

    /// Lays the card out again for the window as it is now, and has it drawn.
    fn refresh_card(&self) {
        let old = self.built_card.borrow_mut().take();
        if let Some(old) = old {
            self.host.update(|kit| {
                let _ = kit.remove(old.group);
            });
        }
        let Some(content) = self.card_content() else {
            // The card visual is hidden as the window paints.
            // SAFETY: asks for a repaint of this thread's own window; it does not block.
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
            return;
        };
        let (metrics, scale) = self.host.view(|kit| (kit.theme().metrics, kit.scale()));
        let client = self.client.get();
        let renderer = self.renderer.borrow();
        let env = Env {
            painter: &renderer.painter,
            metrics,
            view: (
                scale.dip(i32::try_from(client.width).unwrap_or(0)),
                scale.dip(i32::try_from(client.height).unwrap_or(0)),
            ),
        };
        let mut targets = Targets::new();
        match parts::build_card(&env, &self.host, &content, &mut targets) {
            Ok(built) => {
                self.built_card.replace(Some(built));
            }
            Err(error) => debug_line(LOG, &format!("the card could not be laid out: {error}")),
        }
        // SAFETY: asks for a repaint of this thread's own window; it does not block.
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    fn paint(&self) {
        let scale = self.host.view(|kit| kit.scale());
        let margin = scale.px(SHADOW_REACH + 2.0);
        let committed = {
            let tree = self.tree.borrow();
            let Some(tree) = tree.as_ref() else {
                return;
            };
            let renderer = self.renderer.borrow();
            let surfaces = tree.surfaces();
            let mut dirty = false;
            let mut outcome: windows::core::Result<()> = Ok(());
            if let Some(card) = self.card.borrow_mut().as_mut() {
                match self.built_card.borrow().clone() {
                    Some(built) => {
                        outcome = outcome.and_then(|()| {
                            dirty |= card.paint(
                                surfaces.device,
                                &renderer,
                                &self.host,
                                built.group,
                                scale.rect(built.rect),
                                margin,
                            )?;
                            dirty |= card.show(1.0, 0.0)?;
                            Ok(())
                        });
                    }
                    None => {
                        outcome = outcome.and_then(|()| {
                            dirty |= card.show(0.0, 0.0)?;
                            Ok(())
                        });
                    }
                }
            }
            if let Some(bar) = self.bar.borrow_mut().as_mut() {
                match self.built_bar.borrow().clone() {
                    Some(built) => {
                        outcome = outcome.and_then(|()| {
                            dirty |= bar.paint(
                                surfaces.device,
                                &renderer,
                                &self.host,
                                built.part.group,
                                scale.rect(built.part.rect),
                                margin,
                            )?;
                            dirty |= bar.show(1.0, 0.0)?;
                            Ok(())
                        });
                    }
                    None => {
                        outcome = outcome.and_then(|()| {
                            dirty |= bar.show(0.0, 0.0)?;
                            Ok(())
                        });
                    }
                }
            }
            if let Some(dot) = self.mic_indicator.borrow_mut().as_mut() {
                match self.built_mic_indicator.borrow().clone() {
                    Some(built) => {
                        let alpha = mic_dot_pulse_alpha(now_ms(), self.is_reduced.get());
                        outcome = outcome.and_then(|()| {
                            dirty |= dot.paint(
                                surfaces.device,
                                &renderer,
                                &self.host,
                                built.group,
                                scale.rect(built.rect),
                                margin,
                            )?;
                            dirty |= dot.show(alpha, 0.0)?;
                            Ok(())
                        });
                    }
                    None => {
                        outcome = outcome.and_then(|()| {
                            dirty |= dot.show(0.0, 0.0)?;
                            Ok(())
                        });
                    }
                }
            }
            outcome.and_then(|()| if dirty { tree.commit() } else { Ok(()) })
        };
        if let Err(error) = committed {
            debug_line(
                LOG,
                &format!("the guest overlay could not be drawn: {error}"),
            );
            if !self.is_recreating_tree.get() && !self.is_tree_healthy() {
                self.needs_tree_recreate.set(true);
                let _ = self.recreate_composition();
            }
        }
    }

    // The window and its display.

    fn resized(&self) {
        let mut client = RECT::default();
        // SAFETY: a rectangle that lives for the call, and this thread's own window.
        if unsafe { GetClientRect(self.hwnd, &mut client) }.is_err() {
            return;
        }
        let size = Size {
            width: u32::try_from(client.right - client.left).unwrap_or(0),
            height: u32::try_from(client.bottom - client.top).unwrap_or(0),
        };
        if size.width == 0 || size.height == 0 {
            // Minimised: what stands stays as it was.
            return;
        }
        self.client.set(size);
        let scale = self.host.view(|kit| kit.scale());
        let bounds = Rect::new(
            0.0,
            0.0,
            scale.dip(i32::try_from(size.width).unwrap_or(0)),
            scale.dip(i32::try_from(size.height).unwrap_or(0)),
        );
        self.host.update(|kit| {
            let _ = kit.set_bounds(self.picture_group, bounds);
        });
        self.place();
        self.refresh_card();
        self.refresh_bar();
        self.refresh_mic_indicator();
    }

    /// The window moved: the presenter is told when it is on another monitor.
    fn moved(&self) {
        // SAFETY: a plain query of this thread's own window.
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        if self.monitor.borrow_mut().seen(monitor.0 as isize) {
            self.ask_display(true);
        }
    }

    /// The least the window is made: the least content on the display it stands on.
    fn least_size(&self, lparam: LPARAM) {
        // SAFETY: a plain query of this thread's own window.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let Ok((width, height)) = frame_size(LEAST_CONTENT, dpi) else {
            return;
        };
        // SAFETY: for this message the system passes the window's MINMAXINFO, valid for it.
        if let Some(info) = unsafe { (lparam.0 as *mut MINMAXINFO).as_mut() } {
            info.ptMinTrackSize.x = width;
            info.ptMinTrackSize.y = height;
        }
    }

    // The pointer.

    /// Where the pointer is read: in the picture the person sees, while the session runs and
    /// the window is not closing.
    fn pointer_layout(&self) -> Option<PictureLayout> {
        if self.closing.borrow().is_closing() || self.session.borrow().is_none() {
            return None;
        }
        let picture = self.shown.borrow().pointer_picture()?;
        PictureLayout::new(self.client.get(), picture)
    }

    /// Sends what the gesture made of the button, while the session runs and the window is
    /// not closing: closing, the core lets go of a held button itself.
    fn send(&self, sent: Option<PointerSend>) {
        if self.closing.borrow().is_closing() {
            return;
        }
        let (Some(sent), Some(session)) = (sent, self.session()) else {
            return;
        };
        session.pointer(sent.pixel.x, sent.pixel.y, sent.is_down);
    }

    fn pointer_moved(&self, at: (i32, i32), wparam: WPARAM, lparam: LPARAM) {
        if !self.gesture.borrow().is_held() && (self.host.is_capturing() || self.hit_bar(at)) {
            let handled = self.host.handle_message(WM_MOUSEMOVE, wparam, lparam);
            self.handle_kit_events(handled.events);
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
            return;
        }
        let Some(layout) = self.pointer_layout() else {
            return;
        };
        // SAFETY: a plain query.
        let is_active = unsafe { GetForegroundWindow() } == self.hwnd;
        let sent = self.gesture.borrow_mut().moved(at, &layout, is_active);
        self.send(sent);
    }

    fn pressed(&self, at: (i32, i32), msg: u32, wparam: WPARAM, lparam: LPARAM) {
        if self.hit_bar(at) {
            let handled = self.host.handle_message(msg, wparam, lparam);
            self.handle_kit_events(handled.events);
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
            return;
        }
        let Some(layout) = self.pointer_layout() else {
            return;
        };
        let sent = self.gesture.borrow_mut().pressed(at, &layout);
        if sent.is_some() {
            // SAFETY: this thread's own window takes the pointer while the button is held.
            unsafe { SetCapture(self.hwnd) };
        }
        self.send(sent);
    }

    fn released(&self, at: (i32, i32), wparam: WPARAM, lparam: LPARAM) {
        if !self.gesture.borrow().is_held() && (self.host.is_capturing() || self.hit_bar(at)) {
            let handled = self.host.handle_message(WM_LBUTTONUP, wparam, lparam);
            self.handle_kit_events(handled.events);
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
            return;
        }
        let layout = self.pointer_layout();
        let sent = self.gesture.borrow_mut().released(at, layout.as_ref());
        if sent.is_none() {
            return;
        }
        self.send(sent);
        // SAFETY: lets go of the capture this window took; the button is up already.
        let _ = unsafe { ReleaseCapture() };
    }

    /// The capture went elsewhere: a button that was held is let go where it was last.
    fn capture_lost(&self) {
        if self.host.is_capturing() {
            let handled = self
                .host
                .handle_message(WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
            self.handle_kit_events(handled.events);
        }
        let sent = self.gesture.borrow_mut().capture_lost();
        self.send(sent);
    }

    // The end.

    /// Closing disconnects the session and leaves the window up until the session reports
    /// its end, or the bound passes: the core lets go of a held button and says goodbye to
    /// the host first.
    fn close_requested(&self) {
        let has_session = self.session.borrow().is_some();
        let steps = self
            .closing
            .borrow_mut()
            .request(now_ms(), has_session, self.is_over.get());
        for step in steps {
            match step {
                CloseStep::EndSession => self.end_session(),
                CloseStep::Finish { .. } => {
                    self.finish();
                    return;
                }
            }
        }
        self.arm();
    }

    fn end_session(&self) {
        if let Some(session) = self.session() {
            session.disconnect();
        }
        if self.gesture.borrow().is_held() {
            // SAFETY: lets go of the capture this window took. Its loss lets the button go
            // here, and the core lets go of it at the host.
            let _ = unsafe { ReleaseCapture() };
        }
    }

    /// Takes the presenter down and destroys the window, hidden first: letting go of the
    /// presenter waits for its threads, for seconds, on this thread.
    fn finish(&self) {
        // SAFETY: this thread's own window.
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        if let Some(session) = self.session() {
            session.disconnect();
        }
        self.take_down(false);
        self.mailbox.shut();
        self.inbox.shut();
        // SAFETY: this thread's own window.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }

    /// Lets go of the presenter and the session's handle in the order the frame sink's
    /// header gives, then of the watch around the sink and of the session. The sound's
    /// output stops first, while the session is still there to be told, in
    /// `rdx_audio_output.h`'s order, which its thread keeps. No borrow is held: the
    /// presenter's `close` waits for its threads.
    fn take_down(&self, is_window_gone: bool) {
        self.stop_mic();
        self.stop_sound();
        self.stop_video(is_window_gone);
        let session = self.session.borrow_mut().take();
        drop(session);
    }

    fn stop_video(&self, is_window_gone: bool) {
        let presenter = self.video.presenter.take();
        let port = self.video.port.replace(null_mut());
        let parts = Parts {
            has_presenter: presenter.is_some(),
            has_port: !port.is_null(),
            is_window_gone,
        };
        for step in teardown(parts) {
            match (step, presenter) {
                (Step::DisplayLost, Some(presenter)) => presenter.display_lost(),
                (Step::ClosePresenter, Some(presenter)) => presenter.close(),
                (Step::DestroyPresenter, Some(presenter)) => presenter.destroy(),
                // SAFETY: the handle this window took from its session, detached once.
                (Step::DetachSink, _) => unsafe { rdx_viewer_session_detach_frame_sink(port) },
                (Step::ReleasePort, _) => {
                    let status = rdx_viewer_session_release_presenter_port(port);
                    if status != 0 {
                        debug_line(
                            LOG,
                            &format!("the presenter port was not given back ({status})"),
                        );
                    }
                }
                (_, None) => {}
            }
        }
        let watch = self.video.watch.borrow_mut().take();
        drop(watch);
        self.inbox.take();
    }

    fn connect_video(&self) {
        if !self.video.port.get().is_null() {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        if self.video.presenter.get().is_none() {
            let tree = self.tree.borrow();
            let Some(tree) = tree.as_ref() else {
                return;
            };
            let Ok(presenter) = Presenter::open(self.hwnd, tree, &self.inbox) else {
                return;
            };
            self.video.watch.replace(Some(Watch::around(
                presenter.sink(),
                Arc::clone(&self.mailbox),
            )));
            self.video.presenter.set(Some(presenter));
        }
        self.attach(&session);
    }

    /// The window is gone, by `finish` or by any other way.
    fn destroyed(&self) {
        self.is_gone.set(true);
        self.mailbox.shut();
        self.inbox.shut();
        // SAFETY: this thread's own window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER);
            let _ = KillTimer(Some(self.hwnd), VIDEO_TIMER);
        }
        if let Some(session) = self.session() {
            session.disconnect();
        }
        self.take_down(true);
        // The window procedure holds its own reference for the rest of this message, so the
        // window is not dropped under it.
        let window = GUESTS.with(|guests| guests.borrow_mut().remove(&(self.hwnd.0 as isize)));
        drop(window);
        if let Some(closed) = ON_CLOSED.with(Cell::get) {
            closed();
        }
    }
}

fn of(handle: isize) -> Option<Rc<GuestWindow>> {
    GUESTS.with(|guests| guests.borrow().get(&handle).cloned())
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(window) = of(hwnd.0 as isize) {
        let handled = catch_unwind(AssertUnwindSafe(|| window.message(msg, wparam, lparam)));
        match handled {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            // A panic must not cross into the system; the window's state cannot be trusted
            // any more, so the process ends here, as the session window's does.
            Err(_) => std::process::exit(101),
        }
    }
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
