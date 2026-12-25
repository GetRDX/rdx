//! What a screen reader sees of the caption bar: the bar is a window drawn by hand, so its
//! three buttons are children of an accessible object that answers for them, numbered 1 to 3
//! from the left, with the window's own object (the system's) answering for the bar itself.

use std::rc::Rc;

use windows::core::{implement, Error, Interface, Result, BSTR, PCWSTR};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOTIMPL, HWND, LRESULT, POINT, RECT, RPC_E_DISCONNECTED, S_FALSE, WPARAM,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    IDispatch, IDispatch_Impl, ITypeInfo, DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CreateStdAccessibleObject, IAccessible, IAccessible_Impl, LresultFromObject, NAVDIR_FIRSTCHILD,
    NAVDIR_LASTCHILD, NAVDIR_LEFT, NAVDIR_NEXT, NAVDIR_PREVIOUS, NAVDIR_RIGHT,
    ROLE_SYSTEM_PUSHBUTTON, ROLE_SYSTEM_TITLEBAR,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, OBJID_CLIENT};

use super::{post, state_rc, BarState, CaptionCommand};
use crate::window::app_stream::{caption_button_span, CaptionButton, CaptionHit, CAPTION_BUTTONS};

/// The bar's accessible object: the window's own, with three buttons as its children,
/// numbered 1 to 3 from the left.
// Not agile: the object holds this thread's window, state and system object, so it must be
// marshalled to its callers, not handed to them directly from any thread.
#[implement(IAccessible, Agile = false)]
struct Accessible {
    hwnd: HWND,
    state: Rc<BarState>,
    /// The system's object for the window, which answers for the window itself.
    window: IAccessible,
}

/// The state of a pressed button, in the bits of `accState`.
const STATE_PRESSED: i32 = 0x8;
/// The state of a button the pointer is on.
const STATE_HOT_TRACKED: i32 = 0x80;

pub(super) fn accessible_answer(hwnd: HWND, wparam: WPARAM) -> Option<LRESULT> {
    // SAFETY: a bar of this module, on this thread.
    let state = unsafe { state_rc(hwnd) }?;
    let mut raw = std::ptr::null_mut();
    // SAFETY: the system's object for this window, which comes back as an owned interface.
    let window = unsafe {
        CreateStdAccessibleObject(hwnd, OBJID_CLIENT.0, &IAccessible::IID, &mut raw).ok()?;
        IAccessible::from_raw(raw)
    };
    let object: IAccessible = Accessible {
        hwnd,
        state,
        window,
    }
    .into();
    // SAFETY: the object is marshalled for the caller, and ours to drop after.
    Some(unsafe { LresultFromObject(&IAccessible::IID, wparam, &object) })
}

/// The child a `varchild` names: 0 for the window itself, 1 to 3 for a button.
fn child_of(varchild: &VARIANT) -> Result<i32> {
    i32::try_from(varchild).map_err(|_| Error::from(E_INVALIDARG))
}

/// The button a child number names: none for the window itself (0), and an error for a
/// number the object has no child for.
fn button_of(child: i32) -> Result<Option<CaptionButton>> {
    if child == 0 {
        return Ok(None);
    }
    usize::try_from(child - 1)
        .ok()
        .and_then(|index| CAPTION_BUTTONS.get(index).copied())
        .map(Some)
        .ok_or_else(|| Error::from(E_INVALIDARG))
}

fn no_value() -> Error {
    Error::from(S_FALSE)
}

impl Accessible {
    /// Whether the bar's window is still there: once it is not, a client that kept this
    /// object is told so, and nothing is posted to a window handle that may be reused.
    fn live(&self) -> Result<()> {
        if self.state.is_alive.get() {
            Ok(())
        } else {
            Err(Error::from(RPC_E_DISCONNECTED))
        }
    }

    fn button(&self, varchild: &VARIANT) -> Result<Option<CaptionButton>> {
        self.live()?;
        button_of(child_of(varchild)?)
    }
}

impl IDispatch_Impl for Accessible_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(0)
    }

    fn GetTypeInfo(&self, _: u32, _: u32) -> Result<ITypeInfo> {
        Err(E_NOTIMPL.into())
    }

    fn GetIDsOfNames(
        &self,
        _: *const windows::core::GUID,
        _: *const PCWSTR,
        _: u32,
        _: u32,
        _: *mut i32,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(
        &self,
        _: i32,
        _: *const windows::core::GUID,
        _: u32,
        _: DISPATCH_FLAGS,
        _: *const DISPPARAMS,
        _: *mut VARIANT,
        _: *mut EXCEPINFO,
        _: *mut u32,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IAccessible_Impl for Accessible_Impl {
    fn accParent(&self) -> Result<IDispatch> {
        self.live()?;
        unsafe { self.window.accParent() }
    }

    fn accChildCount(&self) -> Result<i32> {
        self.live()?;
        Ok(CAPTION_BUTTONS.len() as i32)
    }

    fn get_accChild(&self, varchild: &VARIANT) -> Result<IDispatch> {
        // A button is a simple element: it has no object of its own.
        match self.button(varchild)? {
            Some(_) => Err(no_value()),
            None => unsafe { self.window.get_accChild(varchild) },
        }
    }

    fn get_accName(&self, varchild: &VARIANT) -> Result<BSTR> {
        match self.button(varchild)? {
            Some(button) => Ok(BSTR::from(self.state.name_of(button))),
            None => Ok(BSTR::from(self.state.title.borrow().as_str())),
        }
    }

    fn get_accValue(&self, varchild: &VARIANT) -> Result<BSTR> {
        match self.button(varchild)? {
            Some(_) => Err(no_value()),
            None => unsafe { self.window.get_accValue(varchild) },
        }
    }

    fn get_accDescription(&self, varchild: &VARIANT) -> Result<BSTR> {
        match self.button(varchild)? {
            Some(_) => Err(no_value()),
            None => unsafe { self.window.get_accDescription(varchild) },
        }
    }

    fn get_accRole(&self, varchild: &VARIANT) -> Result<VARIANT> {
        let role = match self.button(varchild)? {
            Some(_) => ROLE_SYSTEM_PUSHBUTTON,
            None => ROLE_SYSTEM_TITLEBAR,
        };
        Ok(VARIANT::from(role as i32))
    }

    fn get_accState(&self, varchild: &VARIANT) -> Result<VARIANT> {
        let Some(button) = self.button(varchild)? else {
            return unsafe { self.window.get_accState(varchild) };
        };
        let mut state = 0;
        if self.state.pressed.get() == Some(button) {
            state |= STATE_PRESSED;
        }
        if self.state.hot.get() == Some(button) {
            state |= STATE_HOT_TRACKED;
        }
        Ok(VARIANT::from(state))
    }

    fn get_accHelp(&self, varchild: &VARIANT) -> Result<BSTR> {
        match self.button(varchild)? {
            Some(_) => Err(no_value()),
            None => unsafe { self.window.get_accHelp(varchild) },
        }
    }

    fn get_accHelpTopic(&self, _: *mut BSTR, _: &VARIANT) -> Result<i32> {
        self.live()?;
        Err(E_NOTIMPL.into())
    }

    fn get_accKeyboardShortcut(&self, _: &VARIANT) -> Result<BSTR> {
        self.live()?;
        Err(no_value())
    }

    fn accFocus(&self) -> Result<VARIANT> {
        // The bar never takes the keyboard: S_FALSE, no child has the focus.
        self.live()?;
        Err(no_value())
    }

    fn accSelection(&self) -> Result<VARIANT> {
        self.live()?;
        Err(no_value())
    }

    fn get_accDefaultAction(&self, varchild: &VARIANT) -> Result<BSTR> {
        match self.button(varchild)? {
            Some(_) => Ok(BSTR::from(self.state.words.get().press)),
            None => Err(no_value()),
        }
    }

    fn accSelect(&self, _: i32, _: &VARIANT) -> Result<()> {
        self.live()?;
        Err(E_NOTIMPL.into())
    }

    fn accLocation(
        &self,
        left: *mut i32,
        top: *mut i32,
        width: *mut i32,
        height: *mut i32,
        varchild: &VARIANT,
    ) -> Result<()> {
        let Some(button) = self.button(varchild)? else {
            return unsafe { self.window.accLocation(left, top, width, height, varchild) };
        };
        let mut window = RECT::default();
        // SAFETY: a rectangle that lives for the call; the caller's pointers are valid for
        // writes, as the interface requires.
        unsafe {
            GetWindowRect(self.hwnd, &mut window)?;
            let (from, to) = caption_button_span(
                button,
                window.right - window.left,
                self.state.dpi.get().max(96),
            );
            left.write(window.left + from);
            top.write(window.top);
            width.write(to - from);
            height.write(window.bottom - window.top);
        }
        Ok(())
    }

    fn accNavigate(&self, direction: i32, varstart: &VARIANT) -> Result<VARIANT> {
        self.live()?;
        let start = child_of(varstart)?;
        button_of(start)?;
        let count = CAPTION_BUTTONS.len() as i32;
        let target = match (u32::try_from(direction).unwrap_or(0), start) {
            (NAVDIR_FIRSTCHILD, 0) => 1,
            (NAVDIR_LASTCHILD, 0) => count,
            (NAVDIR_NEXT | NAVDIR_RIGHT, 1..) => start + 1,
            (NAVDIR_PREVIOUS | NAVDIR_LEFT, 1..) => start - 1,
            (_, 0) => return unsafe { self.window.accNavigate(direction, varstart) },
            _ => 0,
        };
        if (1..=count).contains(&target) {
            Ok(VARIANT::from(target))
        } else {
            // S_FALSE: nothing lies that way.
            Err(no_value())
        }
    }

    fn accHitTest(&self, x: i32, y: i32) -> Result<VARIANT> {
        self.live()?;
        let mut at = POINT { x, y };
        let mut client = RECT::default();
        // SAFETY: a point and a rectangle that live for the call; this thread's own window.
        let is_inside = unsafe {
            ScreenToClient(self.hwnd, &mut at).as_bool()
                && GetClientRect(self.hwnd, &mut client).is_ok()
        };
        if !is_inside {
            return Err(E_INVALIDARG.into());
        }
        let is_over_bar = (0..client.right).contains(&at.x) && (0..client.bottom).contains(&at.y);
        let child = match self.state.hit(self.hwnd, (at.x, at.y)) {
            // Outside the bar, and on its strip that lets the pointer through: not ours.
            _ if !is_over_bar => return Err(no_value()),
            CaptionHit::Through => return Err(no_value()),
            CaptionHit::Button(button) => {
                1 + CAPTION_BUTTONS
                    .iter()
                    .position(|&b| b == button)
                    .unwrap_or(0) as i32
            }
            CaptionHit::Title => 0,
        };
        Ok(VARIANT::from(child))
    }

    fn accDoDefaultAction(&self, varchild: &VARIANT) -> Result<()> {
        let button = self
            .button(varchild)?
            .ok_or_else(|| Error::from(E_NOTIMPL))?;
        post(self.hwnd, CaptionCommand::of_button(button));
        Ok(())
    }

    fn put_accName(&self, _: &VARIANT, _: &BSTR) -> Result<()> {
        self.live()?;
        Err(E_NOTIMPL.into())
    }

    fn put_accValue(&self, _: &VARIANT, _: &BSTR) -> Result<()> {
        self.live()?;
        Err(E_NOTIMPL.into())
    }
}
