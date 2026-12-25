//! UI Automation providers: one COM object per element of the kit's tree.
//!
//! **Threading.** The providers declare `ProviderOptions_ServerSideProvider` and nothing
//! else, so UI Automation calls them from its own threads, not the UI thread, and the
//! objects are free-threaded. They therefore never touch the kit or a window's controls.
//! Every answer is read from the immutable [`Snapshot`] the UI thread last published into
//! [`Shared`], behind a mutex held only to clone the `Arc`. A request to act (Invoke,
//! Toggle, SetValue, ...) is checked against that same snapshot, so a client gets its
//! error at once, then queued for the UI thread, which a posted message wakes
//! ([`WM_KIT_ACTIONS`]); the kit checks it again when it runs. Events are raised from the
//! UI thread, from the difference between two snapshots.
//!
//! **Lifetime.** An element is named by its [`ElementRef`], never by a pointer to a
//! control, and control ids are never reused. A provider whose element is gone from the
//! current snapshot, or whose window has been destroyed, answers
//! `UIA_E_ELEMENTNOTAVAILABLE`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows::core::{implement, Error, IUnknown, IUnknownImpl, Interface, Result, BOOL, HRESULT};
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayDestroy, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::{
    IInvokeProvider, IInvokeProvider_Impl, IRangeValueProvider, IRangeValueProvider_Impl,
    IRawElementProviderAdviseEvents, IRawElementProviderAdviseEvents_Impl,
    IRawElementProviderFragment, IRawElementProviderFragmentRoot, IRawElementProviderSimple,
    IToggleProvider, IToggleProvider_Impl, NavigateDirection, NavigateDirection_FirstChild,
    NavigateDirection_LastChild, NavigateDirection_NextSibling, NavigateDirection_Parent,
    NavigateDirection_PreviousSibling, OrientationType_Horizontal, ProviderOptions,
    ProviderOptions_ServerSideProvider, StructureChangeType_ChildAdded,
    StructureChangeType_ChildRemoved, ToggleState, ToggleState_Off, ToggleState_On,
    UIA_AutomationFocusChangedEventId, UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ControlTypePropertyId, UIA_FrameworkIdPropertyId,
    UIA_HasKeyboardFocusPropertyId, UIA_HelpTextPropertyId, UIA_InvokePatternId,
    UIA_Invoke_InvokedEventId, UIA_IsContentElementPropertyId, UIA_IsControlElementPropertyId,
    UIA_IsEnabledPropertyId, UIA_IsKeyboardFocusablePropertyId, UIA_IsOffscreenPropertyId,
    UIA_NamePropertyId, UIA_OrientationPropertyId, UIA_PaneControlTypeId,
    UIA_PositionInSetPropertyId, UIA_RadioButtonControlTypeId, UIA_RangeValuePatternId,
    UIA_RangeValueValuePropertyId, UIA_SizeOfSetPropertyId, UIA_SliderControlTypeId,
    UIA_TextControlTypeId, UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId,
    UiaAppendRuntimeId, UiaClientsAreListening, UiaHostProviderFromHwnd, UiaRaiseAutomationEvent,
    UiaRaiseAutomationPropertyChangedEvent, UiaRaiseStructureChangedEvent, UiaRect,
    UIA_CONTROLTYPE_ID, UIA_EVENT_ID, UIA_E_ELEMENTNOTAVAILABLE, UIA_E_ELEMENTNOTENABLED,
    UIA_E_NOTSUPPORTED, UIA_PATTERN_ID, UIA_PROPERTY_ID,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use com::{
    RawElementProviderFragment, RawElementProviderFragmentRoot,
    RawElementProviderFragmentRoot_Impl, RawElementProviderFragment_Impl, RawElementProviderSimple,
    RawElementProviderSimple_Impl,
};

/// Local COM interface mirrors for UIA interfaces whose optional `[out, retval]` interface
/// pointers (`GetPatternProvider`, `HostRawElementProvider`, `Navigate`, `GetFocus`) must write
/// explicit `NULL` when returning `S_OK`.
///
/// The `windows 0.62.2` generated `*_Vtbl` thunks return `Err(Error::empty())` (`S_OK`) without
/// writing `*pretval`, leaving non-pre-zeroed COM caller slots uninitialized (UB/UAF in native
/// UIA clients). These mirrors use identical IIDs and `#[repr(C)]` vtable layouts, return
/// `Result<Option<T>>`, and always write `NULL` before returning `S_OK` or an error.
#[allow(non_camel_case_types, non_snake_case, clippy::cast_ptr_alignment)]
mod com {
    use std::ffi::c_void;

    use windows::core::{IUnknown, IUnknownImpl, Interface, Result, HRESULT};
    use windows::Win32::Foundation::E_POINTER;
    use windows::Win32::System::Com::SAFEARRAY;
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        IRawElementProviderFragment, IRawElementProviderFragmentRoot, IRawElementProviderSimple,
        NavigateDirection, ProviderOptions, UiaRect, UIA_PATTERN_ID, UIA_PROPERTY_ID,
    };

    windows_core::imp::define_interface!(
        RawElementProviderSimple,
        RawElementProviderSimple_Vtbl,
        0xd6dd68d1_86fd_4332_8666_9abedea2d24c
    );
    windows_core::imp::interface_hierarchy!(RawElementProviderSimple, windows_core::IUnknown);

    #[repr(C)]
    pub struct RawElementProviderSimple_Vtbl {
        pub base__: windows_core::IUnknown_Vtbl,
        pub ProviderOptions:
            unsafe extern "system" fn(*mut c_void, *mut ProviderOptions) -> HRESULT,
        pub GetPatternProvider:
            unsafe extern "system" fn(*mut c_void, UIA_PATTERN_ID, *mut *mut c_void) -> HRESULT,
        pub GetPropertyValue:
            unsafe extern "system" fn(*mut c_void, UIA_PROPERTY_ID, *mut VARIANT) -> HRESULT,
        pub HostRawElementProvider:
            unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    }

    pub trait RawElementProviderSimple_Impl: IUnknownImpl {
        fn ProviderOptions(&self) -> Result<ProviderOptions>;
        fn GetPatternProvider(&self, patternid: UIA_PATTERN_ID) -> Result<Option<IUnknown>>;
        fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT>;
        fn HostRawElementProvider(&self) -> Result<Option<IRawElementProviderSimple>>;
    }

    impl RawElementProviderSimple_Vtbl {
        pub const fn new<Identity: RawElementProviderSimple_Impl, const OFFSET: isize>() -> Self {
            unsafe extern "system" fn ProviderOptions<
                Identity: RawElementProviderSimple_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut ProviderOptions,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderSimple_Impl::ProviderOptions(this) {
                        Ok(ok__) => {
                            pretval.write(ok__);
                            HRESULT(0)
                        }
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn GetPatternProvider<
                Identity: RawElementProviderSimple_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                patternid: UIA_PATTERN_ID,
                pretval: *mut *mut c_void,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderSimple_Impl::GetPatternProvider(this, patternid) {
                        Ok(Some(ok__)) => {
                            pretval.write(ok__.into_raw());
                            HRESULT(0)
                        }
                        Ok(None) => HRESULT(0),
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn GetPropertyValue<
                Identity: RawElementProviderSimple_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                propertyid: UIA_PROPERTY_ID,
                pretval: *mut VARIANT,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderSimple_Impl::GetPropertyValue(this, propertyid) {
                        Ok(ok__) => {
                            pretval.write(ok__);
                            HRESULT(0)
                        }
                        Err(err) => {
                            pretval.write(VARIANT::default());
                            err.into()
                        }
                    }
                }
            }
            unsafe extern "system" fn HostRawElementProvider<
                Identity: RawElementProviderSimple_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut *mut c_void,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderSimple_Impl::HostRawElementProvider(this) {
                        Ok(Some(ok__)) => {
                            pretval.write(ok__.into_raw());
                            HRESULT(0)
                        }
                        Ok(None) => HRESULT(0),
                        Err(err) => err.into(),
                    }
                }
            }
            Self {
                base__: windows_core::IUnknown_Vtbl::new::<Identity, OFFSET>(),
                ProviderOptions: ProviderOptions::<Identity, OFFSET>,
                GetPatternProvider: GetPatternProvider::<Identity, OFFSET>,
                GetPropertyValue: GetPropertyValue::<Identity, OFFSET>,
                HostRawElementProvider: HostRawElementProvider::<Identity, OFFSET>,
            }
        }

        pub fn matches(iid: &windows_core::GUID) -> bool {
            iid == &<RawElementProviderSimple as Interface>::IID
        }
    }

    impl windows_core::RuntimeName for RawElementProviderSimple {}

    windows_core::imp::define_interface!(
        RawElementProviderFragment,
        RawElementProviderFragment_Vtbl,
        0xf7063da8_8359_439c_9297_bbc5299a7d87
    );
    windows_core::imp::interface_hierarchy!(RawElementProviderFragment, windows_core::IUnknown);

    #[repr(C)]
    pub struct RawElementProviderFragment_Vtbl {
        pub base__: windows_core::IUnknown_Vtbl,
        pub Navigate:
            unsafe extern "system" fn(*mut c_void, NavigateDirection, *mut *mut c_void) -> HRESULT,
        pub GetRuntimeId: unsafe extern "system" fn(*mut c_void, *mut *mut SAFEARRAY) -> HRESULT,
        pub BoundingRectangle: unsafe extern "system" fn(*mut c_void, *mut UiaRect) -> HRESULT,
        pub GetEmbeddedFragmentRoots:
            unsafe extern "system" fn(*mut c_void, *mut *mut SAFEARRAY) -> HRESULT,
        pub SetFocus: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        pub FragmentRoot: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    }

    pub trait RawElementProviderFragment_Impl: IUnknownImpl {
        fn Navigate(
            &self,
            direction: NavigateDirection,
        ) -> Result<Option<IRawElementProviderFragment>>;
        fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY>;
        fn BoundingRectangle(&self) -> Result<UiaRect>;
        fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY>;
        fn SetFocus(&self) -> Result<()>;
        fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot>;
    }

    impl RawElementProviderFragment_Vtbl {
        pub const fn new<Identity: RawElementProviderFragment_Impl, const OFFSET: isize>() -> Self {
            unsafe extern "system" fn Navigate<
                Identity: RawElementProviderFragment_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                direction: NavigateDirection,
                pretval: *mut *mut c_void,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragment_Impl::Navigate(this, direction) {
                        Ok(Some(ok__)) => {
                            pretval.write(ok__.into_raw());
                            HRESULT(0)
                        }
                        Ok(None) => HRESULT(0),
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn GetRuntimeId<
                Identity: RawElementProviderFragment_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut *mut SAFEARRAY,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragment_Impl::GetRuntimeId(this) {
                        Ok(ok__) => {
                            pretval.write(ok__);
                            HRESULT(0)
                        }
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn BoundingRectangle<
                Identity: RawElementProviderFragment_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut UiaRect,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragment_Impl::BoundingRectangle(this) {
                        Ok(ok__) => {
                            pretval.write(ok__);
                            HRESULT(0)
                        }
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn GetEmbeddedFragmentRoots<
                Identity: RawElementProviderFragment_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut *mut SAFEARRAY,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragment_Impl::GetEmbeddedFragmentRoots(this) {
                        Ok(ok__) => {
                            pretval.write(ok__);
                            HRESULT(0)
                        }
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn SetFocus<
                Identity: RawElementProviderFragment_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
            ) -> HRESULT {
                unsafe {
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    RawElementProviderFragment_Impl::SetFocus(this).into()
                }
            }
            unsafe extern "system" fn FragmentRoot<
                Identity: RawElementProviderFragment_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut *mut c_void,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragment_Impl::FragmentRoot(this) {
                        Ok(ok__) => {
                            pretval.write(ok__.into_raw());
                            HRESULT(0)
                        }
                        Err(err) => err.into(),
                    }
                }
            }
            Self {
                base__: windows_core::IUnknown_Vtbl::new::<Identity, OFFSET>(),
                Navigate: Navigate::<Identity, OFFSET>,
                GetRuntimeId: GetRuntimeId::<Identity, OFFSET>,
                BoundingRectangle: BoundingRectangle::<Identity, OFFSET>,
                GetEmbeddedFragmentRoots: GetEmbeddedFragmentRoots::<Identity, OFFSET>,
                SetFocus: SetFocus::<Identity, OFFSET>,
                FragmentRoot: FragmentRoot::<Identity, OFFSET>,
            }
        }

        pub fn matches(iid: &windows_core::GUID) -> bool {
            iid == &<RawElementProviderFragment as Interface>::IID
        }
    }

    impl windows_core::RuntimeName for RawElementProviderFragment {}

    windows_core::imp::define_interface!(
        RawElementProviderFragmentRoot,
        RawElementProviderFragmentRoot_Vtbl,
        0x620ce2a5_ab8f_40a9_86cb_de3c75599b58
    );
    windows_core::imp::interface_hierarchy!(RawElementProviderFragmentRoot, windows_core::IUnknown);

    #[repr(C)]
    pub struct RawElementProviderFragmentRoot_Vtbl {
        pub base__: windows_core::IUnknown_Vtbl,
        pub ElementProviderFromPoint:
            unsafe extern "system" fn(*mut c_void, f64, f64, *mut *mut c_void) -> HRESULT,
        pub GetFocus: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    }

    pub trait RawElementProviderFragmentRoot_Impl: IUnknownImpl {
        fn ElementProviderFromPoint(
            &self,
            x: f64,
            y: f64,
        ) -> Result<Option<IRawElementProviderFragment>>;
        fn GetFocus(&self) -> Result<Option<IRawElementProviderFragment>>;
    }

    impl RawElementProviderFragmentRoot_Vtbl {
        pub const fn new<Identity: RawElementProviderFragmentRoot_Impl, const OFFSET: isize>(
        ) -> Self {
            unsafe extern "system" fn ElementProviderFromPoint<
                Identity: RawElementProviderFragmentRoot_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                x: f64,
                y: f64,
                pretval: *mut *mut c_void,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragmentRoot_Impl::ElementProviderFromPoint(this, x, y)
                    {
                        Ok(Some(ok__)) => {
                            pretval.write(ok__.into_raw());
                            HRESULT(0)
                        }
                        Ok(None) => HRESULT(0),
                        Err(err) => err.into(),
                    }
                }
            }
            unsafe extern "system" fn GetFocus<
                Identity: RawElementProviderFragmentRoot_Impl,
                const OFFSET: isize,
            >(
                this: *mut c_void,
                pretval: *mut *mut c_void,
            ) -> HRESULT {
                if pretval.is_null() {
                    return E_POINTER;
                }
                unsafe {
                    pretval.write(std::ptr::null_mut());
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    match RawElementProviderFragmentRoot_Impl::GetFocus(this) {
                        Ok(Some(ok__)) => {
                            pretval.write(ok__.into_raw());
                            HRESULT(0)
                        }
                        Ok(None) => HRESULT(0),
                        Err(err) => err.into(),
                    }
                }
            }
            Self {
                base__: windows_core::IUnknown_Vtbl::new::<Identity, OFFSET>(),
                ElementProviderFromPoint: ElementProviderFromPoint::<Identity, OFFSET>,
                GetFocus: GetFocus::<Identity, OFFSET>,
            }
        }

        pub fn matches(iid: &windows_core::GUID) -> bool {
            iid == &<RawElementProviderFragmentRoot as Interface>::IID
        }
    }

    impl windows_core::RuntimeName for RawElementProviderFragmentRoot {}
}

use crate::kit::{
    Action, ActionError, AutomationEvent, ControlType, ElementData, ElementRef, Property,
    PropertyValue, PxPoint, Snapshot, StructureChange, ToggleState as KitToggle,
};

/// What the kit's elements say they are drawn by, for a client that asks which framework
/// built an element.
const FRAMEWORK_ID: &str = "RDX";

/// Posted to the window when a client's request has been queued for the UI thread.
pub const WM_KIT_ACTIONS: u32 = WM_APP + 0x50;

struct SharedState {
    alive: bool,
    snapshot: Arc<Snapshot>,
    actions: VecDeque<Action>,
    /// A client began listening for focus changes since the window last told its focus:
    /// UI Automation delivers a provider's focus events to no one until a client's
    /// registration has been advised, so what was raised before that was never heard.
    is_focus_listener_untold: bool,
}

/// What the UI thread shares with the providers, and everything it shares.
pub(crate) struct Shared {
    hwnd: isize,
    state: Mutex<SharedState>,
}

// The providers run on threads of UI Automation's choosing: this must stay thread-safe.
const _: fn() = || {
    fn is_thread_safe<T: Send + Sync>() {}
    is_thread_safe::<Shared>();
};

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The data behind each of these stays valid whatever panicked while holding the lock.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn failure(code: u32) -> Error {
    Error::from(HRESULT(code as i32))
}

fn action_error(error: ActionError) -> Error {
    match error {
        ActionError::Unavailable => failure(UIA_E_ELEMENTNOTAVAILABLE),
        ActionError::NotEnabled => failure(UIA_E_ELEMENTNOTENABLED),
        ActionError::NotSupported => failure(UIA_E_NOTSUPPORTED),
        ActionError::InvalidArgument => Error::from(E_INVALIDARG),
    }
}

impl Shared {
    pub(crate) fn new(hwnd: HWND, snapshot: Arc<Snapshot>) -> Arc<Shared> {
        Arc::new(Shared {
            hwnd: hwnd.0 as isize,
            state: Mutex::new(SharedState {
                alive: true,
                snapshot,
                actions: VecDeque::new(),
                is_focus_listener_untold: false,
            }),
        })
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }

    pub(crate) fn publish(&self, snapshot: Arc<Snapshot>) {
        locked(&self.state).snapshot = snapshot;
    }

    fn snapshot(&self) -> Result<Arc<Snapshot>> {
        let state = locked(&self.state);
        if state.alive {
            Ok(Arc::clone(&state.snapshot))
        } else {
            Err(failure(UIA_E_ELEMENTNOTAVAILABLE))
        }
    }

    /// Validates and queues an action for the UI thread and wakes it, serialized with
    /// [`Self::close`] so `PostMessageW` never targets a closed or recycled window handle.
    fn act(&self, action: Action) -> Result<()> {
        let mut state = locked(&self.state);
        if !state.alive {
            return Err(failure(UIA_E_ELEMENTNOTAVAILABLE));
        }
        state.snapshot.check(&action).map_err(action_error)?;
        state.actions.push_back(action);
        // SAFETY: `state` is held across `PostMessageW`, serializing against `close()` during
        // `WM_DESTROY` so `hwnd` cannot be destroyed and recycled while posting; `PostMessageW`
        // is asynchronous and does not re-enter the window procedure.
        if unsafe { PostMessageW(Some(self.hwnd()), WM_KIT_ACTIONS, WPARAM(0), LPARAM(0)) }.is_err()
        {
            state.actions.pop_back();
            return Err(failure(UIA_E_ELEMENTNOTAVAILABLE));
        }
        Ok(())
    }

    /// A client has begun listening for focus changes: the UI thread must tell it where
    /// the focus is. A burst of advices wakes the window once.
    fn focus_listener_added(&self) {
        let mut state = locked(&self.state);
        if !state.alive || state.is_focus_listener_untold {
            return;
        }
        state.is_focus_listener_untold = true;
        // SAFETY: `state` is held across `PostMessageW`, serializing against `close()` during
        // `WM_DESTROY` so `hwnd` cannot be destroyed and recycled while posting.
        if unsafe { PostMessageW(Some(self.hwnd()), WM_KIT_ACTIONS, WPARAM(0), LPARAM(0)) }.is_err()
        {
            state.is_focus_listener_untold = false;
        }
    }

    /// Whether a client began listening for focus since the window last told its focus;
    /// the window asks once per wake-up, so the flag is cleared as it is read.
    pub(crate) fn take_focus_listener(&self) -> bool {
        let mut state = locked(&self.state);
        state.alive && std::mem::take(&mut state.is_focus_listener_untold)
    }

    /// The queued actions, oldest first, for the UI thread.
    pub(crate) fn drain(&self) -> Vec<Action> {
        locked(&self.state).actions.drain(..).collect()
    }

    /// The window is going away: every provider answers "not available" from now on.
    pub(crate) fn close(&self) {
        let mut state = locked(&self.state);
        state.alive = false;
        state.is_focus_listener_untold = false;
        state.actions.clear();
    }
}

fn control_type_id(kind: ControlType) -> UIA_CONTROLTYPE_ID {
    match kind {
        ControlType::Pane => UIA_PaneControlTypeId,
        ControlType::Button => UIA_ButtonControlTypeId,
        ControlType::CheckBox => UIA_CheckBoxControlTypeId,
        ControlType::RadioButton => UIA_RadioButtonControlTypeId,
        ControlType::Slider => UIA_SliderControlTypeId,
        ControlType::Text => UIA_TextControlTypeId,
    }
}

/// The runtime id of an element below the root: the append marker, then the control id
/// in two halves and the item (one more than its index, or 0, which every element is now).
fn runtime_id(key: ElementRef) -> [i32; 4] {
    let id = key.control.value();
    [
        UiaAppendRuntimeId as i32,
        id as i32,
        (id >> 32) as i32,
        key.item.map_or(0, |i| i as i32 + 1),
    ]
}

fn safe_array_of_i32(values: &[i32]) -> Result<*mut SAFEARRAY> {
    // SAFETY: creates a vector of the given length; the result is checked for null.
    let array = unsafe { SafeArrayCreateVector(VT_I4, 0, values.len() as u32) };
    if array.is_null() {
        return Err(Error::from(E_OUTOFMEMORY));
    }
    for (index, value) in values.iter().enumerate() {
        let at = index as i32;
        // SAFETY: `at` is in range and `value` points at an i32, which is copied.
        let put = unsafe { SafeArrayPutElement(array, &at, std::ptr::from_ref(value).cast()) };
        if let Err(error) = put {
            // SAFETY: the array was created above and nothing else holds it.
            let _ = unsafe { SafeArrayDestroy(array) };
            return Err(error);
        }
    }
    Ok(array)
}

#[implement(
    RawElementProviderSimple,
    RawElementProviderFragment,
    RawElementProviderFragmentRoot,
    IRawElementProviderAdviseEvents,
    IInvokeProvider,
    IToggleProvider,
    IRangeValueProvider
)]
struct Element {
    shared: Arc<Shared>,
    key: ElementRef,
}

/// The provider of one element, as the interface UI Automation first asks for.
pub(crate) fn provider(shared: &Arc<Shared>, key: ElementRef) -> IRawElementProviderSimple {
    let raw: RawElementProviderSimple = Element {
        shared: Arc::clone(shared),
        key,
    }
    .into();
    raw.cast::<IRawElementProviderSimple>()
        .expect("Element implements IRawElementProviderSimple")
}

pub(crate) fn root_provider(shared: &Arc<Shared>) -> Result<IRawElementProviderSimple> {
    Ok(provider(shared, shared.snapshot()?.root()))
}

impl Element {
    /// Runs `f` on this element's entry in the current snapshot, or fails as the
    /// element's absence requires.
    fn read<T>(&self, f: impl FnOnce(&Snapshot, &ElementData) -> Result<T>) -> Result<T> {
        let snapshot = self.shared.snapshot()?;
        let element = snapshot
            .get(self.key)
            .ok_or_else(|| failure(UIA_E_ELEMENTNOTAVAILABLE))?;
        f(&snapshot, element)
    }

    fn act(&self, action: Action) -> Result<()> {
        self.shared.act(action)
    }

    fn sibling_provider(&self, key: ElementRef) -> IRawElementProviderSimple {
        provider(&self.shared, key)
    }

    fn fragment(&self, key: ElementRef) -> Result<IRawElementProviderFragment> {
        self.sibling_provider(key).cast()
    }

    fn is_root(&self, snapshot: &Snapshot) -> bool {
        snapshot.root() == self.key
    }
}

impl RawElementProviderSimple_Impl for Element_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> Result<Option<IUnknown>> {
        self.read(|_, element| {
            let owed = &element.patterns;
            let has = match pattern {
                p if p == UIA_InvokePatternId => owed.invoke,
                p if p == UIA_TogglePatternId => owed.toggle.is_some(),
                p if p == UIA_RangeValuePatternId => owed.range_value.is_some(),
                _ => false,
            };
            if has {
                Ok(Some(self.to_object().to_interface::<IUnknown>()))
            } else {
                Ok(None)
            }
        })
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        self.read(|snapshot, element| {
            // The root stands for the window, whose own provider answers what the kit does
            // not set: its class, control type, focusability and the rest. The kit adds
            // only a name the application gave it.
            if self.is_root(snapshot) {
                return Ok(
                    if property == UIA_NamePropertyId && !element.name.is_empty() {
                        VARIANT::from(element.name.as_str())
                    } else {
                        VARIANT::default()
                    },
                );
            }
            Ok(match property {
                p if p == UIA_NamePropertyId => VARIANT::from(element.name.as_str()),
                p if p == UIA_HelpTextPropertyId && !element.help.is_empty() => {
                    VARIANT::from(element.help.as_str())
                }
                p if p == UIA_ControlTypePropertyId => {
                    VARIANT::from(control_type_id(element.control_type).0)
                }
                p if p == UIA_IsEnabledPropertyId => VARIANT::from(element.enabled),
                p if p == UIA_IsKeyboardFocusablePropertyId => {
                    VARIANT::from(element.focusable && element.enabled)
                }
                p if p == UIA_HasKeyboardFocusPropertyId => {
                    VARIANT::from(snapshot.focus() == Some(self.key))
                }
                p if p == UIA_IsOffscreenPropertyId => VARIANT::from(element.offscreen),
                p if p == UIA_IsControlElementPropertyId || p == UIA_IsContentElementPropertyId => {
                    VARIANT::from(true)
                }
                p if p == UIA_FrameworkIdPropertyId => VARIANT::from(FRAMEWORK_ID),
                p if p == UIA_PositionInSetPropertyId => element
                    .position
                    .map_or_else(VARIANT::default, |(at, _)| VARIANT::from(at as i32)),
                p if p == UIA_SizeOfSetPropertyId => element
                    .position
                    .map_or_else(VARIANT::default, |(_, of)| VARIANT::from(of as i32)),
                p if p == UIA_AutomationIdPropertyId => {
                    let item = self.key.item.map_or(String::new(), |i| format!("-{i}"));
                    VARIANT::from(format!("kit-{}{item}", self.key.control.value()).as_str())
                }
                p if p == UIA_OrientationPropertyId
                    && element.control_type == ControlType::Slider =>
                {
                    VARIANT::from(OrientationType_Horizontal.0)
                }
                _ => VARIANT::default(),
            })
        })
    }

    fn HostRawElementProvider(&self) -> Result<Option<IRawElementProviderSimple>> {
        self.read(|snapshot, _| {
            if self.is_root(snapshot) {
                // SAFETY: asks UI Automation for the provider of this host's own window.
                unsafe { UiaHostProviderFromHwnd(self.shared.hwnd()) }.map(Some)
            } else {
                Ok(None)
            }
        })
    }
}

impl RawElementProviderFragment_Impl for Element_Impl {
    fn Navigate(
        &self,
        direction: NavigateDirection,
    ) -> Result<Option<IRawElementProviderFragment>> {
        self.read(|snapshot, _| {
            let target = match direction {
                d if d == NavigateDirection_Parent => snapshot.parent(self.key),
                d if d == NavigateDirection_NextSibling => snapshot.next_sibling(self.key),
                d if d == NavigateDirection_PreviousSibling => snapshot.previous_sibling(self.key),
                d if d == NavigateDirection_FirstChild => snapshot.first_child(self.key),
                d if d == NavigateDirection_LastChild => snapshot.last_child(self.key),
                _ => None,
            };
            target.map(|key| self.fragment(key)).transpose()
        })
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        self.read(|snapshot, _| {
            // The window's own provider names the root.
            if self.is_root(snapshot) {
                Ok(std::ptr::null_mut())
            } else {
                safe_array_of_i32(&runtime_id(self.key))
            }
        })
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        self.read(|_, element| {
            let bounds = element.bounds;
            let mut origin = POINT {
                x: bounds.left,
                y: bounds.top,
            };
            // SAFETY: `origin` is a live local; a handle that is no longer a window fails.
            if !unsafe { ClientToScreen(self.shared.hwnd(), &mut origin) }.as_bool() {
                return Err(failure(UIA_E_ELEMENTNOTAVAILABLE));
            }
            Ok(UiaRect {
                left: f64::from(origin.x),
                top: f64::from(origin.y),
                width: f64::from(bounds.width()),
                height: f64::from(bounds.height()),
            })
        })
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        self.act(Action::SetFocus(self.key))
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let root = self.shared.snapshot()?.root();
        self.sibling_provider(root).cast()
    }
}

impl RawElementProviderFragmentRoot_Impl for Element_Impl {
    fn ElementProviderFromPoint(
        &self,
        x: f64,
        y: f64,
    ) -> Result<Option<IRawElementProviderFragment>> {
        let snapshot = self.shared.snapshot()?;
        let mut at = POINT {
            x: x as i32,
            y: y as i32,
        };
        // SAFETY: `at` is a live local; a handle that is no longer a window fails.
        if !unsafe { ScreenToClient(self.shared.hwnd(), &mut at) }.as_bool() {
            return Err(failure(UIA_E_ELEMENTNOTAVAILABLE));
        }
        self.fragment(snapshot.element_at(PxPoint { x: at.x, y: at.y }))
            .map(Some)
    }

    fn GetFocus(&self) -> Result<Option<IRawElementProviderFragment>> {
        let focus = self.shared.snapshot()?.focus();
        focus.map(|key| self.fragment(key)).transpose()
    }
}

impl IRawElementProviderAdviseEvents_Impl for Element_Impl {
    fn AdviseEventAdded(
        &self,
        eventid: UIA_EVENT_ID,
        _propertyids: *const SAFEARRAY,
    ) -> Result<()> {
        if eventid == UIA_AutomationFocusChangedEventId {
            self.shared.focus_listener_added();
        }
        // Failing the advice helps no client, and a window that is gone has nobody to tell.
        Ok(())
    }

    fn AdviseEventRemoved(
        &self,
        _eventid: UIA_EVENT_ID,
        _propertyids: *const SAFEARRAY,
    ) -> Result<()> {
        Ok(())
    }
}

impl IInvokeProvider_Impl for Element_Impl {
    fn Invoke(&self) -> Result<()> {
        self.act(Action::Invoke(self.key))
    }
}

impl IToggleProvider_Impl for Element_Impl {
    fn Toggle(&self) -> Result<()> {
        self.act(Action::Toggle(self.key))
    }

    fn ToggleState(&self) -> Result<ToggleState> {
        self.read(|_, element| match element.patterns.toggle {
            Some(KitToggle::On) => Ok(ToggleState_On),
            Some(KitToggle::Off) => Ok(ToggleState_Off),
            None => Err(failure(UIA_E_NOTSUPPORTED)),
        })
    }
}

impl Element {
    fn range<T>(&self, f: impl FnOnce(crate::kit::RangeState, bool) -> T) -> Result<T> {
        self.read(|_, element| match element.patterns.range_value {
            Some(range) => Ok(f(range, element.enabled)),
            None => Err(failure(UIA_E_NOTSUPPORTED)),
        })
    }
}

impl IRangeValueProvider_Impl for Element_Impl {
    fn SetValue(&self, value: f64) -> Result<()> {
        self.act(Action::SetValue(self.key, value))
    }

    fn Value(&self) -> Result<f64> {
        self.range(|range, _| range.value)
    }

    fn IsReadOnly(&self) -> Result<BOOL> {
        self.range(|_, enabled| BOOL::from(!enabled))
    }

    fn Maximum(&self) -> Result<f64> {
        self.range(|range, _| range.max)
    }

    fn Minimum(&self) -> Result<f64> {
        self.range(|range, _| range.min)
    }

    fn LargeChange(&self) -> Result<f64> {
        self.range(|range, _| range.large_change)
    }

    fn SmallChange(&self) -> Result<f64> {
        self.range(|range, _| range.small_change)
    }
}

fn property_id(property: Property) -> UIA_PROPERTY_ID {
    match property {
        Property::Name => UIA_NamePropertyId,
        Property::IsEnabled => UIA_IsEnabledPropertyId,
        Property::ToggleState => UIA_ToggleToggleStatePropertyId,
        Property::RangeValue => UIA_RangeValueValuePropertyId,
    }
}

fn variant(value: &PropertyValue) -> VARIANT {
    match value {
        PropertyValue::Bool(b) => VARIANT::from(*b),
        PropertyValue::Int(i) => VARIANT::from(*i),
        PropertyValue::Float(f) => VARIANT::from(*f),
        PropertyValue::Text(t) => VARIANT::from(t.as_str()),
    }
}

/// The element that raises a structure change, by UI Automation's convention: an added child
/// is its own sender; a removed one is gone, so its parent is the sender and the child is
/// named by its runtime id.
fn structure_sender(parent: ElementRef, child: ElementRef, change: StructureChange) -> ElementRef {
    match change {
        StructureChange::ChildAdded => child,
        StructureChange::ChildRemoved => parent,
    }
}

fn raise_one(shared: &Arc<Shared>, event: &AutomationEvent) -> Result<()> {
    match event {
        AutomationEvent::FocusChanged(key) => {
            // SAFETY: raises an event for a provider that is alive for the call.
            unsafe {
                UiaRaiseAutomationEvent(&provider(shared, *key), UIA_AutomationFocusChangedEventId)
            }
        }
        AutomationEvent::Invoked(key) => {
            // SAFETY: as above.
            unsafe { UiaRaiseAutomationEvent(&provider(shared, *key), UIA_Invoke_InvokedEventId) }
        }
        AutomationEvent::PropertyChanged {
            element,
            property,
            old,
            new,
        } => {
            // SAFETY: as above, with two VARIANTs that live for the call.
            unsafe {
                UiaRaiseAutomationPropertyChangedEvent(
                    &provider(shared, *element),
                    property_id(*property),
                    &variant(old),
                    &variant(new),
                )
            }
        }
        AutomationEvent::Structure {
            parent,
            child,
            change,
        } => {
            let sender = provider(shared, structure_sender(*parent, *child, *change));
            match change {
                // No runtime id is given for an added child: it is the sender.
                StructureChange::ChildAdded => {
                    // SAFETY: raises an event for a provider that is alive for the call.
                    unsafe {
                        UiaRaiseStructureChangedEvent(
                            &sender,
                            StructureChangeType_ChildAdded,
                            std::ptr::null_mut(),
                            0,
                        )
                    }
                }
                StructureChange::ChildRemoved => {
                    let mut id = runtime_id(*child);
                    // SAFETY: `id` is a live array of the length given.
                    unsafe {
                        UiaRaiseStructureChangedEvent(
                            &sender,
                            StructureChangeType_ChildRemoved,
                            id.as_mut_ptr(),
                            id.len() as i32,
                        )
                    }
                }
            }
        }
    }
}

/// Tells listening clients what changed. Every event is tried; the first failure, usually
/// a client that went away mid-event, is returned.
pub(crate) fn raise(shared: &Arc<Shared>, events: &[AutomationEvent]) -> Result<()> {
    // SAFETY: a plain query.
    if events.is_empty() || !unsafe { UiaClientsAreListening() }.as_bool() {
        return Ok(());
    }
    // A window that has gone tells nobody.
    shared.snapshot()?;
    let mut first = Ok(());
    for event in events {
        let sent = raise_one(shared, event);
        if first.is_ok() {
            first = sent;
        }
    }
    first
}

#[cfg(test)]
mod tests;
