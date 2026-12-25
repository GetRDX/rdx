//! The state machines of the controls: the pointer path and the keyboard path of each, and
//! what a disabled control does with either.

use super::*;

fn only(kit: &mut Kit, name: &str) -> (ControlId, PxPoint) {
    let id = button(kit, name, 10.0);
    let at = centre(kit, ElementRef::control(id));
    (id, at)
}

#[test]
fn a_button_is_drawn_for_each_state_it_is_in() {
    let mut kit = kit();
    let (_, at) = only(&mut kit, "Go");
    let colors = kit.theme().palette.standard;
    assert_eq!(first_fill(&kit), colors.normal.fill);
    kit.pointer(PointerEvent::Move(at));
    assert_eq!(first_fill(&kit), colors.hover.fill);
    kit.pointer(PointerEvent::Down(at));
    assert_eq!(first_fill(&kit), colors.pressed.fill);
    kit.pointer(PointerEvent::Leave);
    kit.pointer(PointerEvent::CaptureLost);
    assert_eq!(first_fill(&kit), colors.normal.fill);
}

#[test]
fn a_button_is_invoked_by_a_release_on_it_and_not_by_a_release_off_it() {
    let mut kit = kit();
    let (id, at) = only(&mut kit, "Go");
    assert_eq!(signals(&click(&mut kit, at)), vec![(id, Signal::Invoked)]);

    let away = PxPoint {
        x: at.x + 200,
        y: at.y,
    };
    kit.pointer(PointerEvent::Down(at));
    kit.pointer(PointerEvent::Move(away));
    assert_eq!(
        first_fill(&kit),
        kit.theme().palette.standard.normal.fill,
        "dragged off, it shows released"
    );
    kit.pointer(PointerEvent::Move(at));
    assert_eq!(
        first_fill(&kit),
        kit.theme().palette.standard.pressed.fill,
        "dragged back, pressed again"
    );
    kit.pointer(PointerEvent::Move(away));
    assert_eq!(signals(&kit.pointer(PointerEvent::Up(away))), vec![]);
}

#[test]
fn a_press_takes_the_pointer_and_gives_it_back() {
    let mut kit = kit();
    let (_, at) = only(&mut kit, "Go");
    kit.pointer(PointerEvent::Down(at));
    kit.pointer(PointerEvent::Up(at));
    assert_eq!(
        kit.take_host_actions(),
        vec![HostAction::Capture(true), HostAction::Capture(false)]
    );
}

#[test]
fn losing_the_capture_ends_a_press_without_invoking() {
    let mut kit = kit();
    let (_, at) = only(&mut kit, "Go");
    kit.pointer(PointerEvent::Down(at));
    assert_eq!(signals(&kit.pointer(PointerEvent::CaptureLost)), vec![]);
    assert_eq!(
        signals(&kit.pointer(PointerEvent::Up(at))),
        vec![],
        "nothing is left to release"
    );
}

#[test]
fn return_invokes_on_key_down_and_space_on_key_up() {
    let mut kit = kit();
    let (id, _) = only(&mut kit, "Go");
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(id));

    let enter = kit.key(KeyEvent::down(Key::Enter));
    assert!(enter.handled);
    assert_eq!(signals(&enter.events), vec![(id, Signal::Invoked)]);
    let held = kit.key(KeyEvent {
        is_repeat: true,
        ..KeyEvent::down(Key::Enter)
    });
    assert_eq!(
        signals(&held.events),
        vec![],
        "a held key does not invoke again"
    );

    let space_down = kit.key(KeyEvent::down(Key::Space));
    assert_eq!(signals(&space_down.events), vec![]);
    assert_eq!(first_fill(&kit), kit.theme().palette.standard.pressed.fill);
    let space_up = kit.key(KeyEvent::up(Key::Space));
    assert_eq!(signals(&space_up.events), vec![(id, Signal::Invoked)]);
}

#[test]
fn space_held_while_focus_moves_away_invokes_nothing() {
    let mut kit = kit();
    let (first, _) = only(&mut kit, "Go");
    let second = button(&mut kit, "Stop", 100.0);
    tab(&mut kit);
    kit.key(KeyEvent::down(Key::Space));
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(second));
    let up = kit.key(KeyEvent::up(Key::Space));
    assert_eq!(signals(&up.events), vec![]);
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(first));
    assert_eq!(
        first_fill(&kit),
        kit.theme().palette.standard.normal.fill,
        "it did not stay pressed"
    );
}

#[test]
fn a_focus_ring_follows_the_keyboard_and_not_the_pointer() {
    let mut kit = kit();
    let (_, at) = only(&mut kit, "Go");
    click(&mut kit, at);
    assert!(!has_focus_ring(&kit), "a click focuses without a ring");
    tab(&mut kit);
    tab(&mut kit);
    assert!(has_focus_ring(&kit), "Tab brings the ring");
    kit.window_focus(false);
    assert!(
        !has_focus_ring(&kit),
        "a window without the keyboard has no ring"
    );
    kit.window_focus(true);
    assert!(has_focus_ring(&kit), "and has it back with the keyboard");
}

#[test]
fn a_disabled_control_takes_neither_pointer_nor_key_nor_focus() {
    let mut kit = kit();
    let (id, at) = only(&mut kit, "Go");
    kit.set_enabled(id, false).unwrap();
    assert_eq!(first_fill(&kit), kit.theme().palette.standard.disabled.fill);
    kit.pointer(PointerEvent::Move(at));
    assert_eq!(
        first_fill(&kit),
        kit.theme().palette.standard.disabled.fill,
        "no hover"
    );
    assert_eq!(signals(&click(&mut kit, at)), vec![]);
    assert_eq!(kit.focus(), None, "a click does not focus it");
    tab(&mut kit);
    assert_eq!(kit.focus(), None, "Tab goes past it");
    assert_eq!(
        kit.perform(Action::Invoke(ElementRef::control(id))),
        Err(ActionError::NotEnabled)
    );
}

#[test]
fn disabling_the_focused_control_takes_focus_from_it() {
    let mut kit = kit();
    let (id, _) = only(&mut kit, "Go");
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(id));
    kit.set_enabled(id, false).unwrap();
    assert_eq!(kit.focus(), None);
    assert!(!has_focus_ring(&kit));
}

#[test]
fn a_toggle_flips_by_pointer_and_by_key_and_says_which_way() {
    let mut kit = kit();
    let id = toggle(&mut kit, "Swap", 10.0);
    let at = centre(&mut kit, ElementRef::control(id));
    assert_eq!(
        signals(&click(&mut kit, at)),
        vec![(id, Signal::Toggled(true))]
    );
    tab(&mut kit);
    let enter = kit.key(KeyEvent::down(Key::Enter));
    assert_eq!(signals(&enter.events), vec![(id, Signal::Toggled(false))]);
    kit.key(KeyEvent::down(Key::Space));
    let space = kit.key(KeyEvent::up(Key::Space));
    assert_eq!(signals(&space.events), vec![(id, Signal::Toggled(true))]);
}

#[test]
fn a_toggle_set_by_the_application_says_nothing_to_it() {
    let mut kit = kit();
    let id = toggle(&mut kit, "Swap", 10.0);
    kit.set_toggled(id, true).unwrap();
    let el = ElementRef::control(id);
    assert_eq!(element(&mut kit, el).patterns.toggle, Some(ToggleState::On));
    let at = centre(&mut kit, el);
    assert_eq!(
        signals(&click(&mut kit, at)),
        vec![(id, Signal::Toggled(false))],
        "the click flips what was set"
    );
}

/// The accent marks only the primary button, links, the selected tab's rule and a switch that
/// is on: a toggle button that is chosen shows as selected, a quiet background under ink.
#[test]
fn an_on_toggle_button_is_drawn_selected_not_with_the_accent() {
    let mut kit = kit();
    let id = toggle(&mut kit, "Swap", 10.0);
    assert_eq!(first_fill(&kit), kit.theme().palette.standard.normal.fill);
    kit.set_toggled(id, true).unwrap();
    let p = kit.theme().palette;
    assert_eq!(first_fill(&kit), p.selected.fill);
    let text = kit.draw().into_iter().find_map(|op| match op {
        DrawOp::Text { color, .. } => Some(color),
        _ => None,
    });
    assert_eq!(text, Some(p.selected.text));
}

/// The accent is never drawn as light: an accent button is one flat fill, with no sheen,
/// no rim and nothing outside its bounds.
#[test]
fn an_accent_button_is_a_flat_fill_with_no_light_around_it() {
    let mut kit = kit();
    let mut spec = ButtonSpec::new(
        "Go",
        Content::Text("Go".into()),
        Rect::new(10.0, 10.0, 80.0, 32.0),
    );
    spec.tone = Tone::Accent;
    let id = kit.add_button(kit.root(), spec).unwrap();
    let bounds = Rect::new(10.0, 10.0, 80.0, 32.0);
    let ops = kit.draw();
    assert!(
        !ops.iter().any(|op| matches!(op, DrawOp::Gradient { .. })),
        "no sheen: {ops:?}"
    );
    let fills: Vec<Rect> = ops
        .iter()
        .filter_map(|op| match op {
            DrawOp::Fill { rect, .. } => Some(*rect),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        vec![bounds],
        "one fill, the button's own, for {id:?}"
    );
}

fn slider_kit() -> (Kit, ControlId) {
    let mut kit = kit();
    let id = slider(&mut kit);
    tab(&mut kit);
    (kit, id)
}

#[test]
fn a_slider_steps_pages_and_goes_to_its_ends_by_key() {
    let (mut kit, id) = slider_kit();
    let value = |keys: Key, kit: &mut Kit| signals(&press(kit, keys).events);
    assert_eq!(
        value(Key::Right, &mut kit),
        vec![(id, Signal::ValueChanged(55.0))]
    );
    assert_eq!(
        value(Key::Down, &mut kit),
        vec![(id, Signal::ValueChanged(50.0))]
    );
    assert_eq!(
        value(Key::PageUp, &mut kit),
        vec![(id, Signal::ValueChanged(70.0))]
    );
    assert_eq!(
        value(Key::Home, &mut kit),
        vec![(id, Signal::ValueChanged(0.0))]
    );
    assert_eq!(value(Key::Left, &mut kit), vec![], "the end holds");
    assert_eq!(
        value(Key::End, &mut kit),
        vec![(id, Signal::ValueChanged(100.0))]
    );
    assert_eq!(value(Key::Up, &mut kit), vec![]);
}

#[test]
fn a_slider_follows_the_pointer_while_dragged_and_snaps_to_its_step() {
    let (mut kit, id) = slider_kit();
    let el = ElementRef::control(id);
    let b = element(&mut kit, el).bounds;
    let y = (b.top + b.bottom) / 2;
    let at = |fraction: f32| PxPoint {
        x: b.left + ((b.right - b.left) as f32 * fraction) as i32,
        y,
    };
    kit.pointer(PointerEvent::Down(at(0.0)));
    let moved = kit.pointer(PointerEvent::Move(at(0.4)));
    let Some((_, Signal::ValueChanged(v))) = signals(&moved).last().copied() else {
        panic!("a drag changes the value, got {moved:?}");
    };
    assert_eq!(v % 5.0, 0.0, "{v} is on the 5 grid");
    assert!((20.0..=50.0).contains(&v), "{v}");
    let far = kit.pointer(PointerEvent::Move(PxPoint {
        x: b.right + 500,
        y: b.bottom + 500,
    }));
    assert_eq!(
        signals(&far),
        vec![(id, Signal::ValueChanged(100.0))],
        "a drag off the control still follows it"
    );
    kit.pointer(PointerEvent::Up(at(1.0)));
}

#[test]
fn a_disabled_slider_keeps_its_value() {
    let (mut kit, id) = slider_kit();
    kit.set_enabled(id, false).unwrap();
    let at = centre(&mut kit, ElementRef::control(id));
    assert_eq!(signals(&click(&mut kit, at)), vec![]);
    let target = ElementRef::control(id);
    assert_eq!(
        kit.perform(Action::SetValue(target, 10.0)),
        Err(ActionError::NotEnabled)
    );
    assert_eq!(
        element(&mut kit, target)
            .patterns
            .range_value
            .unwrap()
            .value,
        50.0
    );
}

/// A control that is off shows its hint beside the pointer while the pointer is over it, a
/// screen reader reads the hint as help text, and the hint goes when the pointer leaves.
#[test]
fn a_hint_shows_over_a_control_that_is_off_and_goes_when_the_pointer_leaves() {
    let mut kit = kit();
    let locked = button(&mut kit, "Stream an app", 10.0);
    kit.set_enabled(locked, false).unwrap();
    kit.set_hint(locked, Some("Premium only".into())).unwrap();
    let hint_drawn = |kit: &Kit| {
        kit.draw()
            .iter()
            .any(|op| matches!(op, DrawOp::Paragraph { text, .. } if text == "Premium only"))
    };
    assert!(!hint_drawn(&kit));
    assert_eq!(
        element(&mut kit, ElementRef::control(locked)).help,
        "Premium only"
    );

    let over = centre(&mut kit, ElementRef::control(locked));
    assert!(kit.pointer(PointerEvent::Move(over)).is_empty());
    assert!(hint_drawn(&kit));

    kit.pointer(PointerEvent::Leave);
    assert!(!hint_drawn(&kit));
    // A control without a hint shows none.
    let plain = button(&mut kit, "Plain", 200.0);
    let over = centre(&mut kit, ElementRef::control(plain));
    kit.pointer(PointerEvent::Move(over));
    assert!(!kit
        .draw()
        .iter()
        .any(|op| matches!(op, DrawOp::Paragraph { text, .. } if text == "Premium only")));

    // A text with a hint shows it too, though a text takes no pointer otherwise.
    let label = kit
        .add_text(
            kit.root(),
            TextSpec {
                text: "Premium only".into(),
                role: TextRole::Secondary,
                align: Align::End,
                wrap: false,
                bounds: Rect::new(300.0, 10.0, 100.0, 28.0),
            },
        )
        .unwrap();
    kit.set_hint(label, Some("Comes with a plan.".into()))
        .unwrap();
    let over = centre(&mut kit, ElementRef::control(label));
    assert!(kit.pointer(PointerEvent::Move(over)).is_empty());
    assert!(kit
        .draw()
        .iter()
        .any(|op| matches!(op, DrawOp::Paragraph { text, .. } if text == "Comes with a plan.")));
}

#[test]
fn disabling_a_captured_control_releases_capture_and_stops_dragging() {
    let mut kit = kit();
    let (id, at) = only(&mut kit, "Go");
    let other = button(&mut kit, "Stop", 120.0);
    let other_at = centre(&mut kit, ElementRef::control(other));

    kit.pointer(PointerEvent::Down(at));
    assert_eq!(kit.take_host_actions(), vec![HostAction::Capture(true)]);
    kit.set_enabled(id, false).unwrap();
    assert_eq!(kit.take_host_actions(), vec![HostAction::Capture(false)]);

    kit.pointer(PointerEvent::Move(other_at));
    assert!(
        kit.draw()
            .iter()
            .any(|op| matches!(op, DrawOp::Fill { color, .. } if *color == kit.theme().palette.standard.hover.fill)),
        "hovering another control resumes once capture is released"
    );
    assert_eq!(signals(&kit.pointer(PointerEvent::Up(at))), vec![]);
    assert_eq!(kit.take_host_actions(), vec![]);

    let (mut sk, sid) = slider_kit();
    let bounds = element(&mut sk, ElementRef::control(sid)).bounds;
    let y = (bounds.top + bounds.bottom) / 2;
    let left = PxPoint { x: bounds.left, y };
    let right = PxPoint { x: bounds.right, y };

    sk.pointer(PointerEvent::Down(left));
    assert_eq!(sk.take_host_actions(), vec![HostAction::Capture(true)]);
    sk.set_enabled(sid, false).unwrap();
    assert_eq!(sk.take_host_actions(), vec![HostAction::Capture(false)]);
    assert_eq!(signals(&sk.pointer(PointerEvent::Move(right))), vec![]);
    assert_eq!(
        element(&mut sk, ElementRef::control(sid))
            .patterns
            .range_value
            .unwrap()
            .value,
        0.0
    );

    sk.set_enabled(sid, true).unwrap();
    assert_eq!(
        signals(&sk.pointer(PointerEvent::Move(right))),
        vec![],
        "re-enabling does not resume a stale drag"
    );
}

/// Level meter, standalone status dot, and badged icon buttons render strictly from `Theme::palette`
/// tokens (no raw colors) and read-only meter/dot controls stay out of the keyboard focus ring.
#[test]
fn meter_status_dot_and_icon_badge_use_theme_palette_tokens_and_skip_focus() {
    let mut kit = kit();
    let palette = kit.theme().palette;

    let meter_id = kit
        .add_meter(
            kit.root(),
            MeterSpec {
                name: "Microphone, 40%".into(),
                value: 40,
                max: 100,
                bounds: Rect::new(10.0, 10.0, 120.0, 14.0),
                enabled: true,
            },
        )
        .unwrap();
    let dot_id = kit
        .add_status_dot(
            kit.root(),
            DotSpec {
                name: "Microphone active".into(),
                tone: BadgeTone::Live,
                bounds: Rect::new(140.0, 10.0, 12.0, 12.0),
            },
        )
        .unwrap();
    let btn_id = kit
        .add_button(
            kit.root(),
            ButtonSpec::new(
                "Microphone",
                Content::IconBadge {
                    glyph: '\u{E720}',
                    badge: BadgeTone::Warning,
                },
                Rect::new(160.0, 10.0, 28.0, 28.0),
            ),
        )
        .unwrap();

    // Tab skips the read-only meter and status dot and lands straight on the button.
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(btn_id));
    assert_ne!(kit.focus(), Some(meter_id));
    assert_ne!(kit.focus(), Some(dot_id));

    let fill_colors = |k: &Kit| -> Vec<Rgba> {
        k.draw()
            .into_iter()
            .filter_map(|op| match op {
                DrawOp::Fill { color, .. } => Some(color),
                _ => None,
            })
            .collect()
    };

    // At 40% enabled: track + status_ready fill, Live dot = status_failure, Warning badge = status_attention.
    let colors = fill_colors(&kit);
    assert!(colors.contains(&palette.track));
    assert!(colors.contains(&palette.status_ready));
    assert!(colors.contains(&palette.status_failure));
    assert!(colors.contains(&palette.status_attention));

    // At 75%: switches fill to status_attention; at 95%: switches to status_failure.
    kit.set_meter_value(meter_id, 75).unwrap();
    let mid = fill_colors(&kit);
    assert!(!mid.contains(&palette.status_ready));
    assert!(mid.contains(&palette.status_attention));

    kit.set_meter_value(meter_id, 95).unwrap();
    assert!(fill_colors(&kit).contains(&palette.status_failure));

    // Disabled meter draws muted track only (no active fill bar).
    kit.set_enabled(meter_id, false).unwrap();
    let disabled = fill_colors(&kit);
    assert!(disabled.contains(&palette.standard.disabled.text));
}
