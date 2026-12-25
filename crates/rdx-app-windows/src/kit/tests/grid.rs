//! The look's parts: refined card and control corner radii, raised surfaces, the selected
//! button's underline, the outline and accent buttons, the switch, radio, and type roles.

use super::*;

fn fills(ops: &[DrawOp]) -> Vec<(Rect, f32, Rgba)> {
    ops.iter()
        .filter_map(|op| match op {
            DrawOp::Fill {
                rect,
                radius,
                color,
            } => Some((*rect, *radius, *color)),
            _ => None,
        })
        .collect()
}

fn texts(ops: &[DrawOp]) -> Vec<(String, TextStyle, Rgba)> {
    ops.iter()
        .filter_map(|op| match op {
            DrawOp::Text {
                text, style, color, ..
            } => Some((text.clone(), *style, *color)),
            _ => None,
        })
        .collect()
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

fn panel(kit: &mut Kit, bounds: Rect, shape: PanelShape) {
    kit.add_panel(
        kit.root(),
        PanelSpec {
            name: String::new(),
            bounds,
            shape,
            has_shadow: true,
        },
    )
    .unwrap();
}

fn grid_sizes() -> GridSizes {
    grid().sizes
}

/// A sheet and a toast stand over the page as raised surfaces edged in ink using the refined
/// card corner radius, with no shadow and no sheen.
#[test]
fn a_sheet_and_a_toast_are_square_raised_surfaces_with_no_shadow() {
    let bounds = Rect::new(20.0, 20.0, 300.0, 120.0);
    let mut kit = kit();
    panel(&mut kit, bounds, PanelShape::Rounded(12));
    let p = kit.theme().palette;
    let radius = kit.theme().metrics.card_radius();
    assert_eq!(
        kit.draw(),
        vec![
            DrawOp::Fill {
                rect: bounds,
                radius,
                color: p.card,
            },
            DrawOp::Stroke {
                rect: bounds.inset(Metrics::HAIRLINE / 2.0),
                radius,
                width: Metrics::HAIRLINE,
                color: p.popup_border,
            },
        ]
    );
    assert_eq!(p.popup_border, grid().light.ink);
}

/// The account button at the end of the tab row shows a person and its words; while it stands
/// for the page shown it is marked as a selected tab is, by the accent's rule under ink at the
/// section's weight, and never by a fill.
#[test]
fn a_selected_subtle_button_is_marked_by_the_tabs_rule_not_a_fill() {
    let mut kit = kit();
    let bounds = Rect::new(200.0, 0.0, 160.0, 40.0);
    let mut spec = ButtonSpec::new(
        "Account",
        Content::IconText('\u{E77B}', "dana@\u{2022}\u{2022}\u{2022}.com".into()),
        bounds,
    );
    spec.tone = Tone::Subtle;
    let id = kit.add_button(kit.root(), spec).unwrap();
    let (p, s) = (kit.theme().palette, grid_sizes());
    let at_rest = kit.draw();
    assert!(fills(&at_rest).is_empty(), "subtle at rest: {at_rest:?}");
    let words: Vec<(String, Face)> = texts(&at_rest)
        .into_iter()
        .map(|(text, style, _)| (text, style.face))
        .collect();
    assert_eq!(
        words,
        [
            ("\u{E77B}".to_owned(), Face::Icons),
            ("dana@\u{2022}\u{2022}\u{2022}.com".to_owned(), Face::Ui)
        ]
    );
    kit.set_button_selected(id, true).unwrap();
    let ops = kit.draw();
    assert_eq!(
        fills(&ops),
        vec![(
            Rect::new(200.0, 40.0 - s.rule_tab, 160.0, s.rule_tab),
            0.0,
            p.accent.normal.fill
        )]
    );
    let words = texts(&ops);
    assert_eq!(
        (words[1].1.weight, words[1].2),
        (Weight::SemiBold, p.text),
        "{words:?}"
    );
    let invoked = kit
        .perform(Action::Invoke(ElementRef::control(id)))
        .unwrap();
    assert_eq!(signals(&invoked), vec![(id, Signal::Invoked)]);
}

/// A switch is a square track 40 by 22 at its control's end: the accent with a square thumb in
/// the words-on-accent colour at its end while on, and an outline with its thumb at its start
/// while off.
#[test]
fn a_switch_is_a_square_track_the_accent_while_on_with_a_square_thumb() {
    let mut kit = kit();
    let bounds = Rect::new(0.0, 0.0, 300.0, 40.0);
    let id = kit
        .add_toggle(
            kit.root(),
            ToggleSpec::new(
                "Share sound",
                Content::Text("Share sound".into()),
                ToggleRole::Switch,
                bounds,
            ),
        )
        .unwrap();
    let p = kit.theme().palette;
    let track = Rect::new(260.0, 9.0, 40.0, 22.0);
    let off = kit.draw();
    assert!(
        off.iter().any(|op| matches!(op,
            DrawOp::Stroke { rect, radius, color, .. }
                if *rect == track.inset(Metrics::HAIRLINE / 2.0)
                    && *radius == 0.0
                    && *color == p.switch_off)),
        "{off:?}"
    );
    let off_thumb = fills(&off);
    assert_eq!(off_thumb.len(), 1, "{off_thumb:?}");
    let (thumb, radius, colour) = off_thumb[0];
    assert_eq!((radius, colour), (0.0, p.switch_off));
    assert!(
        near(thumb.w, thumb.h) && thumb.x < track.x + 8.0,
        "{thumb:?}"
    );
    kit.set_toggled(id, true).unwrap();
    let on = fills(&kit.draw());
    assert_eq!(on[0], (track, 0.0, p.accent.normal.fill));
    let (thumb, radius, colour) = on[1];
    assert_eq!((radius, colour), (0.0, p.accent.normal.text));
    assert!(
        near(thumb.right(), track.right() - (track.h - thumb.h) / 2.0),
        "{thumb:?}"
    );
    assert_eq!(p.accent.normal.text, grid().light.on_accent);
}

/// A secondary button is an ink outline, one hairline wide, on no fill, using the refined
/// control corner radius.
#[test]
fn a_secondary_button_is_a_square_ink_outline_on_no_fill() {
    let mut kit = kit();
    let bounds = Rect::new(10.0, 10.0, 120.0, 40.0);
    kit.add_button(
        kit.root(),
        ButtonSpec::new("Later", Content::Text("Later".into()), bounds),
    )
    .unwrap();
    let ink = grid().light.ink;
    let radius = kit.theme().metrics.control_radius();
    let ops = kit.draw();
    assert!(fills(&ops).is_empty(), "{ops:?}");
    assert_eq!(
        ops[0],
        DrawOp::Stroke {
            rect: bounds.inset(Metrics::HAIRLINE / 2.0),
            radius,
            width: Metrics::HAIRLINE,
            color: ink,
        }
    );
}

/// Every control of a window of the app's own uses the refined desktop control radius
/// consistently across buttons, focus rings and checkboxes.
#[test]
fn every_control_has_square_corners() {
    let mut kit = kit();
    let mut accent = ButtonSpec::new(
        "Start hosting",
        Content::Text("Start hosting".into()),
        Rect::new(10.0, 10.0, 140.0, 40.0),
    );
    accent.tone = Tone::Accent;
    let button = kit.add_button(kit.root(), accent).unwrap();
    let check = ToggleSpec::new(
        "Show statistics",
        Content::Text("Show statistics".into()),
        ToggleRole::CheckBox,
        Rect::new(200.0, 10.0, 180.0, 40.0),
    );
    kit.add_toggle(kit.root(), check).unwrap();
    tab(&mut kit);
    assert_eq!(kit.focus(), Some(button));
    let r = kit.theme().metrics.control_radius();
    let ops = kit.draw();
    let unexpected: Vec<&DrawOp> = ops
        .iter()
        .filter(|op| match op {
            DrawOp::Fill { radius, .. } => (*radius - r).abs() > 0.01,
            DrawOp::Stroke { radius, .. } => {
                (*radius - r).abs() > 0.01
                    && (*radius - (r + 1.0)).abs() > 0.01
                    && (*radius - (r + 3.0)).abs() > 0.01
            }
            _ => false,
        })
        .collect();
    assert!(unexpected.is_empty(), "{unexpected:?}");
}

/// Each text role takes the Grid look's size, weight and face, and its colour.
#[test]
fn each_text_role_takes_its_grid_size_weight_face_and_colour() {
    let theme = theme();
    let (p, t) = (theme.palette, grid_sizes().type_scale);
    let title_face = if t.section.size >= 20.0 {
        Face::Display
    } else {
        Face::Ui
    };
    let roles = [
        (
            TextRole::Title,
            t.section,
            Weight::SemiBold,
            title_face,
            p.text,
        ),
        (TextRole::Body, t.body, Weight::Regular, Face::Ui, p.text),
        (
            TextRole::Secondary,
            t.meta,
            Weight::Regular,
            Face::Ui,
            p.text_secondary,
        ),
    ];
    for (role, size, weight, face, colour) in roles {
        let style = role.style(&theme.metrics);
        assert_eq!(
            (style.size, style.weight, style.face, role.color(&theme)),
            (size.size, weight, face, colour),
            "{role:?}"
        );
    }
}

/// The keyboard's ring is ink, which the inverted block is too in the light appearance: inside
/// it runs a hairline ring in the ground's colour, so the ring reads on the block and on the
/// ground alike.
#[test]
fn the_focus_ring_reads_on_the_inverted_block_as_on_the_ground() {
    let mut kit = kit();
    let bounds = Rect::new(20.0, 20.0, 140.0, 40.0);
    let mut spec = ButtonSpec::new(
        "Start hosting",
        Content::Text("Start hosting".into()),
        bounds,
    );
    spec.tone = Tone::Accent;
    kit.add_button(kit.root(), spec).unwrap();
    tab(&mut kit);
    let p = kit.theme().palette;
    let rings: Vec<(Rect, f32, Rgba)> = kit
        .draw()
        .into_iter()
        .filter_map(|op| match op {
            DrawOp::Stroke {
                rect, width, color, ..
            } => Some((rect, width, color)),
            _ => None,
        })
        .collect();
    assert!(
        rings
            .iter()
            .any(|(_, width, c)| *c == p.focus_ring && *width == Metrics::FOCUS_RING_WIDTH),
        "{rings:?}"
    );
    let inner = rings
        .iter()
        .find(|(_, _, c)| *c == p.surface)
        .expect("a ring in the ground's colour");
    assert!(
        inner.0.x < bounds.x && inner.0.right() > bounds.right(),
        "around the control"
    );
    assert!(p.surface.contrast(p.inverse) >= 3.0);
}

/// A radio toggle draws a circular outer indicator (and an inner dot while selected) and reports
/// the RadioButton automation control type instead of a square checkbox.
#[test]
fn a_radio_toggle_draws_a_circle_with_a_dot_when_selected_and_reports_radio_role() {
    let mut kit = kit();
    let mut spec = ToggleSpec::new(
        "Auto",
        Content::Text("Auto".into()),
        ToggleRole::Radio,
        Rect::new(0.0, 0.0, 160.0, 32.0),
    );
    spec.on = true;
    let id = kit.add_toggle(kit.root(), spec).unwrap();
    let tree = kit.flush().snapshot;
    let element = tree.get(ElementRef::control(id)).unwrap();
    assert_eq!(element.control_type, ControlType::RadioButton);
    let circle_fills = fills(&kit.draw());
    assert_eq!(circle_fills.len(), 2, "outer circle + inner dot");
    let (outer, outer_r, _) = circle_fills[0];
    let (dot, dot_r, _) = circle_fills[1];
    assert!(near(outer_r, outer.w / 2.0), "{outer:?} r={outer_r}");
    assert!(near(dot_r, dot.w / 2.0), "{dot:?} r={dot_r}");
    assert!(
        dot.w < outer.w && dot.x > outer.x,
        "dot centered inside outer"
    );
}
