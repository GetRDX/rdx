//! A window that shows one application's window of the host (`rdx stream`, the app-stream
//! design), by the rules of [`crate::window::app_stream`].
//!
//! The window loses its caption and none of RDX's controls stand over the picture, which
//! fills the client area: a small tab of its own just above the top edge shows the pill, which
//! then hangs over the picture until the tab, Escape or a click into it takes it down. The
//! sides and the bottom keep the system's resize borders, so its shadow and its rounded
//! corners stay the system's; the top, where the caption was, resizes from a band of the
//! picture. The host's window size becomes the window's, the person's resize is asked of the
//! host, and a press in the remote title bar moves the window once it travels, while a click
//! there goes to the host. When the session ends the window becomes a session window again,
//! which says why.
//!
//! Its caption is hidden, not gone: a bar of its own ([`super::app_caption`]) with the
//! application's icon and title and the minimise, maximise and close buttons comes up when the
//! pointer reaches the top edge of the picture, and goes a moment after the pointer left it.
//!
//! The window shows the application's own icon once the host sent it, and has a taskbar
//! button of the application's apart from RDX's ([`super::app_icon`]); both go with the look.
//!
//! As in the rest of the shell, no borrow of a cell is held across a call that sends the
//! window a message: the system's move loop runs inside `SendMessageW`.

use std::cell::{Cell, RefCell};

use rdx_viewer_core::facade::{
    pill_tab_label, AppWindow, AppWindowPhase, Button, EndedReason, SessionState,
};
use windows::core::HSTRING;
use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT, DWMWCP_ROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromWindow, ScreenToClient, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, EnableMenuItem, GetAncestor, GetClientRect, GetCursorPos, GetSystemMenu,
    GetWindowRect, IsIconic, IsWindowVisible, IsZoomed, KillTimer, PostMessageW, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, WindowFromPoint,
    GA_ROOTOWNER, HTCAPTION, HTCLIENT, HTTOP, HTTOPLEFT, HTTOPRIGHT, MF_BYCOMMAND, MF_ENABLED,
    MF_GRAYED, MINMAXINFO, NCCALCSIZE_PARAMS, SM_CXPADDEDBORDER, SM_CYSIZEFRAME, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE,
    SW_RESTORE, SW_SHOW, WM_CLOSE, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDOWN,
};

use super::app_caption::{AppCaption, CaptionCommand, CaptionView, CaptionWords};
use super::app_icon::{set_model_id, show_class_icons, StreamIcons};
use super::app_tab::AppTab;
use super::{now_ms, Shell, COMMAND_FULLSCREEN};
use crate::chrome::words::{CLOSE, MAXIMIZE, MINIMIZE, PRESS, RESTORE};
use crate::window::app_stream::{
    caption_place, caption_pointer, centred, kept_inside, pixels_of, points_of, stream_model_id,
    tab_place, title_bar_contains, top_edge_at, AppWindowSizing, Area, CaptionPointer,
    CaptionReveal, Edge, HostPoints, Points, TitleBarPress, MINIMUM_POINTS,
};
use crate::window::layout::Size;
use crate::window::win::bridge::debug_line;

/// The timer that looks at the host's window while the session shows one: a size the person
/// asked for is held against the host's states only so long, and the host's size wins after.
pub(super) const APP_TIMER: usize = 3;
const APP_PERIOD_MS: u32 = 250;

/// The timer that looks at the pointer while the window is the active one, so that the caption
/// bar comes up as the pointer reaches the top edge, which sends the window no message of its
/// own where the edge is the system's resize border.
pub(super) const CAPTION_TIMER: usize = 4;
const CAPTION_PERIOD_MS: u32 = 40;

/// What a screen reader calls the caption bar's buttons.
const CAPTION_WORDS: CaptionWords = CaptionWords {
    minimize: MINIMIZE,
    maximize: MAXIMIZE,
    restore: RESTORE,
    close: CLOSE,
    press: PRESS,
};

/// A press in the remote title bar that is still a click: where it is on the screen, and where
/// on the wire it goes if it stays one.
#[derive(Clone, Copy)]
pub(super) struct Press {
    press: TitleBarPress,
    wire: (u16, u16),
}

/// What a session window holds for one application's window.
#[derive(Default)]
pub(super) struct AppWindowState {
    /// The window has the application's look: no caption, the picture filling it.
    is_on: Cell<bool>,
    /// It took the host's first size and shows: from here on a resize may be the person's.
    is_shown: Cell<bool>,
    sizing: RefCell<AppWindowSizing>,
    /// The system's move or resize loop runs.
    is_live_resizing: Cell<bool>,
    /// The window is giving itself a size: no resize meanwhile is the person's.
    is_applying: Cell<bool>,
    press: Cell<Option<Press>>,
    /// The title the window shows.
    title: RefCell<String>,
    /// The client area's size in points, as it last was.
    points: Cell<Option<Points>>,
    /// The tab on the top edge that shows and hides the pill.
    tab: AppTab,
    /// The caption bar that comes up at the top edge, and when it shows.
    caption: AppCaption,
    caption_reveal: RefCell<CaptionReveal>,
    /// The application's icon as the core gave it, once it did.
    icon_png: RefCell<Option<Vec<u8>>>,
    /// The icons the window shows of it.
    icons: RefCell<Option<StreamIcons>>,
    /// The DPI the icons were last made for, 0 before.
    icon_dpi: Cell<u32>,
    /// The window has the application's taskbar id.
    has_model_id: Cell<bool>,
}

fn host_points(window: &AppWindow) -> HostPoints {
    HostPoints {
        width: window.width_pt,
        height: window.height_pt,
    }
}

/// A screen position from a non-client mouse message's `lparam`.
fn screen_point(lparam: LPARAM) -> POINT {
    POINT {
        x: i32::from(lparam.0 as u16 as i16),
        y: i32::from((lparam.0 >> 16) as u16 as i16),
    }
}

fn screen_lparam(point: POINT) -> LPARAM {
    let packed = |value: i32| (value as i16 as u16) as isize;
    LPARAM(packed(point.x) | (packed(point.y) << 16))
}

fn signed(pixels: u32) -> i32 {
    i32::try_from(pixels).unwrap_or(i32::MAX)
}

fn unsigned(pixels: i32) -> u32 {
    u32::try_from(pixels).unwrap_or(0)
}

/// What the window's frame adds to its client area at each side, in pixels.
#[derive(Clone, Copy, Default)]
struct Insets {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Insets {
    fn wide(self) -> i32 {
        self.left + self.right
    }

    fn high(self) -> i32 {
        self.top + self.bottom
    }
}

impl Shell {
    pub(super) fn is_app_look(&self) -> bool {
        self.app.is_on.get()
    }

    fn dpi(&self) -> u32 {
        // SAFETY: a plain query of this thread's own window.
        unsafe { GetDpiForWindow(self.hwnd) }.max(1)
    }

    /// The thickness of the system's resize border on this display, which the top band takes.
    fn frame_thickness(&self) -> i32 {
        let dpi = self.dpi();
        // SAFETY: plain queries.
        unsafe {
            GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
        }
    }

    fn insets(&self) -> Insets {
        let (mut window, mut client) = (RECT::default(), RECT::default());
        let mut origin = POINT::default();
        // SAFETY: rectangles and a point that live for the calls; this thread's own window.
        let is_read = unsafe {
            GetWindowRect(self.hwnd, &mut window).is_ok()
                && GetClientRect(self.hwnd, &mut client).is_ok()
                && ClientToScreen(self.hwnd, &mut origin).as_bool()
        };
        if !is_read {
            return Insets::default();
        }
        Insets {
            left: origin.x - window.left,
            top: origin.y - window.top,
            right: window.right - (origin.x + client.right),
            bottom: window.bottom - (origin.y + client.bottom),
        }
    }

    /// The work area of the monitor the window is on.
    fn work_area(&self) -> Option<Area> {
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
        is_known.then_some(Area {
            left: monitor.rcWork.left,
            top: monitor.rcWork.top,
            right: monitor.rcWork.right,
            bottom: monitor.rcWork.bottom,
        })
    }

    /// The points a client area may have in `work`, with the window's frame around it.
    fn available(&self, work: Area, insets: Insets) -> Points {
        let size = Size {
            width: unsigned(work.right - work.left - insets.wide()),
            height: unsigned(work.bottom - work.top - insets.high()),
        };
        points_of(size, self.dpi())
    }

    /// The window's own size for a client area of `client` pixels.
    fn frame_size(client: Size, insets: Insets) -> Size {
        Size {
            width: unsigned(signed(client.width).saturating_add(insets.wide())),
            height: unsigned(signed(client.height).saturating_add(insets.high())),
        }
    }

    /// Gives the window `frame`, its top left at `at`, as its own size: what it takes from
    /// the host, which no resize of this asks back.
    fn apply_frame(&self, at: (i32, i32), frame: Size) {
        self.app.is_applying.set(true);
        // SAFETY: this thread's own window.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                at.0,
                at.1,
                signed(frame.width),
                signed(frame.height),
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        self.app.is_applying.set(false);
    }

    fn frame_changed(&self) {
        // SAFETY: this thread's own window: its frame is asked for again.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    fn set_corners(&self, preference: DWM_WINDOW_CORNER_PREFERENCE) {
        // SAFETY: a value that lives for the call, of the size given. Windows before 11 do
        // not know the attribute and refuse it, which leaves their square corners.
        let _ = unsafe {
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&preference).cast(),
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            )
        };
    }

    fn enable_fullscreen_command(&self, is_enabled: bool) {
        let flag = if is_enabled { MF_ENABLED } else { MF_GRAYED };
        // SAFETY: the window's own system menu.
        unsafe {
            let menu = GetSystemMenu(self.hwnd, false);
            let _ = EnableMenuItem(menu, COMMAND_FULLSCREEN as u32, MF_BYCOMMAND | flag);
        }
    }

    fn set_title(&self, text: String) {
        if *self.app.title.borrow() == text {
            return;
        }
        let shown = HSTRING::from(text.as_str());
        self.app.title.replace(text);
        // SAFETY: this thread's own window, and a string that lives for the call.
        let _ = unsafe { SetWindowTextW(self.hwnd, &shown) };
    }

    /// The session was adopted: a session for one application's window takes its look while
    /// the window is hidden, and shows once the host shows the window and a picture came.
    /// Any other shows at once.
    pub(super) fn after_adopt(&self, is_app_stream: bool) {
        if is_app_stream {
            self.enter_app_look();
        } else {
            self.reveal();
        }
    }

    fn reveal(&self) {
        // SAFETY: this thread's own window.
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
        }
    }

    fn enter_app_look(&self) {
        if self.app.is_on.replace(true) {
            return;
        }
        // SAFETY: this thread's own window; it shows once it has the host's size.
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.take_model_id();
        self.chrome.set_app_stream(true, now_ms());
        self.enable_fullscreen_command(false);
        self.set_corners(DWMWCP_ROUND);
        self.frame_changed();
        // SAFETY: a timer of this thread's own window.
        unsafe { SetTimer(Some(self.hwnd), APP_TIMER, APP_PERIOD_MS, None) };
        self.refresh_chrome();
        self.app_window_changed();
    }

    /// The session is over: the window becomes a session window again, which says why, unless
    /// the person closed it, when it goes.
    pub(super) fn app_session_over(&self, state: SessionState) {
        let is_persons_close = matches!(
            state,
            SessionState::Ended {
                reason: EndedReason::Closed
            }
        );
        if !self.is_app_look() || is_persons_close || self.closing.borrow().is_closing() {
            return;
        }
        self.leave_app_look();
        self.reveal();
    }

    /// The caption bar goes with its timer: when the window leaves the look, and when it is
    /// destroyed while still in it.
    pub(super) fn caption_gone(&self) {
        // SAFETY: stops this thread's own window's timer.
        let _ = unsafe { KillTimer(Some(self.hwnd), CAPTION_TIMER) };
        self.app.caption.destroy();
    }

    fn leave_app_look(&self) {
        if !self.app.is_on.replace(false) {
            return;
        }
        if self.app.press.take().is_some() {
            // SAFETY: lets go of the capture a press in the title bar took, which no release
            // will now end.
            let _ = unsafe { ReleaseCapture() };
        }
        // SAFETY: stops this thread's own window's timer.
        let _ = unsafe { KillTimer(Some(self.hwnd), APP_TIMER) };
        self.caption_gone();
        self.app.caption_reveal.take();
        self.app.tab.destroy();
        self.app_window_gone();
        self.chrome.set_app_stream(false, now_ms());
        self.enable_fullscreen_command(true);
        self.set_corners(DWMWCP_DEFAULT);
        self.set_title(self.title.clone());
        self.frame_changed();
        self.place();
        self.refresh_chrome();
    }

    /// The host's state of its window, or the timer: the window takes the host's title and
    /// size, and shows the first time it may.
    pub(super) fn app_window_changed(&self) {
        if !self.is_app_look() {
            return;
        }
        self.app_icon_follow();
        let Some(window) = self.session().and_then(|session| session.app_window()) else {
            return;
        };
        // An opening window has no size yet, and the end of one is the session's state.
        if window.phase != AppWindowPhase::Shown {
            return;
        }
        let title = if window.title.is_empty() {
            self.title.clone()
        } else {
            window.title.clone()
        };
        self.set_title(title);
        let host = host_points(&window);
        if self.app.is_shown.get() {
            self.take_host_size(host);
        } else if self.picture.borrow().placed().is_some() {
            self.first_show(host);
        }
    }

    /// Takes the host's size, centred in the work area, and shows: neither resize is the
    /// person's.
    fn first_show(&self, host: HostPoints) {
        let Some(work) = self.work_area() else {
            return;
        };
        let insets = self.insets();
        let dpi = self.dpi();
        let current = points_of(self.client.get(), dpi);
        let available = self.available(work, insets);
        let target = self
            .app
            .sizing
            .borrow_mut()
            .target(host, current, available, false, now_ms())
            .unwrap_or(current);
        let frame = Self::frame_size(pixels_of(target, dpi), insets);
        self.apply_frame(centred(frame, work), frame);
        self.app
            .points
            .set(Some(points_of(self.client.get(), self.dpi())));
        self.app.is_shown.set(true);
        self.reveal();
        self.app_tab_follow();
    }

    /// The host's window has `host` points: the window takes them, keeping its top left as
    /// far as the work area lets it, unless the person holds it or asked for another size.
    fn take_host_size(&self, host: HostPoints) {
        // SAFETY: plain queries of this thread's own window.
        let is_set_by_system =
            unsafe { IsZoomed(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() };
        let Some(work) = self.work_area().filter(|_| !is_set_by_system) else {
            return;
        };
        let insets = self.insets();
        let dpi = self.dpi();
        let current = points_of(self.client.get(), dpi);
        let available = self.available(work, insets);
        let is_live = self.app.is_live_resizing.get();
        let target =
            self.app
                .sizing
                .borrow_mut()
                .target(host, current, available, is_live, now_ms());
        let Some(target) = target else {
            return;
        };
        let frame = Self::frame_size(pixels_of(target, dpi), insets);
        let mut rect = RECT::default();
        // SAFETY: a rectangle that lives for the call; this thread's own window.
        if unsafe { GetWindowRect(self.hwnd, &mut rect) }.is_err() {
            return;
        }
        self.apply_frame(kept_inside((rect.left, rect.top), frame, work), frame);
    }

    /// The client area became `client`: a size the person gave the window is asked of the
    /// host.
    pub(super) fn app_resized(&self, client: Size) {
        if !self.is_app_look() || !self.app.is_shown.get() || self.is_minimised.get() {
            return;
        }
        let points = points_of(client, self.dpi());
        self.app.points.set(Some(points));
        if self.app.is_applying.get() {
            return;
        }
        let asked = self.app.sizing.borrow_mut().resized(points, now_ms());
        let (Some(asked), Some(session)) = (asked, self.session()) else {
            return;
        };
        if let Err(error) = session.request_app_window_size(asked.width, asked.height) {
            debug_line("app_window", &error.to_string());
        }
    }

    /// The window moved to a display of another scale: it keeps its points, which asks the
    /// host for nothing. `apply_suggested` gives the window the system's rectangle first.
    pub(super) fn app_rescaled(&self, apply_suggested: impl FnOnce()) {
        let points = self.app.points.get();
        self.app.is_applying.set(true);
        apply_suggested();
        self.app.is_applying.set(false);
        let (Some(points), true) = (points, self.app.is_shown.get()) else {
            return;
        };
        let mut rect = RECT::default();
        // SAFETY: a rectangle that lives for the call; this thread's own window.
        if unsafe { GetWindowRect(self.hwnd, &mut rect) }.is_err() {
            return;
        }
        let frame = Self::frame_size(pixels_of(points, self.dpi()), self.insets());
        self.apply_frame((rect.left, rect.top), frame);
    }

    pub(super) fn live_resize(&self, is_live: bool) {
        self.app.is_live_resizing.set(is_live);
        if is_live {
            self.app_caption_follow();
        } else {
            // What the host said while the person held the window is taken now.
            self.app_window_changed();
        }
    }

    /// `WM_NCCALCSIZE` in the application's look: the system's borders at the sides and the
    /// bottom, and no caption. A maximised window reaches past its monitor by the border, which
    /// the top keeps out of the client area.
    pub(super) fn app_frame(&self, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let proposed: *mut RECT = if wparam.0 != 0 {
            // SAFETY: with `wparam` set, `lparam` points to the message's parameters, whose
            // first rectangle is the window's proposed one.
            unsafe { std::ptr::addr_of_mut!((*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]) }
        } else {
            lparam.0 as *mut RECT
        };
        // SAFETY: the rectangle the system passes for this message, read before and written
        // after its default handling, which holds no reference to it.
        unsafe {
            let top = (*proposed).top;
            let _ = DefWindowProcW(self.hwnd, WM_NCCALCSIZE, wparam, lparam);
            let inset = if IsZoomed(self.hwnd).as_bool() {
                self.frame_thickness()
            } else {
                0
            };
            (*proposed).top = top + inset;
        }
        LRESULT(0)
    }

    /// `WM_NCHITTEST` in the application's look: the system's answer, and where it says the
    /// client area, the top band resizes the window.
    pub(super) fn app_hit_test(&self, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // SAFETY: the default handling of this window's own message.
        let hit = unsafe { DefWindowProcW(self.hwnd, WM_NCHITTEST, wparam, lparam) };
        // SAFETY: a plain query of this thread's own window.
        let is_maximised = unsafe { IsZoomed(self.hwnd) }.as_bool();
        if hit.0 != HTCLIENT as isize || is_maximised {
            return hit;
        }
        let mut point = screen_point(lparam);
        // SAFETY: a point that lives for the call; this thread's own window.
        if !unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool() {
            return hit;
        }
        let band = self.frame_thickness();
        let width = signed(self.client.get().width);
        match top_edge_at((point.x, point.y), width, band, band * 2) {
            Edge::Top => LRESULT(HTTOP as isize),
            Edge::TopLeft => LRESULT(HTTOPLEFT as isize),
            Edge::TopRight => LRESULT(HTTOPRIGHT as isize),
            Edge::None => hit,
        }
    }

    /// `WM_GETMINMAXINFO` in the application's look: the least size is the application's
    /// least in points, with the frame around it.
    pub(super) fn app_min_size(&self, lparam: LPARAM) {
        let least = pixels_of(
            Points {
                width: MINIMUM_POINTS,
                height: MINIMUM_POINTS,
            },
            self.dpi(),
        );
        let frame = Self::frame_size(least, self.insets());
        // SAFETY: for this message `lparam` points to the structure the system fills.
        unsafe {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT {
                x: signed(frame.width),
                y: signed(frame.height),
            };
        }
    }

    /// The window gained or lost the person's activation: an application's window carries
    /// the clipboard text with it, and the core decides what moves.
    pub(super) fn app_focus_changed(&self, is_active: bool) {
        // A window hidden while it takes its look is deactivated by that, before anyone saw it.
        // SAFETY: a plain query of this thread's own window.
        if !self.is_app_look() || !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            return;
        }
        if let Some(session) = self.session() {
            session.app_window_focus_changed(is_active);
        }
        self.app_caption_arm(is_active);
    }

    // The application's icon and taskbar button.

    /// The window, still hidden, takes the application's taskbar id, so that its button is
    /// the application's when it shows.
    fn take_model_id(&self) {
        let Some(app) = self.session().and_then(|session| session.app_stream_id()) else {
            return;
        };
        // Set before the write: one that fails after it wrote part of the store (the
        // pinning flag) must still be cleared when the window goes.
        self.app.has_model_id.set(true);
        if let Err(error) = set_model_id(self.hwnd, Some(&stream_model_id(&app))) {
            debug_line("app_model_id", &error.to_string());
        }
    }

    /// The window shows the application's icon once the core has it, made again for a
    /// display of another scale. One Windows does not make leaves the class's icon.
    fn app_icon_follow(&self) {
        let dpi = self.dpi();
        if self.app.icon_dpi.get() == dpi {
            return;
        }
        let kept = self.app.icon_png.borrow().clone();
        let Some(png) = kept.or_else(|| self.session()?.app_window_icon()) else {
            return;
        };
        self.app.icon_dpi.set(dpi);
        let icons = StreamIcons::of_png(&png, dpi);
        self.app.icon_png.replace(Some(png));
        let Some(icons) = icons else {
            debug_line("app_icon", "Windows made no icon of the application's");
            return;
        };
        icons.show_on(self.hwnd);
        // The icons shown before are destroyed only now that the window shows others.
        let shown_before = self.app.icons.replace(Some(icons));
        drop(shown_before);
    }

    /// The application's icon and taskbar button go: the window shows its class's icon and
    /// is RDX's again. Before the window leaves the look, and before it is destroyed.
    pub(super) fn app_window_gone(&self) {
        if let Some(icons) = self.app.icons.take() {
            show_class_icons(self.hwnd);
            drop(icons);
        }
        self.app.icon_png.take();
        self.app.icon_dpi.set(0);
        if self.app.has_model_id.replace(false) {
            if let Err(error) = set_model_id(self.hwnd, None) {
                debug_line("app_model_id", &error.to_string());
            }
        }
    }

    // The tab.

    /// The tab follows the window: it stands on the picture's top edge while the window shows
    /// the application's window, and hides while the window is hidden or minimised. It says
    /// what a press does now.
    pub(super) fn app_tab_follow(&self) {
        // SAFETY: plain queries of this thread's own window.
        let is_on_screen =
            unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() };
        if !self.is_app_look() || !self.app.is_shown.get() || !is_on_screen {
            self.app.tab.hide();
            return;
        }
        let (Some(client), Some(work)) = (self.client_on_screen(), self.work_area()) else {
            return;
        };
        // SAFETY: a plain query of this thread's own window.
        let is_maximised = unsafe { IsZoomed(self.hwnd) }.as_bool();
        let place = tab_place(client, work, is_maximised, self.dpi());
        let label = pill_tab_label(self.chrome.is_pinned());
        if let Err(error) = self.app.tab.show(self.hwnd, place, &label) {
            debug_line("app_tab", &error.to_string());
        }
    }

    /// The client area on the screen, in pixels.
    fn client_on_screen(&self) -> Option<Area> {
        let mut client = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: a rectangle and a point that live for the calls; this thread's own window.
        let is_read = unsafe {
            GetClientRect(self.hwnd, &mut client).is_ok()
                && ClientToScreen(self.hwnd, &mut origin).as_bool()
        };
        is_read.then_some(Area {
            left: origin.x,
            top: origin.y,
            right: origin.x + client.right,
            bottom: origin.y + client.bottom,
        })
    }

    /// The tab was pressed: a pinned pill goes, and otherwise the pill shows, pinned and with
    /// the keyboard in it, as the chord does. The window takes the keyboard first if another
    /// one had it.
    pub(super) fn app_tab_pressed(&self) {
        if !self.is_app_look() || self.closing.borrow().is_closing() {
            return;
        }
        if self.chrome.is_pinned() {
            self.leave_pill();
            return;
        }
        // SAFETY: this process has the pointer's press, so it may bring its own window forward.
        let _ = unsafe { SetForegroundWindow(self.hwnd) };
        self.pill_chord();
    }

    // The caption bar.

    /// The window is the active one, shows, and nothing holds the pointer: no drag or resize of
    /// the window, no button held over the picture and no close under way.
    fn is_caption_allowed(&self) -> bool {
        // SAFETY: plain queries of this thread's own window.
        let is_on_screen =
            unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() };
        self.is_app_look()
            && self.app.is_shown.get()
            && self.is_active.get()
            && is_on_screen
            && !self.app.is_live_resizing.get()
            && self.app.press.get().is_none()
            && !self.buttons.borrow().is_any_down()
            && !self.closing.borrow().is_closing()
    }

    /// Where the pointer is against the bar and its edge. A window of another application
    /// over the edge is not the edge, and a button of the bar held down keeps the bar up
    /// wherever the pointer went.
    fn caption_pointer_now(&self, client: Area, dpi: u32) -> CaptionPointer {
        if self.app.caption.has_press() {
            return CaptionPointer::Bar;
        }
        let mut at = POINT::default();
        // SAFETY: a point that lives for the call.
        if unsafe { GetCursorPos(&mut at) }.is_err() {
            return CaptionPointer::Away;
        }
        let pointer = caption_pointer((at.x, at.y), client, dpi);
        // SAFETY: plain queries; a window the point is not over gives an invalid handle, whose
        // owner is no window of ours.
        let is_ours = pointer == CaptionPointer::Away
            || unsafe { GetAncestor(WindowFromPoint(at), GA_ROOTOWNER) } == self.hwnd;
        if is_ours {
            pointer
        } else {
            CaptionPointer::Away
        }
    }

    /// The caption bar follows the pointer and the window: it comes up when the pointer
    /// reaches the top edge, stays while the pointer is on it, goes a moment after the pointer
    /// left it, and goes at once where the window is not fit for it.
    pub(super) fn app_caption_follow(&self) {
        let dpi = self.dpi();
        let client = self
            .client_on_screen()
            .filter(|_| self.is_caption_allowed());
        let pointer = client.map_or(CaptionPointer::Away, |client| {
            self.caption_pointer_now(client, dpi)
        });
        let is_shown =
            self.app
                .caption_reveal
                .borrow_mut()
                .update(client.is_some(), pointer, now_ms());
        let Some(client) = client.filter(|_| is_shown) else {
            self.app.caption.hide();
            return;
        };
        // SAFETY: a plain query of this thread's own window.
        let is_maximised = unsafe { IsZoomed(self.hwnd) }.as_bool();
        let title = self.app.title.borrow().clone();
        let view = CaptionView {
            place: caption_place(client, dpi),
            dpi,
            through: if is_maximised {
                0
            } else {
                self.frame_thickness()
            },
            is_maximised,
            title: &title,
            words: CAPTION_WORDS,
        };
        match self.app.caption.show(self.hwnd, &view) {
            // The tab stands over the bar where the bar covers its place.
            Ok(true) => self.app.tab.raise(),
            Ok(false) => {}
            Err(error) => debug_line("app_caption", &error.to_string()),
        }
    }

    /// The window became the active one or stopped being it: the timer that looks at the
    /// pointer runs only while it is.
    fn app_caption_arm(&self, is_active: bool) {
        // SAFETY: a timer of this thread's own window.
        unsafe {
            if is_active {
                SetTimer(Some(self.hwnd), CAPTION_TIMER, CAPTION_PERIOD_MS, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), CAPTION_TIMER);
            }
        }
        if !is_active {
            self.app_caption_follow();
        }
    }

    /// A press on the caption bar: the bar asks, and the window does what it does for the
    /// caption of any window.
    pub(super) fn app_caption_command(&self, code: usize) {
        let Some(command) = CaptionCommand::from_code(code) else {
            return;
        };
        if !self.is_app_look() || self.closing.borrow().is_closing() {
            return;
        }
        // SAFETY: this thread's own window; each is what the system's caption does.
        unsafe {
            match command {
                CaptionCommand::Minimize => {
                    let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                }
                CaptionCommand::ToggleMaximize => {
                    let show = if IsZoomed(self.hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    };
                    let _ = ShowWindow(self.hwnd, show);
                }
                CaptionCommand::Close => {
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                CaptionCommand::Drag => {
                    let mut point = POINT::default();
                    if GetCursorPos(&mut point).is_ok() {
                        self.system_move(point);
                    }
                }
            }
        }
    }

    // The remote title bar.

    /// A primary press at `at` over the picture, `wire` on the wire: in the remote title bar
    /// it waits to be a click or a drag, and goes nowhere yet.
    pub(super) fn starts_title_press(&self, at: (i32, i32), wire: (u16, u16)) -> bool {
        if !self.is_app_look() || !self.app.is_shown.get() || self.buttons.borrow().is_any_down() {
            return false;
        }
        let Some(window) = self.session().and_then(|session| session.app_window()) else {
            return false;
        };
        let client_height = f64::from(self.client.get().height);
        let is_in_bar = title_bar_contains(
            f64::from(at.1),
            window.title_bar_pt,
            host_points(&window),
            client_height,
        );
        let mut start = POINT::default();
        // SAFETY: a point that lives for the call.
        if !is_in_bar || unsafe { GetCursorPos(&mut start) }.is_err() {
            return false;
        }
        self.app.press.set(Some(Press {
            press: TitleBarPress::new((start.x, start.y)),
            wire,
        }));
        // SAFETY: this thread's own window takes the pointer for the press.
        unsafe { SetCapture(self.hwnd) };
        true
    }

    /// The pointer moved while a press in the title bar waits: once it travelled far enough,
    /// the system moves the window from here. Whether the move was the press's.
    pub(super) fn title_press_moved(&self) -> bool {
        let Some(mut pending) = self.app.press.get() else {
            return false;
        };
        let mut point = POINT::default();
        // SAFETY: a point that lives for the call.
        if unsafe { GetCursorPos(&mut point) }.is_err() {
            return true;
        }
        if !pending.press.moved((point.x, point.y), self.dpi()) {
            self.app.press.set(Some(pending));
            return true;
        }
        self.app.press.set(None);
        self.system_move(point);
        true
    }

    /// Lets go of any capture, then asks for the system's move loop as a press on a caption
    /// does; it returns when the button is let go. No borrow is held.
    fn system_move(&self, from: POINT) {
        // SAFETY: this thread's own window, and a capture it may hold.
        unsafe {
            let _ = ReleaseCapture();
            SendMessageW(
                self.hwnd,
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(screen_lparam(from)),
            );
        }
    }

    /// The primary button was let go while a press in the title bar waits: it was a click,
    /// which goes to the host where it was pressed. Whether the release was the press's.
    pub(super) fn title_press_released(&self) -> bool {
        let Some(pending) = self.app.press.take() else {
            return false;
        };
        // SAFETY: lets go of the press's capture.
        let _ = unsafe { ReleaseCapture() };
        if let Some(session) = self.session() {
            let (x, y) = pending.wire;
            session.button(Button::Primary, true, x, y);
            session.button(Button::Primary, false, x, y);
        }
        true
    }

    /// The capture went elsewhere: a press that waits is nothing.
    pub(super) fn title_press_lost(&self) {
        self.app.press.set(None);
    }
}
