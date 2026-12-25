//! Tab order, and focus passing into and out of the kit.

use super::*;

/// A button, a slider, then a toggle: the order a form has.
fn form() -> (Kit, [ControlId; 3]) {
    let mut kit = kit();
    let first = button(&mut kit, "Connect", 10.0);
    let middle = slider(&mut kit);
    let last = toggle(&mut kit, "Swap", 10.0);
    (kit, [first, middle, last])
}

fn focus_after_each_tab(kit: &mut Kit, count: usize) -> Vec<Option<ControlId>> {
    (0..count)
        .map(|_| {
            tab(kit);
            kit.focus()
        })
        .collect()
}

#[test]
fn tab_walks_the_controls_in_tree_order_and_wraps() {
    let (mut kit, [first, middle, last]) = form();
    let order = focus_after_each_tab(&mut kit, 4);
    assert_eq!(
        order,
        vec![Some(first), Some(middle), Some(last), Some(first)]
    );
}

#[test]
fn shift_tab_walks_it_backwards() {
    let (mut kit, [first, middle, last]) = form();
    shift_tab(&mut kit);
    assert_eq!(kit.focus(), Some(last), "from nowhere it starts at the end");
    shift_tab(&mut kit);
    assert_eq!(kit.focus(), Some(middle));
    shift_tab(&mut kit);
    assert_eq!(kit.focus(), Some(first));
}

#[test]
fn the_kit_keeps_its_place_while_the_window_is_inactive_and_returns_to_it() {
    let (mut kit, [_, middle, _]) = form();
    tab(&mut kit);
    tab(&mut kit);
    kit.window_focus(false);
    assert_eq!(
        kit.flush().snapshot.focus(),
        None,
        "automation sees no focus in an inactive window"
    );
    assert!(!kit.key(KeyEvent::down(Key::Enter)).handled);
    kit.window_focus(true);
    assert_eq!(kit.focus(), Some(middle));
    assert_eq!(
        kit.flush().snapshot.focus(),
        Some(ElementRef::control(middle))
    );
}

#[test]
fn with_the_exit_policy_tab_past_the_end_hands_focus_on() {
    let (mut kit, [first, _, last]) = form();
    kit.set_tab_policy(TabPolicy::Exit);
    shift_tab(&mut kit);
    assert_eq!(kit.focus(), Some(last));
    let past = kit.key(KeyEvent::down(Key::Tab));
    assert_eq!(past.events, vec![KitEvent::FocusLeft { forward: true }]);
    assert_eq!(kit.focus(), None);
    let before = kit.key(KeyEvent::down(Key::Tab).with_shift());
    assert_eq!(
        kit.focus(),
        Some(last),
        "Shift+Tab from nowhere comes back in at the end"
    );
    assert_eq!(before.events, vec![]);
    let back = kit.enter(true);
    assert_eq!((kit.focus(), back), (Some(first), vec![]));
}

#[test]
fn entering_a_kit_with_nothing_to_focus_hands_focus_straight_on() {
    let mut kit = kit();
    assert_eq!(kit.enter(true), vec![KitEvent::FocusLeft { forward: true }]);
    assert_eq!(
        kit.enter(false),
        vec![KitEvent::FocusLeft { forward: false }]
    );
}

#[test]
fn a_disabled_control_is_not_a_tab_stop() {
    let (mut kit, [first, middle, last]) = form();
    kit.set_enabled(middle, false).unwrap();
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(first));
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(last));
}

#[test]
fn removing_a_control_ends_a_press_on_it() {
    let mut kit = kit();
    let id = button(&mut kit, "Go", 10.0);
    let at = centre(&mut kit, ElementRef::control(id));
    kit.pointer(PointerEvent::Down(at));
    kit.take_host_actions();
    kit.remove(id).unwrap();
    assert_eq!(kit.take_host_actions(), vec![HostAction::Capture(false)]);
    assert_eq!(signals(&kit.pointer(PointerEvent::Up(at))), vec![]);
}

#[test]
fn the_root_cannot_be_removed_and_a_button_holds_nothing() {
    let mut kit = kit();
    assert_eq!(kit.remove(kit.root()), Err(KitError::Root));
    let id = button(&mut kit, "Go", 10.0);
    let child = ButtonSpec::new("In", Content::Text("In".into()), Rect::default());
    assert_eq!(kit.add_button(id, child), Err(KitError::BadParent));
}

#[test]
fn clearing_focus_takes_the_ring_and_the_focus_away_but_not_the_windows_keyboard() {
    let mut kit = kit();
    let first = button(&mut kit, "First", 10.0);
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(first));
    assert!(has_focus_ring(&kit));

    kit.clear_focus();
    assert_eq!(kit.focus(), None);
    assert!(!has_focus_ring(&kit));
    assert_eq!(kit.flush().snapshot.focus(), None);
    // The window still has the keyboard: Tab starts from the first control again.
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(first));
}
