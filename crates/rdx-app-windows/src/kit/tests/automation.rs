//! The automation tree: its shape, what each element answers, which pattern each kind
//! of control owes, the events a change raises, and what a gone element answers.

use super::*;

struct Ui {
    kit: Kit,
    button: ControlId,
    check: ControlId,
    slider: ControlId,
}

fn ui() -> Ui {
    let mut kit = kit_at(144);
    kit.window_focus(true);
    kit.set_name(kit.root(), "RDX").unwrap();
    let button = button(&mut kit, "Connect", 10.0);
    let spec = ToggleSpec::new(
        "Show statistics",
        Content::Text("Show statistics".into()),
        ToggleRole::CheckBox,
        Rect::new(10.0, 50.0, 120.0, 28.0),
    );
    let check = kit.add_toggle(kit.root(), spec).unwrap();
    let slider = slider(&mut kit);
    Ui {
        kit,
        button,
        check,
        slider,
    }
}

fn el(id: ControlId) -> ElementRef {
    ElementRef::control(id)
}

#[test]
fn the_tree_navigates_by_parent_first_last_next_and_previous() {
    let mut ui = ui();
    let tree = ui.kit.flush().snapshot;
    let root = tree.root();
    let top = [ui.button, ui.check, ui.slider].map(el);
    assert_eq!(tree.parent(root), None);
    assert_eq!(tree.first_child(root), Some(top[0]));
    assert_eq!(tree.last_child(root), Some(top[2]));
    for pair in top.windows(2) {
        assert_eq!(tree.next_sibling(pair[0]), Some(pair[1]));
        assert_eq!(tree.previous_sibling(pair[1]), Some(pair[0]));
    }
    assert_eq!(tree.previous_sibling(top[0]), None);
    assert_eq!(tree.next_sibling(top[2]), None);
    assert!(top.iter().all(|t| tree.parent(*t) == Some(root)));
    assert_eq!(tree.first_child(top[0]), None, "a button is a leaf");
}

#[test]
fn each_kind_of_control_answers_with_its_type_name_and_the_patterns_it_owes() {
    let mut ui = ui();
    let tree = ui.kit.flush().snapshot;
    let get = |id| tree.get(el(id)).unwrap();

    let button = get(ui.button);
    assert_eq!(
        (button.control_type, button.name.as_str()),
        (ControlType::Button, "Connect")
    );
    assert!(button.patterns.invoke && button.focusable && button.enabled);
    assert_eq!(button.patterns.toggle, None);

    let check = get(ui.check);
    assert_eq!(check.control_type, ControlType::CheckBox);
    assert_eq!(check.patterns.toggle, Some(ToggleState::Off));
    assert!(!check.patterns.invoke);

    let slider = get(ui.slider);
    assert_eq!(slider.control_type, ControlType::Slider);
    assert_eq!(
        slider.patterns.range_value,
        Some(RangeState {
            value: 50.0,
            min: 0.0,
            max: 100.0,
            small_change: 5.0,
            large_change: 20.0
        })
    );
}

#[test]
fn bounds_are_in_pixels_at_the_windows_scale() {
    let mut ui = ui();
    // 10, 10, 80 by 28 DIPs at 150 percent.
    assert_eq!(
        element(&mut ui.kit, el(ui.button)).bounds,
        PxRect {
            left: 15,
            top: 15,
            right: 135,
            bottom: 57
        }
    );
}

#[test]
fn the_element_at_a_point_is_the_deepest_one() {
    let mut ui = ui();
    let slider_at = centre(&mut ui.kit, el(ui.slider));
    assert_eq!(ui.kit.flush().snapshot.element_at(slider_at), el(ui.slider));
    let nowhere = PxPoint { x: 5000, y: 5000 };
    assert_eq!(
        ui.kit.flush().snapshot.element_at(nowhere),
        ui.kit.snapshot().root()
    );
}

#[test]
fn a_gone_control_is_gone_from_the_tree_and_every_action_on_it_says_so() {
    let mut ui = ui();
    let before = ui.kit.flush().snapshot;
    ui.kit.remove(ui.button).unwrap();
    let after = ui.kit.flush().snapshot;
    assert!(after.get(el(ui.button)).is_none());
    assert_eq!(
        after.check(&Action::Invoke(el(ui.button))),
        Err(ActionError::Unavailable)
    );
    assert_eq!(
        ui.kit.perform(Action::Invoke(el(ui.button))),
        Err(ActionError::Unavailable)
    );
    assert!(
        before.get(el(ui.button)).is_some(),
        "a provider holding the old snapshot is why the answer must come from the new"
    );
    let again = button(&mut ui.kit, "Connect", 10.0);
    assert_ne!(again, ui.button, "an id is never reused");
}

#[test]
fn each_pattern_acts_on_the_control_it_belongs_to_and_refuses_the_others() {
    let mut ui = ui();
    let ok = |kit: &mut Kit, action| kit.perform(action).map(|e| signals(&e));
    assert_eq!(
        ok(&mut ui.kit, Action::Invoke(el(ui.button))),
        Ok(vec![(ui.button, Signal::Invoked)])
    );
    assert_eq!(
        ok(&mut ui.kit, Action::Toggle(el(ui.check))),
        Ok(vec![(ui.check, Signal::Toggled(true))])
    );
    assert_eq!(
        ok(&mut ui.kit, Action::SetValue(el(ui.slider), 80.0)),
        Ok(vec![(ui.slider, Signal::ValueChanged(80.0))])
    );
    assert_eq!(ok(&mut ui.kit, Action::SetFocus(el(ui.check))), Ok(vec![]));
    assert_eq!(ui.kit.focus(), Some(ui.check));

    assert_eq!(
        ok(&mut ui.kit, Action::Toggle(el(ui.button))),
        Err(ActionError::NotSupported)
    );
    assert_eq!(
        ok(&mut ui.kit, Action::Invoke(el(ui.slider))),
        Err(ActionError::NotSupported)
    );
    assert_eq!(
        ok(&mut ui.kit, Action::SetValue(el(ui.slider), 101.0)),
        Err(ActionError::InvalidArgument)
    );
}

fn events(kit: &mut Kit, change: impl FnOnce(&mut Kit)) -> Vec<AutomationEvent> {
    kit.flush();
    change(kit);
    kit.flush().automation
}

fn changed(
    element: ElementRef,
    property: Property,
    old: PropertyValue,
    new: PropertyValue,
) -> AutomationEvent {
    AutomationEvent::PropertyChanged {
        element,
        property,
        old,
        new,
    }
}

#[test]
fn nothing_changing_raises_nothing() {
    let mut ui = ui();
    assert_eq!(events(&mut ui.kit, |_| {}), vec![]);
    assert_eq!(events(&mut ui.kit, |_| {}), vec![]);
}

#[test]
fn moving_focus_raises_a_focus_event_for_the_new_element() {
    let mut ui = ui();
    assert_eq!(
        events(&mut ui.kit, tab),
        vec![AutomationEvent::FocusChanged(el(ui.button))]
    );
    assert_eq!(
        events(&mut ui.kit, tab),
        vec![AutomationEvent::FocusChanged(el(ui.check))]
    );
}

#[test]
fn a_toggle_flipping_raises_a_state_change_with_both_values() {
    let mut ui = ui();
    let at = centre(&mut ui.kit, el(ui.check));
    let raised = events(&mut ui.kit, |k| {
        click(k, at);
    });
    assert_eq!(
        raised,
        vec![
            changed(
                el(ui.check),
                Property::ToggleState,
                PropertyValue::Int(0),
                PropertyValue::Int(1)
            ),
            AutomationEvent::FocusChanged(el(ui.check)),
        ]
    );
}

#[test]
fn a_slider_moving_raises_a_value_change() {
    let mut ui = ui();
    let slider = ui.slider;
    let raised = events(&mut ui.kit, |k| {
        k.perform(Action::SetValue(el(slider), 75.0)).unwrap();
    });
    assert_eq!(
        raised,
        vec![changed(
            el(slider),
            Property::RangeValue,
            PropertyValue::Float(50.0),
            PropertyValue::Float(75.0)
        )]
    );
}

#[test]
fn enabling_and_renaming_raise_property_changes() {
    let mut ui = ui();
    let button = ui.button;
    let raised = events(&mut ui.kit, |k| {
        k.set_enabled(button, false).unwrap();
        k.set_name(button, "Connecting").unwrap();
    });
    assert_eq!(
        raised,
        vec![
            changed(
                el(button),
                Property::Name,
                PropertyValue::Text("Connect".into()),
                PropertyValue::Text("Connecting".into())
            ),
            changed(
                el(button),
                Property::IsEnabled,
                PropertyValue::Bool(true),
                PropertyValue::Bool(false)
            ),
        ]
    );
}

#[test]
fn invoking_raises_the_invoked_event() {
    let mut ui = ui();
    let button = ui.button;
    let raised = events(&mut ui.kit, |k| {
        k.perform(Action::Invoke(el(button))).unwrap();
    });
    assert_eq!(raised, vec![AutomationEvent::Invoked(el(button))]);
}

#[test]
fn adding_and_removing_a_control_raise_structure_changes_on_its_parent() {
    let mut ui = ui();
    let root = ui.kit.root();
    let mut added = None;
    let raised = events(&mut ui.kit, |k| added = Some(button(k, "Extra", 200.0)));
    let added = added.unwrap();
    assert_eq!(
        raised,
        vec![AutomationEvent::Structure {
            parent: el(root),
            child: el(added),
            change: StructureChange::ChildAdded
        }]
    );
    let raised = events(&mut ui.kit, |k| k.remove(added).unwrap());
    assert_eq!(
        raised,
        vec![AutomationEvent::Structure {
            parent: el(root),
            child: el(added),
            change: StructureChange::ChildRemoved
        }]
    );
}

#[test]
fn removing_a_group_raises_one_structure_change_not_one_per_child() {
    let mut ui = ui();
    let root = ui.kit.root();
    let group = ui
        .kit
        .add_group(root, "Actions", Rect::new(10.0, 100.0, 200.0, 40.0))
        .unwrap();
    for (name, x) in [("Copy", 10.0), ("Paste", 100.0)] {
        let spec = ButtonSpec::new(
            name,
            Content::Text(name.into()),
            Rect::new(x, 100.0, 80.0, 28.0),
        );
        ui.kit.add_button(group, spec).unwrap();
    }
    let raised = events(&mut ui.kit, |k| k.remove(group).unwrap());
    assert_eq!(
        raised,
        vec![AutomationEvent::Structure {
            parent: el(root),
            child: el(group),
            change: StructureChange::ChildRemoved
        }]
    );
}

fn root_focus(kit: &Kit) -> AutomationEvent {
    AutomationEvent::FocusChanged(el(kit.root()))
}

#[test]
fn a_window_taking_the_keyboard_with_no_control_focused_is_told_as_the_focus_once() {
    let mut kit = kit_at(96);
    button(&mut kit, "Connect", 10.0);
    kit.flush();
    kit.window_focus(true);
    assert_eq!(kit.flush().automation, vec![root_focus(&kit)]);
    assert_eq!(
        kit.flush().automation,
        vec![],
        "told once, not on every flush"
    );
}

#[test]
fn a_window_without_the_keyboard_is_never_told_as_the_focus() {
    let mut kit = kit_at(96);
    button(&mut kit, "Connect", 10.0);
    kit.flush();
    kit.clear_focus();
    assert_eq!(kit.flush().automation, vec![]);
}

#[test]
fn focus_leaving_the_controls_while_the_window_keeps_the_keyboard_tells_the_window() {
    let mut kit = kit_at(96);
    let button = button(&mut kit, "Connect", 10.0);
    kit.window_focus(true);
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(button));
    kit.flush();
    kit.clear_focus();
    assert_eq!(kit.flush().automation, vec![root_focus(&kit)]);
    assert_eq!(kit.flush().automation, vec![]);
}

#[test]
fn a_focused_control_going_away_hands_focus_to_the_window() {
    let mut kit = kit_at(96);
    let button = button(&mut kit, "Connect", 10.0);
    kit.window_focus(true);
    tab(&mut kit);
    kit.flush();
    kit.remove(button).unwrap();
    assert_eq!(kit.flush().automation.last(), Some(&root_focus(&kit)));
}

#[test]
fn a_control_taking_focus_raises_only_its_own_event() {
    let mut kit = kit_at(96);
    let button = button(&mut kit, "Connect", 10.0);
    kit.window_focus(true);
    kit.flush();
    tab(&mut kit);
    assert_eq!(
        kit.flush().automation,
        vec![AutomationEvent::FocusChanged(el(button))]
    );
}

#[test]
fn reactivating_with_a_remembered_control_raises_no_window_event() {
    let mut kit = kit_at(96);
    let button = button(&mut kit, "Connect", 10.0);
    kit.window_focus(true);
    tab(&mut kit);
    kit.window_focus(false);
    kit.flush();
    kit.window_focus(true);
    let raised = kit.flush().automation;
    assert!(
        !raised.contains(&root_focus(&kit)),
        "the remembered control is the focus: {raised:?}"
    );
    assert_eq!(kit.focus(), Some(button));
}

#[test]
fn losing_the_keyboard_and_getting_it_back_with_nothing_focused_tells_the_window_again() {
    let mut kit = kit_at(96);
    button(&mut kit, "Connect", 10.0);
    kit.window_focus(true);
    kit.flush();
    kit.window_focus(false);
    assert_eq!(kit.flush().automation, vec![]);
    kit.window_focus(true);
    assert_eq!(kit.flush().automation, vec![root_focus(&kit)]);
}

#[test]
fn a_client_that_starts_listening_is_told_where_the_focus_is() {
    let mut kit = kit_at(96);
    let button = button(&mut kit, "Connect", 10.0);
    kit.flush();
    assert_eq!(kit.told_focus(), None, "no keyboard, no focus to tell");
    kit.window_focus(true);
    kit.flush();
    assert_eq!(kit.told_focus(), Some(el(kit.root())));
    tab(&mut kit);
    kit.flush();
    assert_eq!(kit.told_focus(), Some(el(button)));
    kit.window_focus(false);
    kit.flush();
    assert_eq!(kit.told_focus(), None);
}
