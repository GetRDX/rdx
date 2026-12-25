//! The providers at their COM boundary, as a UI Automation client reaches them: through the
//! interfaces, on a real window handle, with the snapshot a real kit publishes.

use super::*;
use crate::kit::{
    ButtonSpec, Content, KeyEvent, Kit, PanelShape, PanelSpec, Rect, Scale, SliderRange,
    SliderSpec, SystemAppearance, Theme, ToggleRole, ToggleSpec, Variant,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Ole::{SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound};
use windows::Win32::System::Variant::VT_BSTR;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, PeekMessageW, MSG, PM_REMOVE, WINDOW_EX_STYLE, WS_OVERLAPPED,
};

struct Fixture {
    window: HWND,
    kit: Kit,
    shared: Arc<Shared>,
    button: crate::kit::ControlId,
    check: crate::kit::ControlId,
    slider: crate::kit::ControlId,
}

fn create_window(
    parent: Option<HWND>,
    class: PCWSTR,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
) -> HWND {
    // SAFETY: creates a window of a system class on this thread; the caller destroys it.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR::null(),
            style,
            20,
            30,
            400,
            300,
            parent,
            None,
            None,
            None,
        )
    }
    .expect("a window can be created")
}

impl Fixture {
    fn new() -> Fixture {
        // SAFETY: initialises COM for this test thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let window = create_window(None, w!("STATIC"), WS_OVERLAPPED);
        let theme = Theme::resolve(
            &SystemAppearance::light(crate::kit::win::system_appearance().grid),
            Variant::FollowSystem,
        );
        let mut kit = Kit::new(theme, Scale::IDENTITY, Rect::new(0.0, 0.0, 400.0, 300.0));
        kit.window_focus(true);
        let root = kit.root();
        let button = kit
            .add_button(
                root,
                ButtonSpec::new(
                    "Connect",
                    Content::Text("Connect".into()),
                    Rect::new(10.0, 10.0, 80.0, 28.0),
                ),
            )
            .unwrap();
        let check = kit
            .add_toggle(
                root,
                ToggleSpec::new(
                    "Show statistics",
                    Content::Text("Show statistics".into()),
                    ToggleRole::CheckBox,
                    Rect::new(10.0, 50.0, 120.0, 28.0),
                ),
            )
            .unwrap();
        let slider = kit
            .add_slider(
                root,
                SliderSpec {
                    name: "Volume".into(),
                    range: SliderRange {
                        min: 0.0,
                        max: 100.0,
                        step: 5.0,
                        large_step: 20.0,
                    },
                    value: 50.0,
                    bounds: Rect::new(20.0, 250.0, 200.0, 28.0),
                    enabled: true,
                },
            )
            .unwrap();
        let shared = Shared::new(window, kit.flush().snapshot);
        Fixture {
            window,
            kit,
            shared,
            button,
            check,
            slider,
        }
    }

    fn republish(&mut self) {
        let flush = self.kit.flush();
        self.shared.publish(flush.snapshot);
    }

    fn simple(&self, id: crate::kit::ControlId) -> IRawElementProviderSimple {
        provider(&self.shared, ElementRef::control(id))
    }

    fn root(&self) -> IRawElementProviderSimple {
        root_provider(&self.shared).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: destroys the window this fixture created.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

// Every COM call below is made on a provider the fixture created, with out parameters that
// live for the call; the interface methods are `unsafe` for that reason alone.
fn name_of(p: &IRawElementProviderSimple) -> String {
    text_of(p, UIA_NamePropertyId)
}

fn text_of(p: &IRawElementProviderSimple, property: UIA_PROPERTY_ID) -> String {
    // SAFETY: see above.
    let value = unsafe { p.GetPropertyValue(property) }.unwrap();
    // SAFETY: the variant was filled by the provider as a BSTR, which the assertion checks.
    unsafe {
        let inner = &value.Anonymous.Anonymous;
        assert_eq!(inner.vt, VT_BSTR);
        inner.Anonymous.bstrVal.to_string()
    }
}

fn int_of(p: &IRawElementProviderSimple, property: UIA_PROPERTY_ID) -> i32 {
    // SAFETY: see above.
    i32::try_from(&unsafe { p.GetPropertyValue(property) }.unwrap()).unwrap()
}

fn bool_of(p: &IRawElementProviderSimple, property: UIA_PROPERTY_ID) -> bool {
    // SAFETY: see above.
    bool::try_from(&unsafe { p.GetPropertyValue(property) }.unwrap()).unwrap()
}

fn code_of<T>(result: Result<T>) -> i32 {
    match result {
        Err(error) => error.code().0,
        Ok(_) => panic!("the call should have failed"),
    }
}

fn hresult(code: u32) -> i32 {
    code as i32
}

fn runtime_id_of(p: &IRawElementProviderSimple) -> Option<Vec<i32>> {
    let fragment: IRawElementProviderFragment = p.cast().unwrap();
    // SAFETY: the array is read within its bounds and is ours to destroy after.
    unsafe {
        let array = fragment.GetRuntimeId().unwrap();
        if array.is_null() {
            return None;
        }
        let (low, high) = (
            SafeArrayGetLBound(array, 1).unwrap(),
            SafeArrayGetUBound(array, 1).unwrap(),
        );
        let ids = (low..=high)
            .map(|at| {
                let mut id = 0i32;
                SafeArrayGetElement(array, &at, std::ptr::from_mut(&mut id).cast()).unwrap();
                id
            })
            .collect();
        SafeArrayDestroy(array).unwrap();
        Some(ids)
    }
}

/// Carries a provider to another thread. The providers are free-threaded by design, and
/// this is what the test checks.
struct Handle(IRawElementProviderSimple);

// SAFETY: the provider holds only an `Arc<Shared>` and an element name; see `Shared`.
unsafe impl Send for Handle {}

fn pending_action_messages(window: HWND) -> usize {
    let mut count = 0;
    let mut message = MSG::default();
    // SAFETY: drains this thread's posted wake-ups for the fixture window.
    while unsafe {
        PeekMessageW(
            &mut message,
            Some(window),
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
}

#[test]
fn a_provider_answers_the_properties_a_client_asks_for_from_the_snapshot() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let button = f.simple(f.button);
        assert_eq!(name_of(&button), "Connect");
        assert_eq!(
            int_of(&button, UIA_ControlTypePropertyId),
            UIA_ButtonControlTypeId.0
        );
        assert!(bool_of(&button, UIA_IsEnabledPropertyId));
        assert!(bool_of(&button, UIA_IsKeyboardFocusablePropertyId));
        assert!(!bool_of(&button, UIA_HasKeyboardFocusPropertyId));
        assert_eq!(
            int_of(&f.simple(f.check), UIA_ControlTypePropertyId),
            UIA_CheckBoxControlTypeId.0
        );
        assert_eq!(
            int_of(&f.simple(f.slider), UIA_ControlTypePropertyId),
            UIA_SliderControlTypeId.0
        );
        assert_eq!(
            int_of(&f.simple(f.slider), UIA_OrientationPropertyId),
            OrientationType_Horizontal.0
        );
        assert!(
            f.simple(f.button)
                .GetPropertyValue(UIA_OrientationPropertyId)
                .unwrap()
                .is_empty(),
            "a property that does not apply is empty"
        );
    }
}

#[test]
fn focus_and_enabled_reach_a_client_after_the_ui_thread_publishes_them() {
    let mut f = Fixture::new();
    let button = f.simple(f.button);
    f.kit.key(KeyEvent::down(crate::kit::Key::Tab));
    assert!(
        !bool_of(&button, UIA_HasKeyboardFocusPropertyId),
        "nothing is seen before it is published"
    );
    f.republish();
    assert!(bool_of(&button, UIA_HasKeyboardFocusPropertyId));
    f.kit.set_enabled(f.button, false).unwrap();
    f.republish();
    assert!(!bool_of(&button, UIA_IsEnabledPropertyId));
}

#[test]
fn each_control_hands_out_the_patterns_it_owes_and_no_others() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let owes = |id, pattern| f.simple(id).GetPatternProvider(pattern).is_ok();
        assert!(owes(f.button, UIA_InvokePatternId));
        assert!(!owes(f.button, UIA_TogglePatternId));
        assert!(owes(f.check, UIA_TogglePatternId));
        assert!(!owes(f.check, UIA_InvokePatternId));
        assert!(owes(f.slider, UIA_RangeValuePatternId));
        assert!(!owes(f.slider, UIA_InvokePatternId));
    }
}

#[test]
fn a_provider_names_its_framework_and_its_place_in_a_set() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let mut f = Fixture::new();
        let framework = |p: &IRawElementProviderSimple| text_of(p, UIA_FrameworkIdPropertyId);
        assert_eq!(framework(&f.simple(f.button)), "RDX");
        assert!(
            f.simple(f.button)
                .GetPropertyValue(UIA_PositionInSetPropertyId)
                .unwrap()
                .is_empty(),
            "a button outside a panel has no place in a set"
        );

        let root = f.kit.root();
        let panel = f
            .kit
            .add_panel(
                root,
                PanelSpec {
                    name: "Pill".into(),
                    bounds: Rect::new(10.0, 120.0, 200.0, 40.0),
                    shape: PanelShape::Pill,
                    has_shadow: false,
                },
            )
            .unwrap();
        let mut in_panel = |name: &str, x: f32| {
            let spec = ButtonSpec::new(
                name,
                Content::Text(name.into()),
                Rect::new(x, 124.0, 60.0, 32.0),
            );
            f.kit.add_button(panel, spec).unwrap()
        };
        in_panel("Keyboard", 14.0);
        let second = in_panel("Disconnect", 80.0);
        f.republish();
        let second = f.simple(second);
        assert_eq!(int_of(&second, UIA_PositionInSetPropertyId), 2);
        assert_eq!(int_of(&second, UIA_SizeOfSetPropertyId), 2);
    }
}

#[test]
fn the_pattern_providers_report_the_state_of_the_snapshot() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let mut f = Fixture::new();
        let toggle: IToggleProvider = f.simple(f.check).cast().unwrap();
        assert_eq!(toggle.ToggleState().unwrap(), ToggleState_Off);
        let range: IRangeValueProvider = f.simple(f.slider).cast().unwrap();
        assert_eq!(
            (
                range.Value().unwrap(),
                range.Minimum().unwrap(),
                range.Maximum().unwrap(),
                range.SmallChange().unwrap(),
                range.LargeChange().unwrap()
            ),
            (50.0, 0.0, 100.0, 5.0, 20.0)
        );
        assert!(!range.IsReadOnly().unwrap().as_bool());

        f.kit
            .perform(Action::Toggle(ElementRef::control(f.check)))
            .unwrap();
        f.kit
            .perform(Action::SetValue(ElementRef::control(f.slider), 75.0))
            .unwrap();
        f.republish();
        assert_eq!(toggle.ToggleState().unwrap(), ToggleState_On);
        assert_eq!(range.Value().unwrap(), 75.0);
    }
}

#[test]
fn navigation_through_the_fragment_interface_follows_the_tree() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let root: IRawElementProviderFragment = f.root().cast().unwrap();
        let step = |from: &IRawElementProviderFragment, direction| -> Option<String> {
            from.Navigate(direction)
                .ok()
                .map(|next| name_of(&next.cast().unwrap()))
        };
        assert_eq!(
            step(&root, NavigateDirection_FirstChild).as_deref(),
            Some("Connect")
        );
        assert_eq!(
            step(&root, NavigateDirection_LastChild).as_deref(),
            Some("Volume")
        );
        let first: IRawElementProviderFragment =
            root.Navigate(NavigateDirection_FirstChild).unwrap();
        assert_eq!(
            step(&first, NavigateDirection_NextSibling).as_deref(),
            Some("Show statistics")
        );
        assert_eq!(step(&first, NavigateDirection_PreviousSibling), None);
        assert!(
            root.Navigate(NavigateDirection_Parent).is_err(),
            "the window's own provider is above the root"
        );
        let parent = first.Navigate(NavigateDirection_Parent).unwrap();
        assert_eq!(
            runtime_id_of(&parent.cast().unwrap()),
            None,
            "and it is the root"
        );
        let fragment_root = first.FragmentRoot().unwrap();
        let from_root: IRawElementProviderFragment = fragment_root.cast().unwrap();
        assert!(from_root.Navigate(NavigateDirection_FirstChild).is_ok());
    }
}

#[test]
fn runtime_ids_are_stable_and_differ_between_elements() {
    let f = Fixture::new();
    let id = |p: &IRawElementProviderSimple| {
        runtime_id_of(p).expect("an element below the root has one")
    };
    assert_eq!(id(&f.simple(f.button)), id(&f.simple(f.button)));
    assert_ne!(id(&f.simple(f.button)), id(&f.simple(f.check)));
    assert_eq!(id(&f.simple(f.button))[0], UiaAppendRuntimeId as i32);
    assert_eq!(runtime_id_of(&f.root()), None);
}

#[test]
fn a_bounding_rectangle_is_in_screen_coordinates() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let mut origin = POINT { x: 0, y: 0 };
        assert!(ClientToScreen(f.window, &mut origin).as_bool());
        let fragment: IRawElementProviderFragment = f.simple(f.button).cast().unwrap();
        let rect = fragment.BoundingRectangle().unwrap();
        assert_eq!(
            (rect.left, rect.top, rect.width, rect.height),
            (
                f64::from(origin.x + 10),
                f64::from(origin.y + 10),
                80.0,
                28.0
            )
        );
    }
}

#[test]
fn the_window_answers_for_itself_and_a_drawn_control_has_no_host() {
    let f = Fixture::new();
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        assert!(
            f.root().HostRawElementProvider().is_ok(),
            "the window is the root's host"
        );
        assert!(
            f.simple(f.button).HostRawElementProvider().is_err(),
            "a drawn control has none"
        );
    }
}

#[test]
fn a_request_to_act_is_checked_then_queued_for_the_ui_thread_and_wakes_it() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let invoke: IInvokeProvider = f.simple(f.button).cast().unwrap();
        invoke.Invoke().unwrap();
        let range: IRangeValueProvider = f.simple(f.slider).cast().unwrap();
        range.SetValue(80.0).unwrap();
        assert_eq!(
            f.shared.drain(),
            vec![
                Action::Invoke(ElementRef::control(f.button)),
                Action::SetValue(ElementRef::control(f.slider), 80.0)
            ]
        );
        assert_eq!(
            pending_action_messages(f.window),
            2,
            "each request posts a wake-up"
        );
        assert!(f.shared.drain().is_empty());
    }
}

#[test]
fn a_request_that_cannot_succeed_fails_at_once_with_the_right_error_and_queues_nothing() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let mut f = Fixture::new();
        let toggle_on_a_button: IToggleProvider = f.simple(f.button).cast().unwrap();
        assert_eq!(
            code_of(toggle_on_a_button.Toggle()),
            hresult(UIA_E_NOTSUPPORTED)
        );
        let range: IRangeValueProvider = f.simple(f.slider).cast().unwrap();
        assert_eq!(code_of(range.SetValue(101.0)), E_INVALIDARG.0);
        f.kit.set_enabled(f.button, false).unwrap();
        f.republish();
        let invoke: IInvokeProvider = f.simple(f.button).cast().unwrap();
        assert_eq!(code_of(invoke.Invoke()), hresult(UIA_E_ELEMENTNOTENABLED));
        assert!(f.shared.drain().is_empty());
        assert_eq!(pending_action_messages(f.window), 0);
    }
}

#[test]
fn a_provider_whose_control_is_gone_answers_that_it_is_not_available() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let mut f = Fixture::new();
        let button = f.simple(f.button);
        let invoke: IInvokeProvider = button.cast().unwrap();
        f.kit.remove(f.button).unwrap();
        f.republish();
        let gone = hresult(UIA_E_ELEMENTNOTAVAILABLE);
        assert_eq!(code_of(button.GetPropertyValue(UIA_NamePropertyId)), gone);
        assert_eq!(code_of(invoke.Invoke()), gone);
        let fragment: IRawElementProviderFragment = button.cast().unwrap();
        assert_eq!(code_of(fragment.Navigate(NavigateDirection_Parent)), gone);
        assert_eq!(code_of(fragment.BoundingRectangle()), gone);
        assert!(f.shared.drain().is_empty());
    }
}

#[test]
fn every_provider_answers_not_available_once_the_window_is_closed() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let slider = f.simple(f.slider);
        f.shared.close();
        assert_eq!(
            code_of(slider.GetPropertyValue(UIA_NamePropertyId)),
            hresult(UIA_E_ELEMENTNOTAVAILABLE)
        );
        let range: IRangeValueProvider = slider.cast().unwrap();
        assert_eq!(code_of(range.Value()), hresult(UIA_E_ELEMENTNOTAVAILABLE));
        assert_eq!(
            code_of(range.SetValue(10.0)),
            hresult(UIA_E_ELEMENTNOTAVAILABLE)
        );
    }
}

#[test]
fn providers_answer_on_a_thread_that_is_not_the_one_that_made_them() {
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let f = Fixture::new();
        let slider = Handle(f.simple(f.slider));
        let answered = std::thread::spawn(move || {
            let slider = slider;
            let range: IRangeValueProvider = slider.0.cast().unwrap();
            (name_of(&slider.0), range.Value().unwrap())
        })
        .join()
        .unwrap();
        assert_eq!(answered, ("Volume".to_owned(), 50.0));
    }
}

#[test]
fn raising_events_with_no_client_listening_does_nothing_and_succeeds() {
    let f = Fixture::new();
    let events = [
        AutomationEvent::FocusChanged(ElementRef::control(f.button)),
        AutomationEvent::Invoked(ElementRef::control(f.button)),
    ];
    assert!(raise(&f.shared, &events).is_ok());
}

#[test]
fn the_root_leaves_what_it_does_not_set_to_the_windows_own_provider() {
    let mut f = Fixture::new();
    // SAFETY: COM calls on the fixture's own providers; see the note on the helpers.
    unsafe {
        let root = f.root();
        for property in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_IsKeyboardFocusablePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
        ] {
            assert!(
                root.GetPropertyValue(property).unwrap().is_empty(),
                "property {} is the window's to answer",
                property.0
            );
        }
        let root_element = f.kit.root();
        f.kit.set_name(root_element, "Main window").unwrap();
        f.republish();
        assert_eq!(
            name_of(&root),
            "Main window",
            "a name the application set is the kit's"
        );
    }
}

#[test]
fn an_added_child_raises_its_own_structure_change_and_a_removed_one_its_parents() {
    let parent = ElementRef::control(crate::kit::ControlId(1));
    let child = ElementRef::control(crate::kit::ControlId(2));
    assert_eq!(
        structure_sender(parent, child, StructureChange::ChildAdded),
        child
    );
    assert_eq!(
        structure_sender(parent, child, StructureChange::ChildRemoved),
        parent,
        "the child is gone, and is named by its runtime id"
    );
}

const OUT_POISON: usize = 0xDEAD_BEEF;

/// Invokes a raw COM vtable method with a non-pre-zeroed `[out, retval]` pointer slot filled
/// with `OUT_POISON`. Fails deterministically if the callee returns `S_OK` without explicitly
/// writing `NULL` or a valid pointer into `*pretval`.
unsafe fn call_poisoned_out_ptr<T>(call: impl FnOnce(*mut *mut T) -> HRESULT) -> (HRESULT, *mut T) {
    let mut out = OUT_POISON as *mut T;
    let hr = call(&mut out);
    if hr.is_ok() {
        assert_ne!(
            out as usize, OUT_POISON,
            "COM method returned {hr:?} without writing to [out, retval]"
        );
    }
    (hr, out)
}

#[test]
fn com_mirror_vtables_match_windows_uia_iids_and_sizes() {
    use std::mem::size_of;
    use windows::Win32::UI::Accessibility::{
        IRawElementProviderFragmentRoot_Vtbl, IRawElementProviderFragment_Vtbl,
        IRawElementProviderSimple_Vtbl,
    };

    assert_eq!(
        RawElementProviderSimple::IID,
        IRawElementProviderSimple::IID
    );
    assert_eq!(
        size_of::<com::RawElementProviderSimple_Vtbl>(),
        size_of::<IRawElementProviderSimple_Vtbl>()
    );
    assert_eq!(
        RawElementProviderFragment::IID,
        IRawElementProviderFragment::IID
    );
    assert_eq!(
        size_of::<com::RawElementProviderFragment_Vtbl>(),
        size_of::<IRawElementProviderFragment_Vtbl>()
    );
    assert_eq!(
        RawElementProviderFragmentRoot::IID,
        IRawElementProviderFragmentRoot::IID
    );
    assert_eq!(
        size_of::<com::RawElementProviderFragmentRoot_Vtbl>(),
        size_of::<IRawElementProviderFragmentRoot_Vtbl>()
    );
}

#[test]
fn optional_com_out_pointers_explicitly_write_null_into_non_pre_zeroed_slots() {
    use windows::Win32::Foundation::{E_POINTER, S_OK};

    let mut f = Fixture::new();
    let root_simple = f.root();
    let button_simple = f.simple(f.button);
    let root_fragment: IRawElementProviderFragment = root_simple.cast().unwrap();
    let button_fragment: IRawElementProviderFragment = button_simple.cast().unwrap();
    let root_fr: IRawElementProviderFragmentRoot = root_simple.cast().unwrap();

    // SAFETY: invokes real COM vtable entries on our own live providers with stack-allocated
    // poisoned out-pointer slots, releasing every non-null returned interface pointer.
    unsafe {
        // 1. GetPatternProvider: absent -> S_OK + NULL; present -> S_OK + valid COM pointer.
        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&button_simple).GetPatternProvider)(
                button_simple.as_raw(),
                UIA_TogglePatternId,
                slot,
            )
        });
        assert_eq!(hr, S_OK);
        assert!(out.is_null(), "absent pattern must write NULL");

        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&button_simple).GetPatternProvider)(
                button_simple.as_raw(),
                UIA_InvokePatternId,
                slot,
            )
        });
        assert_eq!(hr, S_OK);
        assert!(!out.is_null());
        drop(IUnknown::from_raw(out));

        // 2. HostRawElementProvider: non-root -> S_OK + NULL; root -> S_OK + valid host provider.
        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&button_simple).HostRawElementProvider)(button_simple.as_raw(), slot)
        });
        assert_eq!(hr, S_OK);
        assert!(
            out.is_null(),
            "non-root HostRawElementProvider must write NULL"
        );

        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&root_simple).HostRawElementProvider)(root_simple.as_raw(), slot)
        });
        assert_eq!(hr, S_OK);
        assert!(!out.is_null());
        drop(IRawElementProviderSimple::from_raw(out));

        // 3. Navigate: missing direction -> S_OK + NULL; valid direction -> S_OK + valid fragment.
        for (provider, direction) in [
            (&root_fragment, NavigateDirection_Parent),
            (&button_fragment, NavigateDirection_PreviousSibling),
            (&button_fragment, NavigateDirection_FirstChild),
            (&button_fragment, NavigateDirection_LastChild),
        ] {
            let (hr, out) = call_poisoned_out_ptr(|slot| {
                (Interface::vtable(provider).Navigate)(provider.as_raw(), direction, slot)
            });
            assert_eq!(hr, S_OK);
            assert!(
                out.is_null(),
                "missing Navigate({direction:?}) must write NULL"
            );
        }

        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&root_fragment).Navigate)(
                root_fragment.as_raw(),
                NavigateDirection_FirstChild,
                slot,
            )
        });
        assert_eq!(hr, S_OK);
        assert!(!out.is_null());
        drop(IRawElementProviderFragment::from_raw(out));

        // 4. GetRuntimeId (root) and GetEmbeddedFragmentRoots write NULL into poisoned slots.
        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&root_fragment).GetRuntimeId)(root_fragment.as_raw(), slot)
        });
        assert_eq!(hr, S_OK);
        assert!(out.is_null());

        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&button_fragment).GetEmbeddedFragmentRoots)(
                button_fragment.as_raw(),
                slot,
            )
        });
        assert_eq!(hr, S_OK);
        assert!(out.is_null());

        // 5. GetFocus: unfocused -> S_OK + NULL; focused -> S_OK + valid fragment.
        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&root_fr).GetFocus)(root_fr.as_raw(), slot)
        });
        assert_eq!(hr, S_OK);
        assert!(out.is_null(), "unfocused GetFocus must write NULL");

        f.kit.key(KeyEvent::down(crate::kit::Key::Tab));
        f.republish();
        let (hr, out) = call_poisoned_out_ptr(|slot| {
            (Interface::vtable(&root_fr).GetFocus)(root_fr.as_raw(), slot)
        });
        assert_eq!(hr, S_OK);
        assert!(!out.is_null());
        drop(IRawElementProviderFragment::from_raw(out));

        // 6. Null [out, retval] pointer returns E_POINTER rather than dereferencing NULL.
        assert_eq!(
            (Interface::vtable(&button_simple).GetPatternProvider)(
                button_simple.as_raw(),
                UIA_InvokePatternId,
                std::ptr::null_mut(),
            ),
            E_POINTER
        );
        assert_eq!(
            (Interface::vtable(&root_simple).HostRawElementProvider)(
                root_simple.as_raw(),
                std::ptr::null_mut(),
            ),
            E_POINTER
        );
        assert_eq!(
            (Interface::vtable(&root_fragment).Navigate)(
                root_fragment.as_raw(),
                NavigateDirection_FirstChild,
                std::ptr::null_mut(),
            ),
            E_POINTER
        );
        assert_eq!(
            (Interface::vtable(&root_fr).GetFocus)(root_fr.as_raw(), std::ptr::null_mut()),
            E_POINTER
        );
    }
}

#[test]
fn closed_window_ignores_advise_events_and_failed_post_pops_queued_action() {
    // SAFETY: COM calls and DestroyWindow on the fixture's own providers and window.
    unsafe {
        let f = Fixture::new();
        let advise: IRawElementProviderAdviseEvents = f.root().cast().unwrap();
        f.shared.close();
        advise
            .AdviseEventAdded(UIA_AutomationFocusChangedEventId, std::ptr::null())
            .unwrap();
        assert_eq!(pending_action_messages(f.window), 0);
        assert!(!f.shared.take_focus_listener());

        let f = Fixture::new();
        let invoke: IInvokeProvider = f.simple(f.button).cast().unwrap();
        DestroyWindow(f.window).unwrap();
        assert_eq!(code_of(invoke.Invoke()), hresult(UIA_E_ELEMENTNOTAVAILABLE));
        assert!(
            f.shared.drain().is_empty(),
            "an action whose PostMessageW failed must not remain queued"
        );
    }
}
