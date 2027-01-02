//! The kit in a window: translates the window's messages into kit input, carries out what
//! the kit asks of the window (focus, capture), publishes the
//! automation snapshot, raises events and answers `WM_GETOBJECT`.
//!
//! The application's window procedure calls [`Host::handle_message`] first and keeps the
//! rest. Every method takes `&self`: setting focus or capture sends messages to the window
//! straight back into `handle_message`, and nothing is borrowed while that happens.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Arc;

use windows::core::{Error, Result, BSTR};
use windows::Win32::Foundation::POINT;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Accessibility::{
    IRawElementProviderSimple, NotificationKind_Other, NotificationProcessing_ImportantMostRecent,
    UiaClientsAreListening, UiaRaiseNotificationEvent, UiaReturnRawElementProvider,
    UiaRootObjectId,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_INSERT, VK_LEFT,
    VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, SetWindowPos, OBJID_CLIENT, SWP_NOACTIVATE, SWP_NOZORDER, WM_CAPTURECHANGED,
    WM_DESTROY, WM_DPICHANGED, WM_GETOBJECT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_SETFOCUS, WM_SETTINGCHANGE, WM_SIZE,
    WM_SYSCOLORCHANGE, WM_THEMECHANGED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, LoadCursorW, SetCursor, HTCLIENT, IDC_ARROW, WM_SETCURSOR,
};

use super::appearance::system_appearance;
use super::paint::Painter;
use super::uia::{self, Shared, WM_KIT_ACTIONS};
use crate::kit::{
    AutomationEvent, ControlId, HostAction, Key, KeyEvent, KeyPhase, Kit, KitEvent, Modifiers,
    PointerEvent, PxPoint, Rect, Scale, Theme, Variant,
};

/// `WM_MOUSELEAVE`, which the `windows` crate does not carry in the modules this crate uses.
const WM_MOUSELEAVE: u32 = 0x02A3;

/// What the kit made of a message.
#[derive(Debug, Default)]
pub struct Handled {
    /// The window procedure's result, if the kit dealt with the message. `None` leaves the
    /// message to the application and `DefWindowProc`.
    pub result: Option<LRESULT>,
    /// What happened to the controls, for the application.
    pub events: Vec<KitEvent>,
}

/// A window the kit draws and answers for.
pub struct Host {
    hwnd: HWND,
    variant: Variant,
    kit: RefCell<Kit>,
    shared: Arc<Shared>,
    root: RefCell<Option<IRawElementProviderSimple>>,
    is_tracking_leave: Cell<bool>,
    is_capturing: Cell<bool>,
    is_closed: Cell<bool>,
    invalidates_window: Cell<bool>,
    notify_error: RefCell<Option<Error>>,
}

fn loword(value: isize) -> i32 {
    i32::from(value as u16 as i16)
}

fn hiword(value: isize) -> i32 {
    i32::from((value >> 16) as u16 as i16)
}

fn is_down(vk: i32) -> bool {
    // SAFETY: a plain query of the keyboard state.
    unsafe { GetKeyState(vk) < 0 }
}

fn key_of(virtual_key: u16) -> Key {
    match virtual_key {
        v if v == VK_TAB.0 => Key::Tab,
        v if v == VK_RETURN.0 => Key::Enter,
        v if v == VK_SPACE.0 => Key::Space,
        v if v == VK_ESCAPE.0 => Key::Escape,
        v if v == VK_UP.0 => Key::Up,
        v if v == VK_DOWN.0 => Key::Down,
        v if v == VK_LEFT.0 => Key::Left,
        v if v == VK_RIGHT.0 => Key::Right,
        v if v == VK_HOME.0 => Key::Home,
        v if v == VK_END.0 => Key::End,
        v if v == VK_PRIOR.0 => Key::PageUp,
        v if v == VK_NEXT.0 => Key::PageDown,
        v if v == VK_BACK.0 => Key::Backspace,
        v if v == VK_DELETE.0 => Key::Delete,
        v if v == VK_INSERT.0 => Key::Insert,
        v @ 0x41..=0x5A => Key::Letter(char::from(v as u8)),
        _ => Key::Other,
    }
}

fn client_dips(hwnd: HWND, scale: Scale) -> Result<Rect> {
    let mut client = RECT::default();
    // SAFETY: `client` is a live local and `hwnd` is the caller's window.
    unsafe { GetClientRect(hwnd, &mut client)? };
    Ok(Rect::new(
        0.0,
        0.0,
        scale.dip(client.right - client.left),
        scale.dip(client.bottom - client.top),
    ))
}

/// Whether a `WM_GETOBJECT` object id is one the kit answers: the UI Automation root, MSAA's
/// client object, or a non-negative id. UI Automation resolves the element of an event a
/// provider raised by asking the window with a positive id, and MSAA clients ask for
/// `OBJID_CLIENT`; refusing either leaves a raised event with no element. Any other negative
/// id (title bar, scroll bars, caret) belongs to the system.
fn is_automation_request(lparam: LPARAM) -> bool {
    let object_id = lparam.0 as i32;
    object_id == UiaRootObjectId || object_id == OBJID_CLIENT.0 || object_id >= 0
}

impl Host {
    /// Hosts the kit in `hwnd`, a window of this thread, on which COM must be initialised.
    pub fn new(hwnd: HWND, variant: Variant) -> Result<Host> {
        // SAFETY: a plain query; it returns 0 for a window that is not valid.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi == 0 {
            return Err(Error::from_thread());
        }
        let scale = Scale::from_dpi(dpi);
        let theme = Theme::resolve(&system_appearance(), variant);
        let kit = Kit::new(theme, scale, client_dips(hwnd, scale)?);
        let shared = Shared::new(hwnd, kit.snapshot());
        Ok(Host {
            hwnd,
            variant,
            kit: RefCell::new(kit),
            shared,
            root: RefCell::new(None),
            is_tracking_leave: Cell::new(false),
            is_capturing: Cell::new(false),
            is_closed: Cell::new(false),
            invalidates_window: Cell::new(true),
            notify_error: RefCell::new(None),
        })
    }

    pub fn set_invalidates_window(&self, invalidates: bool) {
        self.invalidates_window.set(invalidates);
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut Kit) -> R) -> R {
        let value = f(&mut self.kit.borrow_mut());
        self.settle();
        value
    }

    /// Reads the kit.
    pub fn view<R>(&self, f: impl FnOnce(&Kit) -> R) -> R {
        f(&self.kit.borrow())
    }

    /// Paints the kit's controls into a Direct2D target, between its `BeginDraw` and
    /// `EndDraw`.
    pub fn paint(&self, painter: &Painter, target: &ID2D1RenderTarget) -> Result<()> {
        let (scale, ops) = {
            let kit = self.kit.borrow();
            (kit.scale(), kit.draw())
        };
        painter.paint(target, scale, &ops)
    }

    /// Paints one control of the tree and everything under it, with the same calls as
    /// [`Host::paint`], for a window that gives parts of its tree surfaces of their own. The
    /// target's corner is the window's pixel `origin`.
    pub fn paint_subtree(
        &self,
        painter: &Painter,
        target: &ID2D1RenderTarget,
        control: ControlId,
        origin: (i32, i32),
    ) -> Result<()> {
        let (scale, ops) = {
            let kit = self.kit.borrow();
            (kit.scale(), kit.draw_subtree(control))
        };
        painter.paint_at(target, scale, &ops, origin)
    }

    /// What [`Host::paint_subtree`] would paint, as the operations: a window that keeps what
    /// it last drew can tell whether anything changed.
    pub fn subtree_ops(&self, control: ControlId) -> Vec<crate::kit::DrawOp> {
        self.kit.borrow().draw_subtree(control)
    }

    /// Whether a pointer press that began on a control still holds the pointer for this
    /// window, so that its release belongs to the kit however far it moved.
    pub fn is_capturing(&self) -> bool {
        self.is_capturing.get()
    }

    /// Tells screen readers a thing, as a status message that does not move focus: a state
    /// card that appeared, a toast. The latest one wins over those not yet spoken.
    pub fn announce(&self, text: &str) {
        if text.is_empty() || self.is_closed.get() {
            return;
        }
        // SAFETY: a plain query.
        if !unsafe { UiaClientsAreListening() }.as_bool() {
            return;
        }
        let root = match self.root_provider() {
            Ok(root) => root,
            Err(error) => {
                *self.notify_error.borrow_mut() = Some(error);
                return;
            }
        };
        // SAFETY: raises an event for the root provider of this host, alive for the call,
        // with two strings that live for it.
        let raised = unsafe {
            UiaRaiseNotificationEvent(
                &root,
                NotificationKind_Other,
                NotificationProcessing_ImportantMostRecent,
                &BSTR::from(text),
                &BSTR::from("rdx-status"),
            )
        };
        if let Err(error) = raised {
            *self.notify_error.borrow_mut() = Some(error);
        }
    }

    /// The last failure to tell an automation client of a change, if there was one. The
    /// usual cause is a client that went away while the event was on its way.
    pub fn take_notify_error(&self) -> Option<Error> {
        self.notify_error.borrow_mut().take()
    }

    /// Lets the kit handle a message of the host window.
    pub fn handle_message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Handled {
        match msg {
            WM_GETOBJECT if is_automation_request(lparam) && !self.is_closed.get() => {
                self.answer_automation(wparam, lparam)
            }
            WM_MOUSEMOVE => {
                self.track_leave();
                self.pointer(PointerEvent::Move(point(lparam)))
            }
            WM_MOUSELEAVE => {
                self.is_tracking_leave.set(false);
                self.pointer(PointerEvent::Leave)
            }
            WM_LBUTTONDOWN => self.pointer(PointerEvent::Down(point(lparam))),
            WM_LBUTTONDBLCLK => self.pointer(PointerEvent::DoubleDown(point(lparam))),
            WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => self.set_cursor(),
            WM_LBUTTONUP => self.pointer(PointerEvent::Up(point(lparam))),
            WM_CAPTURECHANGED if self.is_capturing.replace(false) => {
                self.pointer(PointerEvent::CaptureLost)
            }
            WM_KEYDOWN | WM_KEYUP => self.key(msg == WM_KEYDOWN, wparam, lparam),
            WM_SETFOCUS => self.window_focus(true),
            WM_KILLFOCUS => self.focus_moved_to(HWND(wparam.0 as *mut c_void)),
            WM_KIT_ACTIONS => self.run_actions(),
            WM_SIZE => self.resized(),
            WM_DPICHANGED => self.dpi_changed(wparam, lparam),
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => self.restyle(),
            WM_DESTROY => {
                self.disconnect();
                Handled::default()
            }
            _ => Handled::default(),
        }
    }

    fn answer_automation(&self, wparam: WPARAM, lparam: LPARAM) -> Handled {
        let root = match self.root_provider() {
            Ok(root) => root,
            Err(error) => {
                *self.notify_error.borrow_mut() = Some(error);
                return Handled::default();
            }
        };
        // SAFETY: hands UI Automation a provider for this window; both are live.
        let result = unsafe { UiaReturnRawElementProvider(self.hwnd, wparam, lparam, &root) };
        self.finished(Vec::new(), Some(result))
    }

    fn root_provider(&self) -> Result<IRawElementProviderSimple> {
        if let Some(root) = self.root.borrow().as_ref() {
            return Ok(root.clone());
        }
        let root = uia::root_provider(&self.shared)?;
        *self.root.borrow_mut() = Some(root.clone());
        Ok(root)
    }

    fn finished(&self, events: Vec<KitEvent>, result: Option<LRESULT>) -> Handled {
        Handled { result, events }
    }

    fn track_leave(&self) {
        if self.is_tracking_leave.replace(true) {
            return;
        }
        let mut request = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.hwnd,
            dwHoverTime: 0,
        };
        // SAFETY: `request` is a live local with its size set, for this host's window.
        if unsafe { TrackMouseEvent(&mut request) }.is_err() {
            self.is_tracking_leave.set(false);
        }
    }

    fn pointer(&self, event: PointerEvent) -> Handled {
        let events = self.kit.borrow_mut().pointer(event);
        self.settle();
        self.finished(events, Some(LRESULT(0)))
    }

    /// The arrow over the window's client area.
    fn set_cursor(&self) -> Handled {
        let mut at = POINT::default();
        // SAFETY: plain queries about the pointer and this thread's own window.
        let found = unsafe {
            GetCursorPos(&mut at).is_ok() && ScreenToClient(self.hwnd, &mut at).as_bool()
        };
        if !found {
            return Handled::default();
        }
        // SAFETY: loads a cursor of the system's, which is shared and never freed.
        if let Ok(handle) = unsafe { LoadCursorW(None, IDC_ARROW) } {
            // SAFETY: sets the shape for this thread's pointer over its own window.
            unsafe { SetCursor(Some(handle)) };
        }
        Handled {
            result: Some(LRESULT(1)),
            events: Vec::new(),
        }
    }

    fn key(&self, is_down_event: bool, wparam: WPARAM, lparam: LPARAM) -> Handled {
        let event = KeyEvent {
            key: key_of(wparam.0 as u16),
            phase: if is_down_event {
                KeyPhase::Down
            } else {
                KeyPhase::Up
            },
            modifiers: Modifiers {
                shift: is_down(i32::from(VK_SHIFT.0)),
                ctrl: is_down(i32::from(VK_CONTROL.0)),
                alt: is_down(i32::from(VK_MENU.0)),
            },
            is_repeat: is_down_event && (lparam.0 >> 30) & 1 == 1,
        };
        let keyed = self.kit.borrow_mut().key(event);
        self.settle();
        let result = keyed.handled.then_some(LRESULT(0));
        self.finished(keyed.events, result)
    }

    fn window_focus(&self, active: bool) -> Handled {
        let events = self.kit.borrow_mut().window_focus(active);
        self.settle();
        self.finished(events, Some(LRESULT(0)))
    }

    /// The keyboard went to `target` from the host window: anywhere but the window itself is
    /// the window losing the keyboard.
    fn focus_moved_to(&self, target: HWND) -> Handled {
        if target == self.hwnd {
            return Handled::default();
        }
        self.window_focus(false)
    }

    /// Carries out what automation clients asked for. A request that no longer holds, the
    /// control having changed since the provider checked it, has no caller left to tell.
    fn run_actions(&self) -> Handled {
        let mut events = Vec::new();
        for action in self.shared.drain() {
            if let Ok(done) = self.kit.borrow_mut().perform(action) {
                events.extend(done);
            }
        }
        self.settle();
        self.tell_focus_to_new_listener();
        self.finished(events, Some(LRESULT(0)))
    }

    /// A client that began listening for focus after the window told it has heard nothing:
    /// say again where the focus is. No borrow of the kit is held over the raise, which can
    /// bring a nested WM_GETOBJECT.
    fn tell_focus_to_new_listener(&self) {
        if !self.shared.take_focus_listener() {
            return;
        }
        let told = self.kit.borrow().told_focus();
        if let Some(focus) = told {
            if let Err(error) = uia::raise(&self.shared, &[AutomationEvent::FocusChanged(focus)]) {
                *self.notify_error.borrow_mut() = Some(error);
            }
        }
    }

    fn resized(&self) -> Handled {
        let scale = self.kit.borrow().scale();
        match client_dips(self.hwnd, scale) {
            Ok(viewport) => self.kit.borrow_mut().set_viewport(viewport),
            Err(error) => *self.notify_error.borrow_mut() = Some(error),
        }
        self.settle();
        Handled::default()
    }

    fn dpi_changed(&self, wparam: WPARAM, lparam: LPARAM) -> Handled {
        let dpi = u32::from(wparam.0 as u16);
        let scale = Scale::from_dpi(dpi);
        // The move sends WM_SIZE at once, which must read the new scale.
        self.kit.borrow_mut().set_scale(scale);
        // SAFETY: for WM_DPICHANGED the `lparam` is a pointer to the suggested window
        // rectangle, valid for the message.
        if let Some(suggested) = unsafe { (lparam.0 as *const RECT).as_ref() } {
            // SAFETY: moves this host's window to the rectangle Windows suggests.
            let moved = unsafe {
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
            if let Err(error) = moved {
                *self.notify_error.borrow_mut() = Some(error);
            }
        }
        match client_dips(self.hwnd, scale) {
            Ok(viewport) => {
                self.kit.borrow_mut().set_viewport(viewport);
            }
            Err(error) => *self.notify_error.borrow_mut() = Some(error),
        }
        self.settle();
        Handled::default()
    }

    fn restyle(&self) -> Handled {
        let theme = Theme::resolve(&system_appearance(), self.variant);
        self.kit.borrow_mut().set_theme(theme);
        self.settle();
        Handled::default()
    }

    fn settle(&self) {
        let (actions, flush) = {
            let mut kit = self.kit.borrow_mut();
            (kit.take_host_actions(), kit.flush())
        };
        if flush.repaint || !flush.automation.is_empty() {
            self.shared.publish(Arc::clone(&flush.snapshot));
        }
        if !flush.automation.is_empty() {
            if let Err(error) = uia::raise(&self.shared, &flush.automation) {
                *self.notify_error.borrow_mut() = Some(error);
            }
        }
        for action in actions {
            self.carry_out(action);
        }
        if flush.repaint && self.invalidates_window.get() {
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        }
    }

    fn carry_out(&self, action: HostAction) {
        match action {
            HostAction::FocusWindow => self.focus(self.hwnd),
            HostAction::Capture(true) => {
                self.is_capturing.set(true);
                // SAFETY: captures the pointer for this host's window, of this thread.
                let _previous = unsafe { SetCapture(self.hwnd) };
            }
            HostAction::Capture(false) => {
                self.is_capturing.set(false);
                // SAFETY: gives the capture back; the window's own capture is the only one.
                if let Err(error) = unsafe { ReleaseCapture() } {
                    *self.notify_error.borrow_mut() = Some(error);
                }
            }
        }
    }

    fn focus(&self, window: HWND) {
        // SAFETY: gives the keyboard to a window of this thread. The result is the window
        // that had it, which is none (an "error") when nothing did; a refusal shows as the
        // kit not getting its focus message.
        let _previous = unsafe { SetFocus(Some(window)) };
    }

    /// The window is going away: automation providers answer "not available" from here.
    pub fn disconnect(&self) {
        if self.is_closed.replace(true) {
            return;
        }
        self.shared.close();
        // SAFETY: tells UI Automation to drop what it holds for this window, as the
        // documentation for WM_DESTROY asks: no provider, zero for both parameters.
        unsafe {
            UiaReturnRawElementProvider(
                self.hwnd,
                WPARAM(0),
                LPARAM(0),
                None::<&IRawElementProviderSimple>,
            );
        }
        // The root is not handed out again.
        self.root.borrow_mut().take();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn point(lparam: LPARAM) -> PxPoint {
    PxPoint {
        x: loword(lparam.0),
        y: hiword(lparam.0),
    }
}

#[cfg(test)]
mod tests;
