//! The system alert a launch that showed no window ends in, and the progress window of the
//! repair it offers (issue #722; Design's ruling of 2026-11-15): one task dialog with one
//! sentence, a Repair button (the default) and a Quit button, then a small window with a moving
//! bar and one line while the repair runs and nothing to press. Both show where the app has no
//! window, and say nothing of a code, a path or what `rdx` printed.
//!
//! A task dialog is common controls version 6's, which the app's manifest asks for
//! (`build.rs`). The function is looked up when it is first needed, so that a process the
//! manifest did not reach (or a system without it) finds no dialog and says so, where a
//! linked import would stop the whole app at its start. The progress window is not a task
//! dialog, because one with no button of its own gets an OK button that cannot be hidden, which
//! would be a button that does nothing: it is a plain window with a static line and a marquee
//! bar.
//!
//! Both calls run their own message loop on the caller's thread, so that the app's control
//! window goes on receiving what other threads post while they are up.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use rdx_words::app_shell::{LAUNCH_FAILED, QUIT, REPAIR, REPAIRING};
use rdx_words::interface::WINDOW_TITLE;
use windows::core::{s, w, BOOL, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontIndirectW, DeleteObject, GetSysColor, GetSysColorBrush, SetBkMode, SetTextColor,
    UpdateWindow, COLOR_WINDOW, COLOR_WINDOWTEXT, HDC, HFONT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::UI::Controls::{
    TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForSystem, SystemParametersInfoForDpi,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
    LoadCursorW, MsgWaitForMultipleObjects, PeekMessageW, PostQuitMessage, RegisterClassExW,
    SendMessageW, ShowWindow, TranslateMessage, IDC_ARROW, MSG, NONCLIENTMETRICSW, PM_REMOVE,
    QS_ALLINPUT, SM_CXSCREEN, SM_CYSCREEN, SPI_GETNONCLIENTMETRICS, SW_SHOWNORMAL, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_CTLCOLORSTATIC, WM_QUIT, WM_SETFONT, WNDCLASSEXW, WS_CAPTION,
    WS_CHILD, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

/// The alert's buttons. Custom ids start at 100, clear of the system's own (`IDOK`, `IDCANCEL`).
const REPAIR_BUTTON: i32 = 100;
const QUIT_BUTTON: i32 = 101;
/// How often the bar's marquee steps, in milliseconds.
const MARQUEE_STEP_MS: isize = 30;

/// The progress bar class of the common controls, its marquee style and message, and the request
/// that registers the class, named here with their values because the crate imports nothing from
/// `comctl32` (the packaged app's check refuses that import; see [`task_dialog`]).
const PROGRESS_BAR_CLASS: PCWSTR = w!("msctls_progress32");
const PBS_MARQUEE: u32 = 0x08;
const PBM_SETMARQUEE: u32 = 0x040A;
const ICC_PROGRESS_CLASS: u32 = 0x20;
/// `SS_CENTER`: a static control's text is centred.
const SS_CENTER: u32 = 0x01;
/// The window class of the progress window.
const PROGRESS_CLASS_NAME: PCWSTR = w!("RdxRepairProgress");
/// How long the message loop waits for a message before it looks at the flag, in milliseconds.
const DONE_POLL_MS: u32 = 100;

/// The progress window's layout, in pixels at 96 dpi, scaled to the display's.
const MARGIN: i32 = 24;
const CONTENT_WIDTH: i32 = 312;
const LINE_HEIGHT: i32 = 20;
const GAP: i32 = 12;
const BAR_HEIGHT: i32 = 12;

/// What the person chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Repair,
    Quit,
}

type TaskDialogIndirect =
    unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;

/// `TaskDialogIndirect` of the common controls this process activated; None where there are
/// none that have it.
fn task_dialog() -> Option<TaskDialogIndirect> {
    static FOUND: OnceLock<Option<TaskDialogIndirect>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: a system library by name; its handle is never released, so the function
        // found stays valid for the life of the process.
        let library =
            unsafe { LoadLibraryExW(w!("comctl32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .ok()?;
        // SAFETY: a name of the library just loaded.
        let function = unsafe { GetProcAddress(library, s!("TaskDialogIndirect")) }?;
        // SAFETY: `TaskDialogIndirect` is declared with exactly this signature (commctrl.h).
        Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, TaskDialogIndirect>(
                function,
            )
        })
    })
}

/// The answer a button of the alert stands for. Anything that is not Repair ends the app: the
/// dialog's close button and Escape answer `IDCANCEL`, and closing the alert never repairs.
fn answer_of(button: i32) -> Answer {
    if button == REPAIR_BUTTON {
        Answer::Repair
    } else {
        Answer::Quit
    }
}

/// Shows the alert and waits for the person: Repair, or Quit (also what closing the alert
/// means). None where no dialog could be shown.
pub fn ask() -> Option<Answer> {
    let show = task_dialog()?;
    let title = HSTRING::from(WINDOW_TITLE);
    let content = HSTRING::from(LAUNCH_FAILED);
    let repair = HSTRING::from(REPAIR);
    let quit = HSTRING::from(QUIT);
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: REPAIR_BUTTON,
            pszButtonText: PCWSTR(repair.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: QUIT_BUTTON,
            pszButtonText: PCWSTR(quit.as_ptr()),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: REPAIR_BUTTON,
        ..Default::default()
    };
    let mut pressed = 0;
    // SAFETY: a config whose strings and buttons live past the call, and a place for the
    // button's id; the other two answers are not asked for.
    let shown = unsafe {
        show(
            &config,
            &mut pressed,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    shown.is_ok().then(|| answer_of(pressed))
}

fn scaled(value: i32, dpi: u32) -> i32 {
    value * i32::try_from(dpi).unwrap_or(96) / 96
}

/// Asks the common controls to register the progress bar class, loading them if this process
/// has not; false where they cannot be loaded or do not answer.
fn register_progress_bar() -> bool {
    #[repr(C)]
    struct InitCommonControls {
        size: u32,
        classes: u32,
    }
    type InitCommonControlsEx = unsafe extern "system" fn(*const InitCommonControls) -> BOOL;
    // SAFETY: a system library by name, never released (as in `task_dialog`).
    let Ok(library) =
        (unsafe { LoadLibraryExW(w!("comctl32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) })
    else {
        return false;
    };
    // SAFETY: a name of the library just loaded.
    let Some(function) = (unsafe { GetProcAddress(library, s!("InitCommonControlsEx")) }) else {
        return false;
    };
    // SAFETY: `InitCommonControlsEx` is declared with exactly this signature (commctrl.h).
    let init = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, InitCommonControlsEx>(function)
    };
    let request = InitCommonControls {
        size: std::mem::size_of::<InitCommonControls>() as u32,
        classes: ICC_PROGRESS_CLASS,
    };
    // SAFETY: a request that lives for the call.
    unsafe { init(&request) }.as_bool()
}

/// The progress window's procedure: it refuses to be closed (Alt+F4 and the system's close
/// arrive as `WM_CLOSE`), since the repair is running; the code ends it with `DestroyWindow`,
/// which does not ask.
unsafe extern "system" fn progress_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_CLOSE {
        return LRESULT(0);
    }
    if message == WM_CTLCOLORSTATIC {
        // A static control paints the dialog colour unless told otherwise: the line takes the
        // window's own system colours, so it does not sit in a box of another grey.
        let hdc = HDC(wparam.0 as *mut std::ffi::c_void);
        // SAFETY: the device context the system passed for the control's painting, and system
        // colours only.
        unsafe {
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
            return LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize);
        }
    }
    // SAFETY: the arguments are the ones this procedure was called with.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Registers the progress window's class once it has succeeded; a failure is reported and tried
/// again by the next call, so a later call never claims a registration that did not happen.
fn register_progress_class() -> windows::core::Result<()> {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.load(Ordering::Acquire) {
        return Ok(());
    }
    // SAFETY: a class of this module with this module's procedure.
    unsafe {
        let module = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(progress_procedure),
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: PROGRESS_CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
    }
    REGISTERED.store(true, Ordering::Release);
    Ok(())
}

/// The system's message font at `dpi`, which the line is set in; None where it cannot be read,
/// and the control then draws in the system font.
fn message_font(dpi: u32) -> Option<HFONT> {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: a NONCLIENTMETRICSW whose `cbSize` is set, as the query requires.
    unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(std::ptr::from_mut(&mut metrics).cast()),
            0,
            dpi,
        )
    }
    .ok()?;
    // SAFETY: a font description the call above filled in.
    let font = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };
    (!font.is_invalid()).then_some(font)
}

/// One child control of the progress window, at `top` (96 dpi pixels) across the content width.
fn make_child(
    parent: HWND,
    class: PCWSTR,
    text: &HSTRING,
    style: u32,
    (top, height): (i32, i32),
    dpi: u32,
) -> Option<HWND> {
    // SAFETY: a child of a window of this thread; every pointer is to a value that lives for
    // its call.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            text,
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
            scaled(MARGIN, dpi),
            scaled(top, dpi),
            scaled(CONTENT_WIDTH, dpi),
            scaled(height, dpi),
            Some(parent),
            None,
            Some(module.into()),
            None,
        )
        .ok()
    }
}

/// Makes the progress window with its two children, not yet shown: [`REPAIRING`] centred above
/// a marquee bar, on a frame with a title and no buttons. None where any step failed (the
/// window is then gone).
fn make_progress_window(dpi: u32, font: Option<HFONT>) -> Option<HWND> {
    register_progress_class().ok()?;
    let style = WS_POPUP | WS_CAPTION;
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: scaled(CONTENT_WIDTH + 2 * MARGIN, dpi),
        bottom: scaled(2 * MARGIN + LINE_HEIGHT + GAP + BAR_HEIGHT, dpi),
    };
    // SAFETY: a rectangle that lives for the call.
    unsafe { AdjustWindowRectExForDpi(&mut frame, style, false, WS_EX_TOPMOST, dpi) }.ok()?;
    let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
    // SAFETY: system metrics.
    let (screen_width, screen_height) =
        unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let title = HSTRING::from(WINDOW_TITLE);
    // SAFETY: one window of the class above on this thread; every pointer is to a value that
    // lives for its call.
    let hwnd = unsafe {
        let module = GetModuleHandleW(None).ok()?;
        CreateWindowExW(
            WS_EX_TOPMOST,
            PROGRESS_CLASS_NAME,
            &title,
            style,
            ((screen_width - width) / 2).max(0),
            ((screen_height - height) / 2).max(0),
            width,
            height,
            None,
            None,
            Some(module.into()),
            None,
        )
    }
    .ok()?;
    let line = make_child(
        hwnd,
        w!("STATIC"),
        &HSTRING::from(REPAIRING),
        SS_CENTER,
        (MARGIN, LINE_HEIGHT),
        dpi,
    );
    let bar = make_child(
        hwnd,
        PROGRESS_BAR_CLASS,
        &HSTRING::new(),
        PBS_MARQUEE,
        (MARGIN + LINE_HEIGHT + GAP, BAR_HEIGHT),
        dpi,
    );
    let (Some(line), Some(bar)) = (line, bar) else {
        // SAFETY: the window made above, on this thread.
        let _ = unsafe { DestroyWindow(hwnd) };
        return None;
    };
    // SAFETY: children of this thread's window; the font outlives them (the caller frees it
    // only after the window is gone).
    unsafe {
        if let Some(font) = font {
            SendMessageW(
                line,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
        SendMessageW(
            bar,
            PBM_SETMARQUEE,
            Some(WPARAM(1)),
            Some(LPARAM(MARQUEE_STEP_MS)),
        );
    }
    Some(hwnd)
}

/// Runs this thread's messages (the app's control window goes on receiving what other threads
/// post) until `is_done` or `is_ending` is true, then destroys `hwnd`. A `WM_QUIT` that comes
/// meanwhile is put back for the app's own loop and also ends the wait.
fn pump_until_done(hwnd: HWND, is_done: &AtomicBool, is_ending: &Cell<bool>) {
    let mut message = MSG::default();
    while !is_done.load(Ordering::Acquire) && !is_ending.get() {
        // SAFETY: a message record for this thread's own queue.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                // SAFETY: puts the quit back for the loop that owns it.
                unsafe { PostQuitMessage(message.wParam.0 as i32) };
                // SAFETY: the window made by the caller, on this thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                return;
            }
            // SAFETY: a message this thread received.
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if is_ending.get() {
                // SAFETY: the window made by the caller, on this thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                return;
            }
        }
        if is_done.load(Ordering::Acquire) || is_ending.get() {
            break;
        }
        // SAFETY: waits for this thread's queue only, with no handles.
        unsafe { MsgWaitForMultipleObjects(None, false, DONE_POLL_MS, QS_ALLINPUT) };
    }
    // SAFETY: the window made by the caller, on this thread.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Shows the progress window, a bar that moves and [`REPAIRING`] as its only text with nothing
/// to press, until `is_done` or `is_ending` is true, which it closes itself on (looked at every
/// 100 ms and at every message). Returns whether the window was shown; where it was not, it
/// returns at once and the caller waits for the work some other way.
///
/// The close that Alt+F4 or the system sends is refused until the work is done.
pub fn progress(is_done: &AtomicBool, is_ending: &Cell<bool>) -> bool {
    if is_ending.get() || !register_progress_bar() {
        return false;
    }
    // SAFETY: reads the system's DPI.
    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let font = message_font(dpi);
    let shown = make_progress_window(dpi, font).map(|hwnd| {
        // SAFETY: the window made above, on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = UpdateWindow(hwnd);
        }
        pump_until_done(hwnd, is_done, is_ending);
    });
    if let Some(font) = font {
        // SAFETY: the font made above; the window that used it is gone.
        let _ = unsafe { DeleteObject(font.into()) };
    }
    shown.is_some()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex, PoisonError};

    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::IDCANCEL;

    /// A window that no one closes would hold the test binary for good, on a machine nobody
    /// is at: end it after 20 s, and cancel and join the watchdog cleanly as soon as the test
    /// exits so it never kills later tests in the same binary.
    struct WindowGuard {
        done: Arc<(Mutex<bool>, Condvar)>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl WindowGuard {
        fn start() -> Self {
            let done = Arc::new((Mutex::new(false), Condvar::new()));
            let waiting = Arc::clone(&done);
            let thread = std::thread::spawn(move || {
                let (lock, condvar) = &*waiting;
                let finished = lock.lock().unwrap_or_else(PoisonError::into_inner);
                let (finished, _) = condvar
                    .wait_timeout_while(finished, std::time::Duration::from_secs(20), |done| !*done)
                    .unwrap_or_else(PoisonError::into_inner);
                if !*finished {
                    eprintln!("the progress window stayed up past 20 s");
                    std::process::exit(2);
                }
            });
            Self {
                done,
                thread: Some(thread),
            }
        }
    }

    impl Drop for WindowGuard {
        fn drop(&mut self) {
            let (lock, condvar) = &*self.done;
            *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
            condvar.notify_all();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn the_app_finds_task_dialogs_in_the_common_controls_its_manifest_asks_for() {
        assert!(task_dialog().is_some());
    }

    #[test]
    fn the_progress_window_closes_itself_once_the_work_is_done() {
        let _guard = WindowGuard::start();
        let done = AtomicBool::new(false);
        let ending = Cell::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(300));
                done.store(true, Ordering::Release);
            });
            assert!(progress(&done, &ending), "the window was shown and ended");
        });
    }

    #[test]
    fn closing_the_alert_without_pressing_repair_quits() {
        assert_eq!(answer_of(REPAIR_BUTTON), Answer::Repair);
        assert_eq!(answer_of(QUIT_BUTTON), Answer::Quit);
        assert_eq!(answer_of(IDCANCEL.0), Answer::Quit);
    }
}
