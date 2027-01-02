//! Static text, panels, the status content, and what a screen reader says of an element's
//! place among its kind.

use super::*;
fn text_spec(text: &str) -> TextSpec {
    TextSpec {
        text: text.into(),
        role: TextRole::Body,
        align: Align::Start,
        wrap: false,
        bounds: Rect::new(10.0, 200.0, 200.0, 20.0),
    }
}

fn panel_spec(name: &str, x: f32) -> PanelSpec {
    PanelSpec {
        name: name.into(),
        bounds: Rect::new(x, 10.0, 100.0, 36.0),
        shape: PanelShape::Pill,
        has_shadow: true,
    }
}

#[test]
fn a_text_is_read_as_its_words_and_is_neither_focused_nor_pointed_at() {
    let mut kit = kit();
    let before = button(&mut kit, "Before", 10.0);
    let text = kit.add_text(kit.root(), text_spec("Hello there")).unwrap();
    let after = button(&mut kit, "After", 100.0);

    let data = element(&mut kit, ElementRef::control(text));
    assert_eq!(data.control_type, ControlType::Text);
    assert_eq!(data.name, "Hello there");
    assert!(!data.focusable);
    assert_eq!(data.patterns, Patterns::default());

    // Tab goes from one button to the next, past the text.
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(before));
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(after));

    // The pointer goes through it to nothing, and does not focus it.
    let over = centre(&mut kit, ElementRef::control(text));
    assert!(click(&mut kit, over).is_empty());
    assert_eq!(kit.focus(), Some(after));
}

#[test]
fn changing_a_text_changes_what_is_read_and_raises_the_name_change() {
    let mut kit = kit();
    let text = kit.add_text(kit.root(), text_spec("One")).unwrap();
    kit.flush();
    kit.set_text(text, "Two").unwrap();
    let flush = kit.flush();
    assert!(flush.repaint);
    assert_eq!(
        flush.automation,
        [AutomationEvent::PropertyChanged {
            element: ElementRef::control(text),
            property: Property::Name,
            old: PropertyValue::Text("One".into()),
            new: PropertyValue::Text("Two".into()),
        }]
    );
    assert_eq!(kit.set_text(kit.root(), "x"), Err(KitError::BadParent));
}

#[test]
fn a_wrapping_text_draws_a_paragraph_and_a_plain_one_a_line() {
    let mut kit = kit();
    let mut wrapped = text_spec("A long sentence that goes on");
    wrapped.wrap = true;
    kit.add_text(kit.root(), wrapped).unwrap();
    assert!(matches!(
        kit.draw().as_slice(),
        [DrawOp::Paragraph { text, .. }] if text == "A long sentence that goes on"
    ));
    let mut kit = self::kit();
    kit.add_text(kit.root(), text_spec("Short")).unwrap();
    assert!(matches!(kit.draw().as_slice(), [DrawOp::Text { text, .. }] if text == "Short"));
}

#[test]
fn a_panel_paints_its_surface_before_what_it_holds_and_a_subtree_paints_only_itself() {
    let mut kit = kit();
    let near = kit.add_panel(kit.root(), panel_spec("Near", 10.0)).unwrap();
    let far = kit.add_panel(kit.root(), panel_spec("Far", 200.0)).unwrap();
    let inside = ButtonSpec::new(
        "Go",
        Content::Text("Go".into()),
        Rect::new(14.0, 14.0, 28.0, 28.0),
    );
    kit.add_button(near, inside).unwrap();

    let ops = kit.draw_subtree(near);
    assert!(
        matches!(ops.last(), Some(DrawOp::Text { text, .. }) if text == "Go"),
        "the button paints last: {ops:?}"
    );
    let surface = ops
        .iter()
        .position(|op| matches!(op, DrawOp::Stroke { .. }))
        .expect("the panel's edge");
    assert!(surface < ops.len() - 1, "the edge is under the button");
    let in_near = |op: &DrawOp| match op {
        DrawOp::Fill { rect, .. } | DrawOp::Stroke { rect, .. } | DrawOp::Text { rect, .. } => {
            rect.x < 150.0
        }
        _ => true,
    };
    assert!(ops.iter().all(in_near), "nothing of the far panel: {ops:?}");

    let whole = kit.draw();
    assert!(whole.len() > ops.len());
    assert_eq!(kit.draw_subtree(far).len(), whole.len() - ops.len());
}

#[test]
fn a_panel_with_no_shadow_draws_none_and_high_contrast_draws_none() {
    let mut kit = kit();
    let mut flat = panel_spec("Flat", 10.0);
    flat.has_shadow = false;
    kit.add_panel(kit.root(), flat).unwrap();
    let bounds = panel_spec("", 10.0).bounds;
    // A shadow is whatever is drawn beyond the panel's own bounds.
    let beyond = |ops: Vec<DrawOp>| {
        ops.into_iter()
            .filter(|op| match op {
                DrawOp::Fill { rect, .. } => {
                    rect.x < bounds.x
                        || rect.y < bounds.y
                        || rect.right() > bounds.right()
                        || rect.bottom() > bounds.bottom()
                }
                _ => false,
            })
            .count()
    };
    assert_eq!(beyond(kit.draw()), 0, "nothing beyond the panel");

    let mut shadowed = self::kit();
    shadowed
        .add_panel(shadowed.root(), panel_spec("Raised", 10.0))
        .unwrap();
    assert!(beyond(shadowed.draw()) > 0, "a shadow around the panel");

    let mut contrast = self::kit();
    let mut colors = light();
    colors.high_contrast = Some(HighContrastColors {
        window: Rgba::BLACK,
        window_text: Rgba::WHITE,
        gray_text: Rgba::rgb(128, 128, 128),
        highlight: Rgba::rgb(0, 255, 255),
        highlight_text: Rgba::BLACK,
        button_face: Rgba::BLACK,
        button_text: Rgba::WHITE,
    });
    contrast.set_theme(Theme::resolve(&colors, Variant::AlwaysDark));
    contrast
        .add_panel(contrast.root(), panel_spec("Plain", 10.0))
        .unwrap();
    let ops = contrast.draw();
    assert!(
        ops.iter()
            .all(|op| !matches!(op, DrawOp::Fill { color, .. } if color.a < 255)),
        "a high-contrast panel is opaque, with no shadow: {ops:?}"
    );
}

#[test]
fn a_status_content_draws_its_dot_in_its_colour_and_its_word_after_it() {
    let amber = Rgba::rgb(0xFF, 0x9F, 0x0A);
    let mut kit = kit();
    let spec = ButtonSpec::new(
        "Connection path",
        Content::Status {
            text: "Relayed".into(),
            dot: amber,
        },
        Rect::new(10.0, 10.0, 90.0, 28.0),
    );
    kit.add_button(kit.root(), spec).unwrap();
    let ops = kit.draw();
    let dot = ops
        .iter()
        .find_map(|op| match op {
            DrawOp::Fill {
                rect,
                radius,
                color,
            } if *color == amber => Some((*rect, *radius)),
            _ => None,
        })
        .expect("the dot");
    assert_eq!(dot.0.w, dot.0.h);
    assert_eq!(dot.1, dot.0.w / 2.0, "a circle");
    let word = ops
        .iter()
        .find_map(|op| match op {
            DrawOp::Text {
                rect, text, align, ..
            } => Some((*rect, text.clone(), *align)),
            _ => None,
        })
        .expect("the word");
    assert_eq!(word.1, "Relayed");
    assert_eq!(word.2, Align::Start);
    assert!(word.0.x >= dot.0.right(), "the word starts after the dot");
    assert!(word.0.right() <= 100.0, "and stays in the button");
}

#[test]
fn a_panels_buttons_know_their_place_among_their_kind() {
    let mut kit = kit();
    let panel = kit.add_panel(kit.root(), panel_spec("Pill", 10.0)).unwrap();
    let spec = |name: &str, x: f32| {
        ButtonSpec::new(
            name,
            Content::Text(name.into()),
            Rect::new(x, 12.0, 28.0, 28.0),
        )
    };
    let first = kit.add_button(panel, spec("One", 12.0)).unwrap();
    kit.add_text(panel, text_spec("A note between them"))
        .unwrap();
    let second = kit.add_button(panel, spec("Two", 44.0)).unwrap();
    assert_eq!(
        element(&mut kit, ElementRef::control(first)).position,
        Some((1, 2))
    );
    assert_eq!(
        element(&mut kit, ElementRef::control(second)).position,
        Some((2, 2)),
        "a text between two buttons is not counted"
    );

    // A control that is none of these has no place to say.
    let alone = button(&mut kit, "Alone", 300.0);
    assert_eq!(element(&mut kit, ElementRef::control(alone)).position, None);
}

#[test]
fn a_row_content_starts_its_text_at_a_margin_where_a_text_is_centred() {
    let mut kit = kit();
    let spec = ButtonSpec::new(
        "Send Clipboard",
        Content::Row("Send Clipboard".into()),
        Rect::new(10.0, 10.0, 200.0, 28.0),
    );
    kit.add_button(kit.root(), spec).unwrap();
    let word = kit
        .draw()
        .into_iter()
        .find_map(|op| match op {
            DrawOp::Text {
                rect, text, align, ..
            } => Some((rect, text, align)),
            _ => None,
        })
        .expect("the words");
    assert_eq!(word.1, "Send Clipboard");
    assert_eq!(word.2, Align::Start);
    assert_eq!(word.0.x, 10.0 + Metrics::GAP_GROUP);
    assert_eq!(word.0.w, 200.0 - 2.0 * Metrics::GAP_GROUP);
}

#[test]
fn a_warning_text_is_amber_except_in_high_contrast_where_only_the_systems_colours_are_used() {
    let mut warning = text_spec("●");
    warning.role = TextRole::Warning;
    let mut kit = kit();
    kit.add_text(kit.root(), warning.clone()).unwrap();
    assert!(matches!(
        kit.draw().as_slice(),
        [DrawOp::Text { color, .. }] if *color == AMBER
    ));

    let mut colors = light();
    colors.high_contrast = Some(HighContrastColors {
        window: Rgba::BLACK,
        window_text: Rgba::WHITE,
        gray_text: Rgba::rgb(128, 128, 128),
        highlight: Rgba::rgb(0, 255, 255),
        highlight_text: Rgba::BLACK,
        button_face: Rgba::BLACK,
        button_text: Rgba::WHITE,
    });
    let mut contrast = self::kit();
    contrast.set_theme(Theme::resolve(&colors, Variant::AlwaysDark));
    contrast.add_text(contrast.root(), warning).unwrap();
    assert!(matches!(
        contrast.draw().as_slice(),
        [DrawOp::Text { color, .. }] if *color == Rgba::WHITE
    ));
}

/// A control a window parks out of reach with no room draws nothing, not even its outline as a
/// dot; what a group holds is still drawn.
#[test]
fn a_control_with_no_room_draws_nothing() {
    let mut kit = kit();
    let parked = Rect::new(40.0, 40.0, 0.0, 0.0);
    kit.add_button(
        kit.root(),
        ButtonSpec::new("Paste", Content::Text("Paste".into()), parked),
    )
    .unwrap();
    assert_eq!(kit.draw(), vec![]);
    let group = kit.add_group(kit.root(), "", parked).unwrap();
    kit.add_text(group, text_spec("Held")).unwrap();
    assert!(matches!(kit.draw().as_slice(), [DrawOp::Text { text, .. }] if text == "Held"));
}

#[test]
fn flush_short_circuits_when_clean_and_reuses_snapshot() {
    let mut kit = kit();
    let _ = button(&mut kit, "Go", 10.0);
    let first = kit.flush();
    assert!(first.repaint);
    let second = kit.flush();
    assert!(!second.repaint);
    assert!(second.automation.is_empty());
    assert!(std::sync::Arc::ptr_eq(&first.snapshot, &second.snapshot));
}

#[test]
fn draw_subtree_includes_hint_only_for_the_subtree_holding_the_hinted_control() {
    let mut kit = kit();
    let near = kit.add_panel(kit.root(), panel_spec("Near", 10.0)).unwrap();
    let far = kit.add_panel(kit.root(), panel_spec("Far", 200.0)).unwrap();
    let locked = kit
        .add_button(
            near,
            ButtonSpec::new(
                "Locked",
                Content::Text("Locked".into()),
                Rect::new(14.0, 14.0, 60.0, 28.0),
            ),
        )
        .unwrap();
    kit.set_enabled(locked, false).unwrap();
    kit.set_hint(locked, Some("Unavailable".into())).unwrap();
    let over = centre(&mut kit, ElementRef::control(locked));
    kit.pointer(PointerEvent::Move(over));

    assert!(kit
        .draw_subtree(near)
        .iter()
        .any(|op| matches!(op, DrawOp::Paragraph { text, .. } if text == "Unavailable")));
    assert!(kit.subtree_hint_rect(near).is_some());
    assert!(!kit
        .draw_subtree(far)
        .iter()
        .any(|op| matches!(op, DrawOp::Paragraph { text, .. } if text == "Unavailable")));
    assert!(kit.subtree_hint_rect(far).is_none());
}
