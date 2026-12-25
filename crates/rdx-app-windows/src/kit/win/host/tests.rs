//! The host on a real (hidden) window: how it answers automation for its window.

use super::*;
use std::sync::Once;
use windows::core::w;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Accessibility::UiaRootObjectId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};

thread_local! {
    static HOST: RefCell<Option<Rc<Host>>> = const { RefCell::new(None) };
}

use std::rc::Rc;

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let host = HOST.with(|h| h.borrow().clone());
    if let Some(result) = host.and_then(|h| h.handle_message(msg, wparam, lparam).result) {
        return result;
    }
    // SAFETY: the default procedure takes the arguments it was given.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct Fixture {
    window: HWND,
    host: Rc<Host>,
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("RdxKitHostTest"),
            ..Default::default()
        };
        // SAFETY: registers a class of this module with a window procedure of this module.
        assert_ne!(unsafe { RegisterClassExW(&class) }, 0);
    });
}

impl Fixture {
    fn new() -> Fixture {
        // SAFETY: initialises COM for this test thread, as `Host::new` asks.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        register_class();
        // SAFETY: creates a hidden top-level window of the class above on this thread.
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("RdxKitHostTest"),
                w!("host test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                400,
                300,
                None,
                None,
                None,
                None,
            )
        }
        .expect("a window can be created");
        let host = Rc::new(Host::new(window, Variant::FollowSystem).unwrap());
        HOST.with(|h| *h.borrow_mut() = Some(Rc::clone(&host)));
        Fixture { window, host }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: destroys the window this fixture created; its procedure still needs the
        // host while it goes.
        let _ = unsafe { DestroyWindow(self.window) };
        HOST.with(|h| *h.borrow_mut() = None);
    }
}

#[test]
fn the_window_hands_out_no_provider_once_it_is_disconnected() {
    let f = Fixture::new();
    let ask = || {
        f.host
            .handle_message(WM_GETOBJECT, WPARAM(0), LPARAM(UiaRootObjectId as isize))
    };
    assert!(ask().result.is_some(), "a live window answers for itself");
    f.host.disconnect();
    assert!(ask().result.is_none());
}

#[test]
fn the_window_answers_automation_for_its_events_and_client_area() {
    use windows::Win32::UI::WindowsAndMessaging::{OBJID_CLIENT, OBJID_TITLEBAR};
    const EVENT_LOOKUP_ID: isize = 4;
    let f = Fixture::new();
    let ask = |id: isize| {
        f.host
            .handle_message(WM_GETOBJECT, WPARAM(0), LPARAM(id))
            .result
    };
    let client = OBJID_CLIENT.0 as isize;
    let titlebar = OBJID_TITLEBAR.0 as isize;
    assert!(
        ask(EVENT_LOOKUP_ID).is_some(),
        "an event lookup is answered"
    );
    assert!(ask(client).is_some(), "MSAA's client object is answered");
    assert!(
        ask(titlebar).is_none(),
        "a non-client object is the system's"
    );
    f.host.disconnect();
    assert!(ask(EVENT_LOOKUP_ID).is_none());
    assert!(ask(client).is_none());
}

#[test]
fn a_client_that_starts_listening_for_focus_wakes_the_window_once() {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{
        IRawElementProviderAdviseEvents, UIA_AutomationFocusChangedEventId,
        UIA_Invoke_InvokedEventId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE};
    let f = Fixture::new();
    let advise: IRawElementProviderAdviseEvents = f
        .host
        .root_provider()
        .expect("the root provider")
        .cast()
        .expect("the root takes advice");
    let wakes = || {
        let mut count = 0;
        let mut message = MSG::default();
        // SAFETY: takes this test's own window's queued wake-ups off its thread's queue.
        while unsafe {
            PeekMessageW(
                &mut message,
                Some(f.window),
                WM_KIT_ACTIONS,
                WM_KIT_ACTIONS,
                PM_REMOVE,
            )
        }
        .as_bool()
        {
            count += 1;
        }
        count
    };
    wakes();
    // SAFETY: advises a live provider of an event, with no property list.
    let listen = |event| unsafe { advise.AdviseEventAdded(event, std::ptr::null()) }.unwrap();
    listen(UIA_AutomationFocusChangedEventId);
    listen(UIA_AutomationFocusChangedEventId);
    assert_eq!(wakes(), 1, "a burst of advice is one wake-up");
    listen(UIA_AutomationFocusChangedEventId);
    assert_eq!(
        wakes(),
        0,
        "advice before the window ran is already covered"
    );
    f.host.handle_message(WM_KIT_ACTIONS, WPARAM(0), LPARAM(0));
    listen(UIA_Invoke_InvokedEventId);
    assert_eq!(wakes(), 0, "only focus advice wakes the window");
    listen(UIA_AutomationFocusChangedEventId);
    assert_eq!(
        wakes(),
        1,
        "once the window ran, the next advice wakes it again"
    );
}
