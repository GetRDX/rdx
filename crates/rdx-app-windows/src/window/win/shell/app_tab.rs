//! The tab on the top edge of a window that shows one application's window: a small notch,
//! just above the picture where it covers none of the application, that shows the session's
//! pill and hides it again. It is a window of its own, owned by the session window, so that it
//! can stand outside it; where it stands is [`crate::window::app_stream::tab_place`]'s.
//!
//! It never takes the keyboard or activates: a press is posted to the session window as
//! [`WM_APP_TAB`], which decides. Its colours follow the system's light or dark apps, or its
//! high-contrast colours, and it is faint until the pointer is over it. Narrator reads its
//! title, the core's word for what a press does.

use std::cell::{Cell, RefCell};
use std::sync::Once;

use windows::core::{w, Error, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
    InvalidateRect, SetWindowRgn, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindow, GetWindowLongPtrW,
    IsWindowVisible, LoadCursorW, PostMessageW, RegisterClassExW, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, GWLP_USERDATA, GW_OWNER, HWND_TOP,
    IDC_HAND, LWA_ALPHA, MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use rdx_app_windows::kit::win::system_appearance;
use rdx_app_windows::kit::{Rgba, Scheme};

use crate::window::app_stream::TabPlace;

/// The tab was pressed: posted to the session window that owns it.
pub(super) const WM_APP_TAB: u32 = WM_APP + 0x40;

const CLASS: PCWSTR = w!("RdxAppStreamTab");
/// `WM_MOUSELEAVE`, which the `windows` crate does not carry in the modules this crate uses.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// How much of the tab shows while the pointer is not on it, as the desktop's anchor does.
const RESTING_ALPHA: u8 = 140;
const HOT_ALPHA: u8 = 255;
/// The window's user data while the pointer is over it.
const IS_HOT: isize = 1;

/// The tab of one session window, made the first time it shows.
#[derive(Default)]
pub(super) struct AppTab {
    hwnd: Cell<Option<HWND>>,
    place: Cell<Option<TabPlace>>,
    label: RefCell<String>,
}

impl AppTab {
    /// Shows the tab of `owner` at `place`, saying `label`, making it the first time.
    pub(super) fn show(
        &self,
        owner: HWND,
        place: TabPlace,
        label: &str,
    ) -> windows::core::Result<()> {
        let hwnd = match self.hwnd.get() {
            Some(hwnd) => hwnd,
            None => {
                let hwnd = make_tab(owner, label)?;
                self.hwnd.set(Some(hwnd));
                label.clone_into(&mut self.label.borrow_mut());
                hwnd
            }
        };
        if *self.label.borrow() != label {
            label.clone_into(&mut self.label.borrow_mut());
            // SAFETY: the tab of this thread, and a string that lives for the call.
            let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(label)) };
        }
        if self.place.get() != Some(place) {
            self.place.set(Some(place));
            stand(hwnd, place);
        }
        // SAFETY: the tab of this thread; it shows without taking the keyboard.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        Ok(())
    }

    /// Brings the tab above the caption bar, which covers the tab's place on a maximised window.
    pub(super) fn raise(&self) {
        if let Some(hwnd) = self.hwnd.get() {
            // SAFETY: the tab of this thread; it keeps its place and does not activate.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                )
            };
        }
    }

    pub(super) fn hide(&self) {
        if let Some(hwnd) = self.hwnd.get() {
            // SAFETY: the tab of this thread.
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
    }

    /// The tab goes for good: the window stopped showing an application's window.
    pub(super) fn destroy(&self) {
        self.place.set(None);
        if let Some(hwnd) = self.hwnd.take() {
            // SAFETY: the tab this thread made, destroyed once.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }
}

fn register_class() -> windows::core::Result<()> {
    static ONCE: Once = Once::new();
    let mut result = Ok(());
    ONCE.call_once(|| {
        // SAFETY: a class of this module with this module's procedure, and the system's hand.
        result = unsafe {
            GetModuleHandleW(None).and_then(|module| {
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(tab_procedure),
                    hInstance: module.into(),
                    hCursor: LoadCursorW(None, IDC_HAND)?,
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

/// A hidden tab owned by `owner`: a popup that never activates and keeps out of the taskbar
/// and Alt+Tab, faint until the pointer is over it.
fn make_tab(owner: HWND, label: &str) -> windows::core::Result<HWND> {
    register_class()?;
    // SAFETY: one window of the class above, owned by this thread's window; every pointer is
    // to a value that lives for its call.
    unsafe {
        let module = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            CLASS,
            &HSTRING::from(label),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(owner),
            None,
            Some(module.into()),
            None,
        )?;
        if let Err(error) = SetLayeredWindowAttributes(hwnd, COLORREF(0), RESTING_ALPHA, LWA_ALPHA)
        {
            let _ = DestroyWindow(hwnd);
            return Err(error);
        }
        Ok(hwnd)
    }
}

/// Moves the tab to `place` and gives it its shape: rounded where it stands free, square
/// where it meets the picture's edge.
fn stand(hwnd: HWND, place: TabPlace) {
    let width = place.rect.right - place.rect.left;
    let height = place.rect.bottom - place.rect.top;
    let (top, bottom) = if place.is_inside {
        (-height, height + 1)
    } else {
        (0, 2 * height)
    };
    // SAFETY: the tab of this thread; the region passes to the system with the call.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            place.rect.left,
            place.rect.top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let region = CreateRoundRectRgn(0, top, width + 1, bottom, height, height);
        if SetWindowRgn(hwnd, Some(region), true) == 0 {
            let _ = DeleteObject(HGDIOBJ(region.0));
        }
    }
}

fn colorref(colour: Rgba) -> COLORREF {
    COLORREF(u32::from(colour.r) | u32::from(colour.g) << 8 | u32::from(colour.b) << 16)
}

/// The tab's face and its grip, in the system's colours for apps.
fn colours() -> (COLORREF, COLORREF) {
    let appearance = system_appearance();
    if let Some(contrast) = appearance.high_contrast {
        return (
            colorref(contrast.button_face),
            colorref(contrast.button_text),
        );
    }
    match appearance.scheme {
        Scheme::Dark => (
            colorref(Rgba::rgb(0x2B, 0x2B, 0x2B)),
            colorref(Rgba::rgb(0xC8, 0xC8, 0xC8)),
        ),
        Scheme::Light => (
            colorref(Rgba::rgb(0xF3, 0xF3, 0xF3)),
            colorref(Rgba::rgb(0x5C, 0x5C, 0x5C)),
        ),
    }
}

/// The face, and a short grip across its middle.
fn paint(hwnd: HWND) {
    let mut paint = PAINTSTRUCT::default();
    let mut client = RECT::default();
    // SAFETY: a paint of this thread's tab, ended below; the brushes are deleted after use.
    unsafe {
        let dc = BeginPaint(hwnd, &mut paint);
        if GetClientRect(hwnd, &mut client).is_ok() {
            let (face, grip) = colours();
            let face = CreateSolidBrush(face);
            let _ = FillRect(dc, &client, face);
            let _ = DeleteObject(HGDIOBJ(face.0));
            let width = client.right - client.left;
            let height = client.bottom - client.top;
            let thickness = (height / 5).max(1);
            let grip_rect = RECT {
                left: client.left + width * 3 / 10,
                top: client.top + (height - thickness) / 2,
                right: client.right - width * 3 / 10,
                bottom: client.top + (height - thickness) / 2 + thickness,
            };
            let grip = CreateSolidBrush(grip);
            let _ = FillRect(dc, &grip_rect, grip);
            let _ = DeleteObject(HGDIOBJ(grip.0));
        }
        let _ = EndPaint(hwnd, &paint);
    }
}

/// The pointer came onto the tab, or left it: it is clear under the pointer, faint otherwise.
fn set_hot(hwnd: HWND, is_hot: bool) {
    // SAFETY: the tab's own user data, and a request that lives for the call.
    unsafe {
        let was_hot = GetWindowLongPtrW(hwnd, GWLP_USERDATA) == IS_HOT;
        if was_hot == is_hot {
            return;
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, if is_hot { IS_HOT } else { 0 });
        let alpha = if is_hot { HOT_ALPHA } else { RESTING_ALPHA };
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
        if is_hot {
            let mut request = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut request);
        }
    }
}

unsafe extern "system" fn tab_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            // SAFETY: posting returns at once, and an owner that is gone refuses.
            unsafe {
                if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                    let _ = PostMessageW(Some(owner), WM_APP_TAB, WPARAM(0), LPARAM(0));
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => set_hot(hwnd, true),
        WM_MOUSELEAVE => set_hot(hwnd, false),
        WM_PAINT => {
            paint(hwnd);
            return LRESULT(0);
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            // SAFETY: the tab of this thread is painted again in the colours now set.
            let _ = unsafe { InvalidateRect(Some(hwnd), None, true) };
        }
        _ => {}
    }
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
