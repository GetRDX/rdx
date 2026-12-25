//! The notice a Windows host shows on its own screen while that screen is viewed through RDX
//! (`rdx_words::viewing`): an owner's device, a browser through Web Connect or a guest through
//! a link. It is the host process's own window, so it shows whether or not the RDX app is
//! open, as RDX Host's panel does on a Mac (`native/viewing_notice.m`).
//!
//! A small window at the top of the primary display's work area, above other windows, that
//! never takes the keyboard focus. Minimize turns it into a pill that opens it again when
//! clicked; nothing hides it while the screen is viewed. An owner's device's session can be
//! ended from it (Disconnect), which the host's loop picks up at its next turn.
//!
//! The window is kept out of every capture of the screen (`WDA_EXCLUDEFROMCAPTURE`, Windows 10
//! version 2004 and later): the person at this PC sees it, the viewer is not shown it.
//!
//! A viewer's pointer passes through the notice, since the viewer does not see it: the host
//! marks its own injected mouse input (`VIEWER_INPUT`, set in `rdx-win-desktop`'s
//! `desktop.cpp`), and a low-level mouse hook makes the window click-through
//! (`WS_EX_TRANSPARENT`) for each such event before Windows decides which window it reaches,
//! and takes clicks again for the person's own mouse.
//!
//! The window lives on a thread of its own with its own message loop, so the host's loop never
//! waits on it: the loop says who views the screen and the thread draws it.

use rdx_words::viewing::{self, Viewer};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    FrameRect, GetDC, GetStockObject, InvalidateRect, ReleaseDC, RoundRect, SelectObject,
    SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, DT_CALCRECT, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    FW_MEDIUM, FW_NORMAL, HDC, HFONT, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
    SetWindowsHookExW, ShowWindow, SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx,
    GWL_EXSTYLE, HWND_TOPMOST, IDC_ARROW, LLMHF_INJECTED, LWA_ALPHA, MA_NOACTIVATE, MSG,
    MSLLHOOKSTRUCT, SPI_GETWORKAREA, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WH_MOUSE_LL, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_PAINT, WM_SETTINGCHANGE, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// The host's loop said who views the screen now.
const WM_VIEWER: u32 = WM_APP + 1;

/// The `dwExtraInfo` the host gives the mouse input it injects for a viewer
/// (`kRdxViewerInput` in `crates/rdx-win-desktop/native/desktop.cpp`).
const VIEWER_INPUT: usize = 0x5244_5849;

/// Windows 11's rounded corners for a window (`DWMWA_WINDOW_CORNER_PREFERENCE`,
/// `DWMWCP_ROUND`); Windows 10 ignores the attribute and keeps square ones.
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_ROUND: u32 = 2;

/// What the host's loop and the notice's thread share.
struct Shared {
    /// The notice's window, 0 until the thread made it.
    window: AtomicIsize,
    /// Who views the screen now and whether their remote microphone is active.
    viewer: Mutex<(Option<Viewer>, bool)>,
    /// The person chose Disconnect, and the loop has not taken it yet.
    disconnect: AtomicBool,
}

/// The notice, from the host's loop's side.
pub(crate) struct ViewingNotice {
    shared: Arc<Shared>,
    /// Last state sent to the thread so only changes wake it.
    said: (Option<Viewer>, bool),
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ViewingNotice {
    /// Starts the notice's thread, which shows nothing until someone views the screen. A host
    /// whose thread could not start says so once and goes on hosting without the notice.
    pub(crate) fn start() -> Self {
        let shared = Arc::new(Shared {
            window: AtomicIsize::new(0),
            viewer: Mutex::new((None, false)),
            disconnect: AtomicBool::new(false),
        });
        let theirs = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("rdx-viewing-notice".into())
            .spawn(move || run(theirs))
            .map_err(|_| eprintln!("viewing_notice start=failed"))
            .ok();
        Self {
            shared,
            said: (None, false),
            thread,
        }
    }

    /// Shows the notice for `viewer` (updating live when `mic_active` toggles), or closes it.
    pub(crate) fn show(&mut self, viewer: Option<Viewer>, mic_active: bool) {
        let next = (viewer, viewer.is_some() && mic_active);
        if next == self.said {
            return;
        }
        self.said = next;
        *self
            .shared
            .viewer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next;
        if viewer.is_none() {
            // A Disconnect chosen as the session ended has nothing left to end.
            self.shared.disconnect.store(false, Ordering::Release);
        }
        let window = self.shared.window.load(Ordering::Acquire);
        if window != 0 {
            // SAFETY: the window is the thread's and lives until the thread ends, which only
            // this value's drop asks of it; a message to a window that is gone fails harmlessly.
            unsafe { PostMessageW(window as HWND, WM_VIEWER, 0, 0) };
        }
    }

    /// Whether the person chose Disconnect since this was last asked.
    pub(crate) fn take_disconnect(&self) -> bool {
        self.shared.disconnect.swap(false, Ordering::AcqRel)
    }
}

impl Drop for ViewingNotice {
    fn drop(&mut self) {
        let window = self.shared.window.load(Ordering::Acquire);
        if window != 0 {
            // SAFETY: as in `show`.
            unsafe { PostMessageW(window as HWND, WM_CLOSE, 0, 0) };
        }
        // Not joined: a thread that never made its window has no loop to end, and the
        // process is leaving in any case.
        drop(self.thread.take());
    }
}

/// What the notice's thread keeps of its window.
struct Notice {
    shared: Arc<Shared>,
    viewer: Option<Viewer>,
    mic_active: bool,
    is_minimized: bool,
    /// Where Disconnect and Minimize are drawn now, in the window's own pixels.
    disconnect: Option<Area>,
    minimize: Option<Area>,
}

/// A rectangle in the window's own pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Area {
    fn rect(self) -> RECT {
        RECT {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }

    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

thread_local! {
    /// The notice's window, for the mouse hook on the same thread.
    static WINDOW: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static NOTICE: RefCell<Option<Notice>> = const { RefCell::new(None) };
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn run(shared: Arc<Shared>) {
    let class = wide("RdxViewingNotice");
    // SAFETY: plain Win32 calls on this thread's own window; every pointer outlives its call.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let registered = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        if RegisterClassW(&registered) == 0 {
            eprintln!("viewing_notice window=failed");
            return;
        }
        let title = wide(viewing::TITLE);
        let window = CreateWindowExW(
            // Layered, so that WS_EX_TRANSPARENT lets a viewer's clicks through it.
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if window.is_null() {
            eprintln!("viewing_notice window=failed");
            return;
        }
        SetLayeredWindowAttributes(window, 0, 255, LWA_ALPHA);
        // Before Windows 10 version 2004 the call fails and the viewer sees the notice too.
        if SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) == 0 {
            eprintln!("viewing_notice capture_excluded=no");
        }
        let corner = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        NOTICE.with(|notice| {
            *notice.borrow_mut() = Some(Notice {
                shared: Arc::clone(&shared),
                viewer: None,
                mic_active: false,
                is_minimized: false,
                disconnect: None,
                minimize: None,
            })
        });
        // Published before the viewer is read, so a viewer said meanwhile is either read here
        // or posted to the window.
        shared.window.store(window as isize, Ordering::Release);
        WINDOW.with(|cell| cell.set(window));
        // Without the hook a viewer's click on the notice's spot is taken by the notice.
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), instance, 0);
        if hook.is_null() {
            eprintln!("viewing_notice viewer_pointer_through=no");
        }
        apply_viewer(window);
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if !hook.is_null() {
            UnhookWindowsHookEx(hook);
        }
        WINDOW.with(|cell| cell.set(std::ptr::null_mut()));
        shared.window.store(0, Ordering::Release);
    }
}

/// Takes who views the screen from the loop's word, and shows or hides the window for it.
fn apply_viewer(window: HWND) {
    let shown = NOTICE.with(|notice| {
        let mut notice = notice.borrow_mut();
        let notice = notice.as_mut()?;
        let (viewer, mic_active) = *notice
            .shared
            .viewer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A notice that opens again opens in full.
        if notice.viewer.is_none() {
            notice.is_minimized = false;
        }
        notice.viewer = viewer;
        notice.mic_active = mic_active;
        Some(viewer.is_some())
    });
    match shown {
        Some(true) => {
            place(window);
            // SAFETY: this thread's window.
            unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
        }
        Some(false) => {
            // SAFETY: this thread's window.
            unsafe { ShowWindow(window, SW_HIDE) };
        }
        None => {}
    }
}

/// Sizes in the window's own pixels at `scale` (its DPI over 96).
fn px(value: i32, scale: f32) -> i32 {
    (value as f32 * scale).round() as i32
}

const TITLE_HEIGHT: i32 = 15;
const DETAIL_HEIGHT: i32 = 12;
const PILL_HEIGHT: i32 = 12;

fn font(height: i32, weight: i32, scale: f32) -> HFONT {
    let face = wide("Segoe UI");
    // SAFETY: a plain GDI call; the face name outlives it.
    unsafe {
        CreateFontW(
            -px(height, scale),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        )
    }
}

/// The width `text` takes in `font` on `dc`.
fn text_width(dc: HDC, font: HFONT, text: &str) -> i32 {
    let text = wide(text);
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a plain GDI call on a device context this thread holds.
    unsafe {
        let old = SelectObject(dc, font);
        DrawTextW(
            dc,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(dc, old);
    }
    rect.right - rect.left
}

/// What the notice measures of its words, in the window's own pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Measured {
    title: i32,
    detail: i32,
    disconnect: Option<i32>,
    minimize: i32,
    pill: i32,
}

/// Where the notice draws, in its own pixels: its size, and its two buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    width: i32,
    height: i32,
    disconnect: Option<Area>,
    minimize: Option<Area>,
}

/// Lays the full notice out: the square mark, the two lines, then Disconnect (for an owner's device)
/// and Minimize on the right; or the pill alone, which is all one button.
fn layout(measured: Measured, is_minimized: bool, scale: f32) -> Layout {
    let s = |value| px(value, scale);
    if is_minimized {
        return Layout {
            width: s(12 + 8 + 8 + 12) + measured.pill,
            height: s(28),
            disconnect: None,
            minimize: None,
        };
    }
    let height = s(60);
    let button = |left: i32, text: i32| Area {
        left,
        top: (height - s(28)) / 2,
        right: left + text + s(24),
        bottom: (height + s(28)) / 2,
    };
    let text = s(32) + measured.title.max(measured.detail);
    let mut left = text + s(16);
    let disconnect = measured.disconnect.map(|width| {
        let rect = button(left, width);
        left = rect.right + s(8);
        rect
    });
    let minimize = button(left, measured.minimize);
    Layout {
        width: minimize.right + s(12),
        height,
        disconnect,
        minimize: Some(minimize),
    }
}

fn scale_of(window: HWND) -> f32 {
    // SAFETY: this thread's window.
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

/// Sizes the window for what it shows and puts it at the top of the primary display's work
/// area, centred.
fn place(window: HWND) {
    let Some((viewer, mic_active, is_minimized)) = NOTICE.with(|notice| {
        let notice = notice.borrow();
        let notice = notice.as_ref()?;
        Some((notice.viewer?, notice.mic_active, notice.is_minimized))
    }) else {
        return;
    };
    let scale = scale_of(window);
    // SAFETY: plain Win32 calls on this thread's window; every pointer outlives its call.
    let measured = unsafe {
        let dc = GetDC(window);
        let title = font(TITLE_HEIGHT, FW_MEDIUM as i32, scale);
        let detail = font(DETAIL_HEIGHT, FW_NORMAL as i32, scale);
        let pill = font(PILL_HEIGHT, FW_MEDIUM as i32, scale);
        let measured = Measured {
            title: text_width(dc, title, viewing::title(mic_active)),
            detail: text_width(dc, detail, viewing::detail_with_mic(viewer, mic_active)),
            disconnect: viewer
                .can_disconnect()
                .then(|| text_width(dc, detail, viewing::DISCONNECT)),
            minimize: text_width(dc, detail, viewing::MINIMIZE),
            pill: text_width(dc, pill, viewing::pill(mic_active)),
        };
        for font in [title, detail, pill] {
            DeleteObject(font);
        }
        ReleaseDC(window, dc);
        measured
    };
    let layout = layout(measured, is_minimized, scale);
    NOTICE.with(|notice| {
        if let Some(notice) = notice.borrow_mut().as_mut() {
            notice.disconnect = layout.disconnect;
            notice.minimize = layout.minimize;
        }
    });
    let mut area = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: plain Win32 calls; `area` outlives the call.
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0);
        let x = area.left + (area.right - area.left - layout.width) / 2;
        let y = area.top + px(8, scale);
        SetWindowPos(
            window,
            HWND_TOPMOST,
            x,
            y,
            layout.width,
            layout.height,
            SWP_NOACTIVATE,
        );
        InvalidateRect(window, std::ptr::null(), 1);
    }
}

const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    red as u32 | (green as u32) << 8 | (blue as u32) << 16
}

const BACKGROUND: COLORREF = rgb(32, 32, 36);
const HAIRLINE: COLORREF = rgb(56, 56, 62);
const BUTTON: COLORREF = rgb(58, 58, 64);
const TEXT: COLORREF = rgb(240, 240, 242);
const SECONDARY: COLORREF = rgb(172, 172, 180);
/// RDX's orange accent, the one colour the notice carries: the square mark that says the screen
/// is viewed. It is `ACCENT` in `crates/rdx-app/src/look.rs`, kept here by value because the
/// host does not depend on `rdx-app`; change both together.
const ACCENT: COLORREF = rgb(0xC2, 0x41, 0x0C);

fn paint(window: HWND) {
    let Some((viewer, mic_active, is_minimized, disconnect, minimize)) = NOTICE.with(|notice| {
        let notice = notice.borrow();
        let notice = notice.as_ref()?;
        Some((
            notice.viewer?,
            notice.mic_active,
            notice.is_minimized,
            notice.disconnect,
            notice.minimize,
        ))
    }) else {
        return;
    };
    let scale = scale_of(window);
    let s = |value| px(value, scale);
    // SAFETY: plain GDI calls between BeginPaint and EndPaint on this thread's window; every
    // object made here is deleted here.
    unsafe {
        let mut paint: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(window, &mut paint);
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(window, &mut client);
        let background = CreateSolidBrush(BACKGROUND);
        FillRect(dc, &client, background);
        DeleteObject(background);
        // A quiet hairline, so the notice keeps its edge over a dark desktop.
        let hairline = CreateSolidBrush(HAIRLINE);
        FrameRect(dc, &client, hairline);
        DeleteObject(hairline);
        SetBkMode(dc, TRANSPARENT as i32);
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let mark = CreateSolidBrush(ACCENT);
        let middle = (client.bottom - client.top) / 2;
        let mark_left = if is_minimized { s(12) } else { s(16) };
        let square = RECT {
            left: mark_left,
            top: middle - s(4),
            right: mark_left + s(8),
            bottom: middle + s(4),
        };
        FillRect(dc, &square, mark);
        let draw = |font: HFONT, color: COLORREF, text: &str, mut rect: RECT, format: u32| {
            let text = wide(text);
            let old = SelectObject(dc, font);
            SetTextColor(dc, color);
            DrawTextW(
                dc,
                text.as_ptr(),
                -1,
                &mut rect,
                format | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(dc, old);
        };
        if is_minimized {
            let pill = font(PILL_HEIGHT, FW_MEDIUM as i32, scale);
            let rect = RECT {
                left: s(28),
                top: 0,
                right: client.right,
                bottom: client.bottom,
            };
            draw(
                pill,
                TEXT,
                viewing::pill(mic_active),
                rect,
                DT_LEFT | DT_VCENTER,
            );
            DeleteObject(pill);
        } else {
            let title = font(TITLE_HEIGHT, FW_MEDIUM as i32, scale);
            let detail = font(DETAIL_HEIGHT, FW_NORMAL as i32, scale);
            let text_right = disconnect
                .or(minimize)
                .map_or(client.right, |rect| rect.left);
            let line = |top: i32, bottom: i32| RECT {
                left: s(32),
                top,
                right: text_right,
                bottom,
            };
            draw(
                title,
                TEXT,
                viewing::title(mic_active),
                line(s(10), s(30)),
                DT_LEFT | DT_VCENTER,
            );
            draw(
                detail,
                SECONDARY,
                viewing::detail_with_mic(viewer, mic_active),
                line(s(30), s(50)),
                DT_LEFT | DT_VCENTER,
            );
            let button_brush = CreateSolidBrush(BUTTON);
            let old_brush = SelectObject(dc, button_brush);
            for (rect, word) in [
                (disconnect, viewing::DISCONNECT),
                (minimize, viewing::MINIMIZE),
            ] {
                let Some(rect) = rect else { continue };
                RoundRect(
                    dc,
                    rect.left,
                    rect.top,
                    rect.right + 1,
                    rect.bottom + 1,
                    s(8),
                    s(8),
                );
                draw(detail, TEXT, word, rect.rect(), DT_CENTER | DT_VCENTER);
            }
            SelectObject(dc, old_brush);
            DeleteObject(button_brush);
            DeleteObject(title);
            DeleteObject(detail);
        }
        SelectObject(dc, old_pen);
        DeleteObject(mark);
        EndPaint(window, &paint);
    }
}

fn contains(area: Option<Area>, x: i32, y: i32) -> bool {
    area.is_some_and(|area| area.contains(x, y))
}

/// A click: the pill opens the notice, Minimize makes it the pill, Disconnect asks the host's
/// loop to end the owner's device's session.
fn click(window: HWND, x: i32, y: i32) {
    let changed = NOTICE.with(|notice| {
        let mut notice = notice.borrow_mut();
        let notice = notice.as_mut()?;
        if notice.is_minimized {
            notice.is_minimized = false;
            return Some(true);
        }
        if contains(notice.minimize, x, y) {
            notice.is_minimized = true;
            return Some(true);
        }
        if contains(notice.disconnect, x, y) && notice.viewer.is_some_and(Viewer::can_disconnect) {
            notice.shared.disconnect.store(true, Ordering::Release);
        }
        Some(false)
    });
    if changed == Some(true) {
        place(window);
    }
}

/// Whether a mouse event came from the host, for a viewer: injected, with the host's mark.
fn from_viewer(flags: u32, extra: usize) -> bool {
    flags & LLMHF_INJECTED != 0 && extra == VIEWER_INPUT
}

/// The window's extended style for the next mouse event: click-through for a viewer's, which
/// cannot see the notice, and taking clicks for the person's own.
fn style_for(style: isize, viewer: bool) -> isize {
    let through = WS_EX_TRANSPARENT as isize;
    if viewer {
        style | through
    } else {
        style & !through
    }
}

/// Runs on the notice's thread for every mouse event on this desktop, before Windows picks the
/// window it reaches.
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for a low-level mouse hook, lparam points at the event's MSLLHOOKSTRUCT.
        let event = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        let window = WINDOW.with(Cell::get);
        if !window.is_null() {
            // SAFETY: this thread's own window.
            unsafe {
                let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
                let wanted = style_for(style, from_viewer(event.flags, event.dwExtraInfo));
                if wanted != style {
                    SetWindowLongPtrW(window, GWL_EXSTYLE, wanted);
                }
            }
        }
    }
    // SAFETY: passes the event on to the next hook, as every hook must.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_VIEWER => {
            apply_viewer(window);
            0
        }
        WM_PAINT => {
            paint(window);
            0
        }
        // Clicks never take the focus from the app the person is in.
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_LBUTTONUP => {
            let x = (lparam & 0xffff) as u16 as i16 as i32;
            let y = ((lparam >> 16) & 0xffff) as u16 as i16 as i32;
            click(window, x, y);
            0
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
            place(window);
            // SAFETY: the system's own handling of the message, for this window.
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_CLOSE => {
            // SAFETY: this thread's window.
            unsafe { DestroyWindow(window) };
            0
        }
        WM_DESTROY => {
            NOTICE.with(|notice| notice.borrow_mut().take());
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: the system's own handling of every other message, for this window.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_hosts_own_marked_input_passes_through_the_notice() {
        let base = (WS_EX_TOPMOST | WS_EX_LAYERED) as isize;
        let through = style_for(base, from_viewer(LLMHF_INJECTED, VIEWER_INPUT));
        assert_ne!(through & WS_EX_TRANSPARENT as isize, 0);
        // The person's mouse, and input another program injects (a software KVM), take clicks.
        assert_eq!(style_for(through, from_viewer(0, 0)), base);
        assert_eq!(style_for(through, from_viewer(LLMHF_INJECTED, 0)), base);
        assert_eq!(style_for(through, from_viewer(0, VIEWER_INPUT)), base);
    }

    #[test]
    fn the_mark_is_the_one_the_host_gives_its_input() {
        let source = include_str!("../../rdx-win-desktop/native/desktop.cpp");
        let line = source
            .lines()
            .find(|line| line.contains("kRdxViewerInput ="))
            .expect("desktop.cpp marks a viewer's input");
        let value = line.split('=').nth(1).unwrap().trim().trim_end_matches(';');
        let value = usize::from_str_radix(
            value.trim_start_matches("0x").replace('\'', "").as_str(),
            16,
        )
        .unwrap();
        assert_eq!(value, VIEWER_INPUT);
    }

    const MEASURED: Measured = Measured {
        title: 260,
        detail: 300,
        disconnect: Some(60),
        minimize: 50,
        pill: 110,
    };

    /// The two lines come first, then Disconnect, then Minimize, none over another and all
    /// inside the window.
    #[test]
    fn the_buttons_follow_the_lines_inside_the_notice() {
        let layout = layout(MEASURED, false, 1.0);
        let disconnect = layout
            .disconnect
            .expect("an owner's device can be disconnected");
        let minimize = layout.minimize.expect("the notice can be minimized");
        assert!(disconnect.left >= 32 + 300);
        assert!(minimize.left > disconnect.right);
        assert!(minimize.right < layout.width);
        assert!(minimize.top >= 0 && minimize.bottom <= layout.height);
    }

    /// A guest or a browser cannot be disconnected from the notice, so it draws no button
    /// for that, and Minimize takes its place.
    #[test]
    fn a_viewer_that_cannot_be_disconnected_gets_no_disconnect_button() {
        let measured = Measured {
            disconnect: None,
            ..MEASURED
        };
        let layout = layout(measured, false, 1.0);
        assert_eq!(layout.disconnect, None);
        assert!(layout
            .minimize
            .is_some_and(|rect| rect.left == 32 + 300 + 16));
    }

    /// The pill is small and is all one button: it has no buttons of its own to miss.
    #[test]
    fn the_pill_is_smaller_than_the_notice_and_has_no_buttons() {
        let full = layout(MEASURED, false, 1.0);
        let pill = layout(MEASURED, true, 1.0);
        assert!(pill.width < full.width && pill.height < full.height);
        assert_eq!((pill.disconnect, pill.minimize), (None, None));
    }

    /// At 150 % the notice's fixed sizes grow with the display's scale.
    #[test]
    fn the_notice_grows_with_the_display_scale() {
        assert_eq!(layout(MEASURED, false, 1.5).height, 90);
        assert_eq!(layout(MEASURED, true, 1.5).height, 42);
    }
}
