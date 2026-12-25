//! Following the system: light and dark, any accent, high contrast and the text size.

use super::*;
use crate::kit::theme::ButtonColors;

fn accents() -> Vec<Rgba> {
    let mut accents = vec![SystemAppearance::DEFAULT_ACCENT];
    for r in [0u8, 90, 128, 180, 255] {
        for g in [0u8, 90, 128, 180, 255] {
            for b in [0u8, 90, 128, 180, 255] {
                accents.push(Rgba::rgb(r, g, b));
            }
        }
    }
    accents
}

fn appearance(scheme: Scheme, accent: Rgba) -> SystemAppearance {
    SystemAppearance {
        scheme,
        accent,
        ..light()
    }
}

fn opaque_states(colors: &ButtonColors) -> [(&'static str, Rgba, Rgba); 3] {
    [
        ("normal", colors.normal.fill, colors.normal.text),
        ("hover", colors.hover.fill, colors.hover.text),
        ("pressed", colors.pressed.fill, colors.pressed.text),
    ]
}

#[test]
fn text_is_readable_on_every_control_in_light_and_dark_for_any_accent() {
    for scheme in [Scheme::Light, Scheme::Dark] {
        for accent in accents() {
            let theme = Theme::resolve(&appearance(scheme, accent), Variant::FollowSystem);
            let p = &theme.palette;
            for (set, colors) in [("standard", &p.standard), ("accent", &p.accent)] {
                for (state, fill, text) in opaque_states(colors) {
                    // A control stands on the content layer, through which its fill shows.
                    let fill = fill.over(p.layer);
                    assert!(
                        text.contrast(fill) >= 4.5,
                        "{set} {state} text on {scheme:?} with accent {accent:?}: {}",
                        text.contrast(fill)
                    );
                }
            }
            for (state, colors) in [
                ("normal", p.subtle.normal),
                ("hover", p.subtle.hover),
                ("pressed", p.subtle.pressed),
            ] {
                let fill = colors.fill.over(p.surface);
                assert!(
                    colors.text.contrast(fill) >= 4.5,
                    "subtle {state} on {scheme:?}"
                );
            }
            assert!(
                p.danger.hover.text.contrast(p.danger.hover.fill) >= 4.5,
                "danger hover on {scheme:?}"
            );
            assert!(
                p.text.contrast(p.surface) >= 4.5 && p.text_secondary.contrast(p.surface) >= 4.5
            );
            assert!(
                p.selected.text.contrast(p.selected.fill) >= 4.5,
                "a selected row on {scheme:?}"
            );
        }
    }
}

#[test]
fn the_focus_ring_can_be_seen_against_the_surface_for_any_accent() {
    for scheme in [Scheme::Light, Scheme::Dark] {
        for accent in accents() {
            let theme = Theme::resolve(&appearance(scheme, accent), Variant::FollowSystem);
            assert!(
                theme.palette.focus_ring.contrast(theme.palette.surface) >= 3.0,
                "{scheme:?} {accent:?}"
            );
        }
    }
}

#[test]
fn the_accent_is_rdx_orange_whatever_accent_the_system_has() {
    for scheme in [Scheme::Light, Scheme::Dark] {
        for accent in accents() {
            for variant in [Variant::FollowSystem, Variant::AlwaysDark] {
                let theme = Theme::resolve(&appearance(scheme, accent), variant);
                assert_eq!(
                    theme.palette.accent.normal.fill,
                    grid().colors(scheme).accent,
                    "{scheme:?} {variant:?} with system accent {accent:?}"
                );
            }
        }
    }
}

/// The session's chrome over the picture keeps the Fluent glass it had: dark whatever the
/// system says, and not the Grid look of the app's own windows.
#[test]
fn the_pill_is_dark_glass_whatever_the_system_says() {
    let light = appearance(Scheme::Light, SystemAppearance::DEFAULT_ACCENT);
    let dark = appearance(Scheme::Dark, SystemAppearance::DEFAULT_ACCENT);
    let pill = Theme::resolve(&light, Variant::AlwaysDark).palette;
    assert_eq!(pill, Theme::resolve(&dark, Variant::AlwaysDark).palette);
    assert_eq!(pill.surface, Rgba::rgb(0x20, 0x20, 0x20));
    assert_eq!(
        pill.card,
        Rgba::WHITE.with_alpha(0x10),
        "a card over video is glass"
    );
    assert_ne!(pill, Theme::resolve(&dark, Variant::FollowSystem).palette);
}

/// A window of the app's own draws every role from the Grid look: ink on the ground, rows
/// parted by the hairline, secondary buttons outlined in ink on no fill, the accent only on
/// the primary button (with its words on it), the selected tab's rule, a switch that is on and
/// a link, a status's mark in the state's colour, the inverted block, and selection as a quiet
/// background with no edge.
#[test]
fn a_window_of_the_apps_own_draws_the_grid_look() {
    for scheme in [Scheme::Light, Scheme::Dark] {
        let c = *grid().colors(scheme);
        let p = Theme::resolve(
            &appearance(scheme, SystemAppearance::DEFAULT_ACCENT),
            Variant::FollowSystem,
        )
        .palette;
        let roles = [
            ("surface", p.surface, c.ground),
            ("layer", p.layer, c.ground),
            ("card", p.card, c.card),
            ("hairline", p.card_border, c.line),
            ("heavy rule", p.rule, c.ink),
            ("text", p.text, c.ink),
            ("secondary", p.text_secondary, c.ink2),
            ("caption", p.text_tertiary, c.muted),
            ("button", p.standard.normal.fill, Rgba::TRANSPARENT),
            ("button edge", p.standard.normal.border, c.ink),
            ("button words", p.standard.normal.text, c.ink),
            ("button under the pointer", p.standard.hover.fill, c.hover),
            ("primary", p.accent.normal.fill, c.accent),
            ("primary words", p.accent.normal.text, c.on_accent),
            ("tab rule", p.indicator, c.accent),
            ("field", p.field, c.card),
            ("field edge", p.field_border, c.line_strong),
            ("popup edge", p.popup_border, c.ink),
            ("focus ring", p.focus_ring, c.ink),
            ("selected", p.selected.fill, c.sunk),
            ("ready", p.status_ready, c.live),
            ("busy", p.status_busy, c.progress),
            ("attention", p.status_attention, c.warning),
            ("away", p.status_away, c.idle),
            ("refused", p.status_failure, c.failure),
            ("failure words", p.failure, c.failure),
            ("hosting words", p.live_text, c.live_text),
            ("link", p.link, c.accent_text),
            ("screen outline", p.bezel, c.line_strong),
            ("picture well", p.picture, c.sunk),
            ("inverted block", p.inverse, c.inverse),
            ("its words", p.on_inverse, c.on_inverse),
            ("its quiet words", p.on_inverse_muted, c.on_inverse_muted),
            ("live on it", p.live_on_inverse, c.live_on_inverse),
            ("placeholder", p.placeholder, c.skeleton),
            (
                "placeholder on the inverted block",
                p.placeholder_on_inverse,
                c.skeleton_on_inverse,
            ),
            ("subtle", p.subtle.normal.fill, Rgba::TRANSPARENT),
            ("subtle under the pointer", p.subtle.hover.fill, c.hover),
        ];
        for (role, drawn, look) in roles {
            assert_eq!(drawn, look, "{role} in {scheme:?}");
        }
        assert_eq!(
            p.selected.border,
            Rgba::TRANSPARENT,
            "no edge marks the selection"
        );
        for quiet in [
            p.selected.fill,
            p.subtle.hover.fill,
            p.standard.hover.fill,
            p.switch_off,
            p.track,
            p.card_hover,
        ] {
            assert_ne!(quiet, c.accent, "the accent marks only what it is kept for");
        }
        assert!(
            p.switch_off.contrast(c.ground) >= 3.0,
            "an off switch keeps 3 to 1 against the ground in {scheme:?}: {}",
            p.switch_off.contrast(c.ground)
        );
    }
}

/// Behind the title bar and its tabs the ground is a tint over the Acrylic: the words on it
/// keep 4.5 to 1 over the darkest and the lightest desktop.
#[test]
fn the_ground_over_the_acrylic_keeps_its_words_readable_over_any_desktop() {
    for scheme in [Scheme::Light, Scheme::Dark] {
        let p = Theme::resolve(
            &appearance(scheme, SystemAppearance::DEFAULT_ACCENT),
            Variant::FollowSystem,
        )
        .palette;
        assert!(p.layer_glass.a < 255, "the desktop shows through");
        for desktop in [Rgba::BLACK, Rgba::WHITE] {
            let tint = p.layer_glass.over(desktop);
            assert!(p.text.contrast(tint) >= 4.5, "{scheme:?} over {desktop:?}");
        }
    }
}

#[test]
fn a_window_of_the_apps_own_rounds_as_the_look_does_and_the_session_as_before() {
    let sizes = grid().sizes;
    let window = Theme::resolve(&light(), Variant::FollowSystem).metrics;
    assert_eq!(
        (window.card_radius(), window.control_radius()),
        (sizes.card_radius, sizes.control_radius)
    );
    assert_eq!(window.grid(), Some(sizes));
    let session = Theme::resolve(&light(), Variant::AlwaysDark).metrics;
    assert_eq!(
        (session.card_radius(), session.control_radius()),
        (8.0, 4.0)
    );
    assert_eq!(session.grid(), None);
}

fn high_contrast() -> HighContrastColors {
    HighContrastColors {
        window: Rgba::BLACK,
        window_text: Rgba::WHITE,
        gray_text: Rgba::rgb(0x3F, 0xF2, 0x3F),
        highlight: Rgba::rgb(0x1A, 0xEB, 0xFF),
        highlight_text: Rgba::BLACK,
        button_face: Rgba::BLACK,
        button_text: Rgba::WHITE,
    }
}

#[test]
fn high_contrast_uses_only_the_systems_colours_and_never_the_accent() {
    let colors = high_contrast();
    let allowed = [
        colors.window,
        colors.window_text,
        colors.gray_text,
        colors.highlight,
        colors.highlight_text,
        colors.button_face,
        colors.button_text,
    ];
    let appearance = SystemAppearance {
        high_contrast: Some(colors),
        accent: Rgba::rgb(200, 30, 30),
        ..light()
    };
    let theme = Theme::resolve(&appearance, Variant::AlwaysDark);
    assert!(theme.is_high_contrast);
    let p = theme.palette;
    let mut used = vec![
        p.surface,
        p.text,
        p.text_secondary,
        p.popup_border,
        p.focus_ring,
        p.track,
    ];
    for set in [p.standard, p.accent, p.subtle, p.danger] {
        for s in [set.normal, set.hover, set.pressed, set.disabled] {
            used.extend([s.fill, s.border, s.text]);
        }
    }
    used.extend([p.selected.fill, p.selected.border, p.selected.text]);
    for colour in used {
        assert!(
            allowed.contains(&colour),
            "{colour:?} is not one of the system's"
        );
    }
}

#[test]
fn high_contrast_marks_hover_and_disabled_by_the_systems_pairs() {
    let c = high_contrast();
    let p = Theme::resolve(
        &SystemAppearance {
            high_contrast: Some(c),
            ..light()
        },
        Variant::FollowSystem,
    )
    .palette;
    assert_eq!(
        (p.standard.hover.fill, p.standard.hover.text),
        (c.highlight, c.highlight_text)
    );
    assert_eq!(p.standard.disabled.text, c.gray_text);
    assert!(p.standard.normal.text.contrast(p.standard.normal.fill) >= 7.0);
    assert_ne!(
        p.standard.normal.fill, p.standard.hover.fill,
        "hover is visible"
    );
}

#[test]
fn the_text_size_setting_scales_text_and_the_icons_with_it() {
    let at = |percent| {
        Theme::resolve(
            &SystemAppearance {
                text_scale_percent: percent,
                ..light()
            },
            Variant::FollowSystem,
        )
    };
    let t = grid().sizes.type_scale;
    assert_eq!(at(100).metrics.body_size(), t.body.size);
    assert_eq!(at(100).metrics.secondary_size(), t.meta.size);
    assert_eq!(at(100).metrics.label_size(), t.label.size);
    assert_eq!(at(200).metrics.body_size(), 2.0 * t.body.size);
    assert_eq!(at(200).metrics.display_size(), 2.0 * t.page_title.size);
    assert_eq!(at(200).metrics.icon_size(), 32.0);
}

#[test]
fn the_chrome_over_a_session_is_compact_and_the_apps_own_windows_are_not() {
    let appearance = light();
    let over_video = Theme::resolve(&appearance, Variant::AlwaysDark).metrics;
    let window = Theme::resolve(&appearance, Variant::FollowSystem).metrics;
    assert_eq!(
        (over_video.body_size(), over_video.control_height()),
        (13.0, 28.0)
    );
    let grid = grid().sizes;
    assert_eq!(
        (window.body_size(), window.control_height()),
        (grid.type_scale.body.size, grid.control_height)
    );
}

#[test]
fn a_larger_text_size_is_drawn_larger() {
    let mut big = Kit::new(
        Theme::resolve(
            &SystemAppearance {
                text_scale_percent: 200,
                ..light()
            },
            Variant::FollowSystem,
        ),
        Scale::IDENTITY,
        Rect::new(0.0, 0.0, 400.0, 300.0),
    );
    button(&mut big, "Go", 10.0);
    let size = |kit: &Kit| {
        kit.draw()
            .into_iter()
            .find_map(|op| match op {
                DrawOp::Text { style, .. } => Some(style.size),
                _ => None,
            })
            .unwrap()
    };
    let mut small = kit();
    button(&mut small, "Go", 10.0);
    let body = grid().sizes.type_scale.body.size;
    assert_eq!((size(&small), size(&big)), (body, 2.0 * body));
}

fn high_contrast_white() -> HighContrastColors {
    HighContrastColors {
        window: Rgba::WHITE,
        window_text: Rgba::BLACK,
        gray_text: Rgba::rgb(0x60, 0x00, 0x00),
        highlight: Rgba::rgb(0x37, 0x00, 0x6E),
        highlight_text: Rgba::WHITE,
        button_face: Rgba::WHITE,
        button_text: Rgba::BLACK,
    }
}

#[test]
fn high_contrast_controls_keep_readable_contrast_across_states() {
    for (name, hc) in [
        ("hc-black", high_contrast()),
        ("hc-white", high_contrast_white()),
    ] {
        for variant in [Variant::FollowSystem, Variant::AlwaysDark] {
            let appearance = SystemAppearance {
                high_contrast: Some(hc),
                ..light()
            };
            let theme = Theme::resolve(&appearance, variant);
            let surface = theme.palette.surface;
            let make_kit = || {
                let mut k = Kit::new(theme, Scale::IDENTITY, Rect::new(0.0, 0.0, 400.0, 300.0));
                k.window_focus(true);
                k
            };

            // CheckBox label stays readable (>= 4.5:1) across normal, hover, pressed, disabled.
            let mut k = make_kit();
            let check = k
                .add_toggle(
                    k.root(),
                    ToggleSpec::new(
                        "Show statistics",
                        Content::Text("Show statistics".into()),
                        ToggleRole::CheckBox,
                        Rect::new(10.0, 10.0, 200.0, 28.0),
                    ),
                )
                .unwrap();
            let at = centre(&mut k, ElementRef::control(check));
            for state in ["normal", "hover", "pressed", "disabled"] {
                match state {
                    "normal" => {}
                    "hover" => {
                        k.pointer(PointerEvent::Move(at));
                    }
                    "pressed" => {
                        k.pointer(PointerEvent::Down(at));
                    }
                    "disabled" => {
                        k.set_enabled(check, false).unwrap();
                    }
                    _ => unreachable!(),
                }
                let label_color = k
                    .draw()
                    .into_iter()
                    .find_map(|op| match op {
                        DrawOp::Text { text, color, .. } if text == "Show statistics" => {
                            Some(color)
                        }
                        _ => None,
                    })
                    .expect("checkbox label drawn");
                assert!(
                    label_color.contrast(surface) >= 4.5,
                    "{name} {variant:?} checkbox {state}: {} ({label_color:?} on {surface:?})",
                    label_color.contrast(surface)
                );
            }

            // Switch track & thumb stay >= 3:1 across on/off and normal/hover/pressed/disabled.
            for on in [false, true] {
                let mut k = make_kit();
                let sw = k
                    .add_toggle(
                        k.root(),
                        ToggleSpec::new(
                            "Share sound",
                            Content::Text("Share sound".into()),
                            ToggleRole::Switch,
                            Rect::new(10.0, 10.0, 240.0, 32.0),
                        ),
                    )
                    .unwrap();
                k.set_toggled(sw, on).unwrap();
                let at = centre(&mut k, ElementRef::control(sw));
                for state in ["normal", "hover", "pressed", "disabled"] {
                    match state {
                        "normal" => {}
                        "hover" => {
                            k.pointer(PointerEvent::Move(at));
                        }
                        "pressed" => {
                            k.pointer(PointerEvent::Down(at));
                        }
                        "disabled" => {
                            k.set_enabled(sw, false).unwrap();
                        }
                        _ => unreachable!(),
                    }
                    let ops = k.draw();
                    let fills: Vec<Rgba> = ops
                        .iter()
                        .filter_map(|op| match op {
                            DrawOp::Fill { color, .. } => Some(*color),
                            _ => None,
                        })
                        .collect();
                    let strokes: Vec<Rgba> = ops
                        .iter()
                        .filter_map(|op| match op {
                            DrawOp::Stroke { color, .. } => Some(*color),
                            _ => None,
                        })
                        .collect();
                    if on {
                        assert_eq!(fills.len(), 2, "{name} {variant:?} switch on {state}");
                        let (track_fill, thumb) = (fills[0], fills[1]);
                        let outline_contrast = strokes
                            .first()
                            .map_or(track_fill.contrast(surface), |s| s.contrast(surface));
                        assert!(
                            outline_contrast >= 3.0,
                            "{name} {variant:?} switch on {state} track vs surface: {outline_contrast}"
                        );
                        assert!(
                            thumb.contrast(track_fill) >= 3.0,
                            "{name} {variant:?} switch on {state} thumb vs track: {}",
                            thumb.contrast(track_fill)
                        );
                    } else {
                        let track_bg = if fills.len() >= 2 { fills[0] } else { surface };
                        let thumb = *fills.last().expect("off switch thumb");
                        let track_vis = if fills.len() >= 2 {
                            fills[0].contrast(surface)
                        } else {
                            strokes[0].contrast(surface)
                        };
                        assert!(
                            track_vis >= 3.0,
                            "{name} {variant:?} switch off {state} track vs surface: {track_vis}"
                        );
                        assert!(
                            thumb.contrast(track_bg) >= 3.0,
                            "{name} {variant:?} switch off {state} thumb vs track: {}",
                            thumb.contrast(track_bg)
                        );
                    }
                }
            }

            // Slider track and knob stay >= 3:1 across normal, hover, pressed, disabled.
            let mut k = make_kit();
            let s = slider(&mut k);
            let at = centre(&mut k, ElementRef::control(s));
            for state in ["normal", "hover", "pressed", "disabled"] {
                match state {
                    "normal" => {}
                    "hover" => {
                        k.pointer(PointerEvent::Move(at));
                    }
                    "pressed" => {
                        k.pointer(PointerEvent::Down(at));
                    }
                    "disabled" => {
                        k.set_enabled(s, false).unwrap();
                    }
                    _ => unreachable!(),
                }
                let fills: Vec<Rgba> = k
                    .draw()
                    .into_iter()
                    .filter_map(|op| match op {
                        DrawOp::Fill { color, .. } => Some(color),
                        _ => None,
                    })
                    .collect();
                assert!(!fills.is_empty());
                for color in fills {
                    assert!(
                        color.contrast(surface) >= 3.0,
                        "{name} {variant:?} slider {state}: {} ({color:?} on {surface:?})",
                        color.contrast(surface)
                    );
                }
            }
        }
    }
}

#[test]
fn a_disabled_grid_slider_draws_opaque_track_and_thumb() {
    for scheme in [Scheme::Light, Scheme::Dark] {
        let theme = Theme::resolve(
            &appearance(scheme, SystemAppearance::DEFAULT_ACCENT),
            Variant::FollowSystem,
        );
        let mut k = Kit::new(theme, Scale::IDENTITY, Rect::new(0.0, 0.0, 400.0, 300.0));
        let id = slider(&mut k);
        k.set_enabled(id, false).unwrap();
        let fills: Vec<Rgba> = k
            .draw()
            .into_iter()
            .filter_map(|op| match op {
                DrawOp::Fill { color, .. } => Some(color),
                _ => None,
            })
            .collect();
        assert_eq!(
            fills.len(),
            3,
            "track, outer knob, inner knob on {scheme:?}"
        );
        for color in fills {
            assert!(
                color.a > 0,
                "disabled Grid slider on {scheme:?} must not draw transparent fill: {color:?}"
            );
        }
    }
}
