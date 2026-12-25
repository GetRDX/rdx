//! The resolver's decision tables, through its public API. Expected colours come from `look`
//! itself (the palette, the token table, each token's system role and the status bindings),
//! never from the resolver.

use super::*;
use crate::look::{self, STATUS_BINDINGS};

/// Microsoft's published Windows 11 "Aquatic" contrast theme (docs-only values, not read from
/// a machine): a dark forced-colours sample.
const AQUATIC: SystemColours = SystemColours {
    window: 0x202020,
    window_text: 0xFFFFFF,
    hot_light: 0x75E9FC,
    gray_text: 0xA6A6A6,
    highlight: 0x8EE3F0,
    highlight_text: 0x263B50,
};

/// Microsoft's published Windows 11 "Desert" contrast theme (docs-only values), the light
/// counterpart of `AQUATIC`.
const DESERT: SystemColours = SystemColours {
    window: 0xFFFAEF,
    window_text: 0x3D3D3D,
    hot_light: 0x1C5E75,
    gray_text: 0x676767,
    highlight: 0x903909,
    highlight_text: 0xFFF5E3,
};

fn choices(theme: Theme) -> Choices {
    Choices {
        theme,
        app_text_size: TextSize::default(),
        toolkit_dark: false,
    }
}

fn increased() -> Signals {
    Signals {
        increased_contrast: Some(true),
        ..Signals::default()
    }
}

fn forced(colours: SystemColours) -> Signals {
    Signals {
        forced_colours: Some(true),
        system_colours: Some(colours),
        ..Signals::default()
    }
}

fn theme_for(dark: bool) -> Theme {
    if dark {
        Theme::Dark
    } else {
        Theme::Light
    }
}

/// The in-app text size at `percent`, reached by the control's own steps.
fn size(percent: u16) -> TextSize {
    let mut size = TextSize::default();
    while size.percent() < percent {
        size = size.larger();
    }
    size
}

/// The ways a window can be asked to draw, with the sample system colours for Forced.
fn contexts() -> Vec<(Mode, Signals, Option<SystemColours>)> {
    vec![
        (Mode::Normal, Signals::default(), None),
        (Mode::Increased, increased(), None),
        (Mode::Forced, forced(AQUATIC), Some(AQUATIC)),
        (Mode::Forced, forced(DESERT), Some(DESERT)),
    ]
}

/// What a token resolves to in a mode, by `look`'s own mapping.
fn expected_colour(
    token: &ColourToken,
    palette: &Palette,
    mode: Mode,
    system: Option<SystemColours>,
) -> u32 {
    match (mode, system) {
        (Mode::Normal, _) => token.value,
        (Mode::Increased, _) => token.high_contrast.in_palette(palette),
        (Mode::Forced, Some(system)) => system.colour(token.high_contrast),
        (Mode::Forced, None) => unreachable!("a Forced context carries colours"),
    }
}

fn token_named(palette: &Palette, name: &str) -> ColourToken {
    look::colour_tokens(palette)
        .into_iter()
        .find(|token| token.name == name)
        .unwrap_or_else(|| panic!("look has no colour token {name}"))
}

fn luminance(rgb: u32) -> f64 {
    let linear = |c: u32| {
        let c = f64::from(c & 0xFF) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb >> 16) + 0.7152 * linear(rgb >> 8) + 0.0722 * linear(rgb)
}

fn contrast(a: u32, b: u32) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Each role reads the Win32 colour it is named for (`GetSysColor`'s COLOR_WINDOW and the
/// rest), so a swapped field would paint every forced-colours token in the wrong colour.
#[test]
fn system_colours_answer_each_role_from_its_own_field() {
    let colours = SystemColours {
        window: 1,
        window_text: 2,
        hot_light: 3,
        gray_text: 4,
        highlight: 5,
        highlight_text: 6,
    };
    let table = [
        (SystemColour::Canvas, 1),
        (SystemColour::CanvasText, 2),
        (SystemColour::LinkText, 3),
        (SystemColour::GrayText, 4),
        (SystemColour::Highlight, 5),
        (SystemColour::HighlightText, 6),
    ];
    for (role, field) in table {
        assert_eq!(colours.colour(role), field, "{role:?}");
    }
}

/// Every token, in both appearances: Normal keeps the token's own value, Increased takes our
/// palette's colour for its role, Forced the system's. Opacity is always the token's own.
#[test]
fn every_token_follows_its_mode_in_both_appearances() {
    for dark in [false, true] {
        let palette = look::palette(dark);
        for (mode, signals, system) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            assert_eq!(resolved.mode(), mode);
            assert_eq!(resolved.is_dark(), dark);
            for token in look::colour_tokens(&palette) {
                let expected = expected_colour(&token, &palette, mode, system);
                let what = format!("{} ({mode:?}, dark: {dark})", token.name);
                assert_eq!(resolved.colour(token.name), expected, "{what}");
                assert_eq!(
                    resolved.opacity_percent(token.name),
                    token.opacity_percent,
                    "{what}"
                );
            }
        }
    }
}

/// A token the look does not have is a caller bug, named in the panic, never a guessed colour.
#[test]
#[should_panic(expected = "no/such-token")]
fn an_unknown_token_panics_naming_it() {
    resolve(&Signals::default(), &choices(Theme::Light)).colour("no/such-token");
}

/// Every status draws its mark and words through the token its binding names, and on the
/// inverted block the binding's own mark where it has one, in every mode and appearance.
#[test]
fn a_status_takes_the_colours_its_binding_names() {
    for dark in [false, true] {
        let palette = look::palette(dark);
        for (mode, signals, system) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            for binding in STATUS_BINDINGS {
                let colour =
                    |name| expected_colour(&token_named(&palette, name), &palette, mode, system);
                let what = format!("{} ({mode:?}, dark: {dark})", binding.status);
                let got = resolved.status(binding.status);
                assert_eq!(got.mark, colour(binding.mark), "{what}");
                assert_eq!(got.words, colour(binding.words), "{what}");
                let on_inverse = colour(binding.mark_on_inverse.unwrap_or(binding.mark));
                assert_eq!(
                    resolved.status_on_inverse(binding.status),
                    on_inverse,
                    "{what}"
                );
            }
        }
    }
}

/// A status the look does not have is a caller bug, named in the panic.
#[test]
#[should_panic(expected = "no-such-status")]
fn an_unknown_status_panics_naming_it() {
    resolve(&Signals::default(), &choices(Theme::Light)).status("no-such-status");
}

/// Forced wins over Increased; Forced with no readable colours falls back to Increased, never
/// Normal; a fact the platform reports as off changes nothing.
#[test]
fn the_mode_follows_the_precedence_table() {
    let both = Signals {
        increased_contrast: Some(true),
        ..forced(AQUATIC)
    };
    let forced_without_colours = Signals {
        forced_colours: Some(true),
        ..Signals::default()
    };
    let forced_off_increased_on = Signals {
        forced_colours: Some(false),
        ..increased()
    };
    let forced_off_with_colours = Signals {
        forced_colours: Some(false),
        ..forced(AQUATIC)
    };
    let increased_off = Signals {
        increased_contrast: Some(false),
        ..Signals::default()
    };
    let rows = [
        (Signals::default(), Mode::Normal),
        (increased(), Mode::Increased),
        (both, Mode::Forced),
        (forced_without_colours, Mode::Increased),
        (forced_off_increased_on, Mode::Increased),
        (forced_off_with_colours, Mode::Normal),
        (increased_off, Mode::Normal),
    ];
    for (signals, expected) in rows {
        let resolved = resolve(&signals, &choices(Theme::Light));
        assert_eq!(resolved.mode(), expected, "{signals:?}");
    }
}

/// An explicit theme wins; `System` takes the platform's own read before the toolkit's, which
/// on macOS reports an unknown appearance as light.
#[test]
fn the_appearance_follows_theme_then_platform_then_toolkit() {
    let rows = [
        (Theme::Light, Some(true), true, false),
        (Theme::Dark, Some(false), false, true),
        (Theme::System, Some(true), false, true),
        (Theme::System, Some(false), true, false),
        (Theme::System, None, true, true),
        (Theme::System, None, false, false),
    ];
    for (theme, platform, toolkit_dark, expected) in rows {
        let signals = Signals {
            dark: platform,
            ..Signals::default()
        };
        let choices = Choices {
            toolkit_dark,
            ..choices(theme)
        };
        let resolved = resolve(&signals, &choices);
        assert_eq!(
            resolved.is_dark(),
            expected,
            "{theme:?}, platform {platform:?}, toolkit {toolkit_dark}"
        );
    }
}

/// A framed block reserves its heavy rule in every mode; the rule takes the block's fill (so
/// it cannot be seen) in Normal and the block's ink under either trigger; fill and ink are
/// the block's resolved tokens (the primary button's are the accent's under a trigger).
#[test]
fn a_frame_always_reserves_its_border_and_shows_it_only_under_a_trigger() {
    let blocks = [
        (Block::Inverse, "bg/inverse", "fg/on-inverse"),
        (Block::PrimaryButton, "bg/inverse", "fg/on-inverse"),
        (Block::AccentButton, "accent", "accent/on"),
        (Block::SelectedRow, "bg/selected", "fg/on-selected"),
    ];
    for dark in [false, true] {
        for (mode, signals, _) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            for (block, fill, ink) in blocks {
                let (fill, ink) = match (block, mode) {
                    (Block::PrimaryButton, Mode::Increased | Mode::Forced) => {
                        ("accent", "accent/on")
                    }
                    _ => (fill, ink),
                };
                let frame = resolved.frame(block);
                let what = format!("{block:?} ({mode:?}, dark: {dark})");
                assert_eq!(frame.border_width, look::metrics().rule_heavy, "{what}");
                assert_eq!(frame.fill, resolved.colour(fill), "{what}");
                assert_eq!(frame.ink, resolved.colour(ink), "{what}");
                let shown = if mode == Mode::Normal {
                    frame.fill
                } else {
                    frame.ink
                };
                assert_eq!(frame.border, shown, "{what}");
            }
        }
    }
}

/// Why the frame exists: under either trigger the inverted block's fill becomes the page's
/// own base, so only its heavy ink border keeps it apart. If `look` ever maps the two to
/// different roles, the frame rule has to be revisited.
#[test]
fn under_either_trigger_the_inverse_fill_is_the_page_base() {
    for dark in [false, true] {
        for (mode, signals, _) in contexts().into_iter().filter(|c| c.0 != Mode::Normal) {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            assert_eq!(
                resolved.frame(Block::Inverse).fill,
                resolved.colour("bg/base"),
                "{mode:?}, dark: {dark}"
            );
        }
    }
}

/// The primary button's fill and words: Normal keeps the inverted block's tokens; Increased
/// takes our palette's Highlight and HighlightText, Forced the system's. Under either trigger
/// the inverted fill is the page itself, which would leave the primary an outline like any other.
#[test]
fn a_primary_button_takes_highlight_under_either_trigger() {
    for dark in [false, true] {
        let palette = look::palette(dark);
        for (mode, signals, system) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            let (fill, ink) = match (mode, system) {
                (Mode::Normal, _) => (
                    token_named(&palette, "bg/inverse").value,
                    token_named(&palette, "fg/on-inverse").value,
                ),
                (Mode::Increased, _) => (
                    SystemColour::Highlight.in_palette(&palette),
                    SystemColour::HighlightText.in_palette(&palette),
                ),
                (Mode::Forced, Some(system)) => (
                    system.colour(SystemColour::Highlight),
                    system.colour(SystemColour::HighlightText),
                ),
                (Mode::Forced, None) => unreachable!("a Forced context carries colours"),
            };
            let frame = resolved.frame(Block::PrimaryButton);
            let what = format!("{mode:?}, dark: {dark}");
            assert_eq!(frame.fill, fill, "{what}: fill");
            assert_eq!(frame.ink, ink, "{what}: ink");
        }
    }
}

/// An outline (secondary) button, as `kit::page_button_look` draws the pairing sheet's Cancel,
/// has no fill of its own, so the surface it sits on shows through, and takes `fg/primary` ink.
/// The primary's fill is what tells it from that, so it must be seen against the surface (3:1,
/// WCAG 1.4.11) and its words must be readable on it (4.5:1), in every mode.
#[test]
fn a_primary_button_stays_apart_from_an_outline_button_in_every_mode() {
    for dark in [false, true] {
        for (mode, signals, _) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            let frame = resolved.frame(Block::PrimaryButton);
            let what = format!("{mode:?}, dark: {dark}");
            for surface_name in ["bg/base", "bg/raised"] {
                let surface = resolved.colour(surface_name);
                let apart = contrast(frame.fill, surface);
                assert!(
                    apart >= 3.0,
                    "{what}: fill on {surface_name} is {apart:.2}:1"
                );
            }
            let words = contrast(frame.ink, frame.fill);
            assert!(words >= 4.5, "{what}: ink on fill is {words:.2}:1");
        }
    }
}

/// A selected row stays told apart from the page under both triggers, and its words stay
/// readable on it (4.5:1) in every appearance.
#[test]
fn a_selected_row_stays_visible_and_readable_under_both_triggers() {
    for dark in [false, true] {
        for (mode, signals, _) in contexts().into_iter().filter(|c| c.0 != Mode::Normal) {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            let frame = resolved.frame(Block::SelectedRow);
            let what = format!("{mode:?}, dark: {dark}");
            assert_ne!(frame.fill, resolved.colour("bg/base"), "{what}");
            let ratio = contrast(frame.ink, frame.fill);
            assert!(ratio >= 4.5, "{what}: ink on fill is {ratio:.2}:1");
        }
    }
}

/// A disabled control's words and outline: Normal keeps the dimmed tokens, Increased takes our
/// palette's GrayText, Forced the system's, so neither trigger paints it in the enabled ink.
#[test]
fn a_disabled_control_takes_gray_text_under_either_trigger() {
    for dark in [false, true] {
        let palette = look::palette(dark);
        for (mode, signals, system) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            let expected = match (mode, system) {
                (Mode::Normal, _) => DisabledColours {
                    ink: token_named(&palette, "fg/muted").value,
                    border: token_named(&palette, "border/subtle").value,
                },
                (Mode::Increased, _) => {
                    let grey = SystemColour::GrayText.in_palette(&palette);
                    DisabledColours {
                        ink: grey,
                        border: grey,
                    }
                }
                (Mode::Forced, Some(system)) => {
                    let grey = system.colour(SystemColour::GrayText);
                    DisabledColours {
                        ink: grey,
                        border: grey,
                    }
                }
                (Mode::Forced, None) => unreachable!("a Forced context carries colours"),
            };
            let what = format!("{mode:?}, dark: {dark}");
            assert_eq!(resolved.disabled(), expected, "{what}");
        }
    }
}

/// Increased contrast must not erase the enabled/disabled distinction: a disabled control's
/// words and outline stay a different, weaker colour than the enabled ink on the grounds the
/// Pair button (base) and the sidebar (sunken) sit on.
#[test]
fn a_disabled_control_stays_weaker_than_an_enabled_one_in_every_mode() {
    for dark in [false, true] {
        for (mode, signals, _) in contexts() {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            let enabled = resolved.colour("fg/primary");
            let disabled = resolved.disabled();
            let what = format!("{mode:?}, dark: {dark}");
            assert_ne!(disabled.ink, enabled, "{what}: ink");
            assert_ne!(disabled.border, enabled, "{what}: border");
            for ground_name in ["bg/base", "bg/sunken"] {
                let ground = resolved.colour(ground_name);
                let strong = contrast(enabled, ground);
                for (part, colour) in [("ink", disabled.ink), ("border", disabled.border)] {
                    let weak = contrast(colour, ground);
                    assert!(
                        weak < strong,
                        "{what}: disabled {part} is {weak:.2}:1 on {ground_name}, enabled {strong:.2}:1"
                    );
                }
            }
        }
    }
}

/// The focus ring: Forced takes the system Highlight; Increased takes our palette's ring and
/// never the system accent; Normal takes the system accent only where it clears the surface
/// beside the control by 3:1, else our ring.
#[test]
fn the_focus_ring_follows_its_rule() {
    let with_accent = |accent| Signals {
        accent,
        ..Signals::default()
    };
    let ring = |signals: Signals, dark, surface| {
        resolve(&signals, &choices(theme_for(dark))).focus_ring_on(surface)
    };
    let own_ring_light = look::palette(false).focus_ring;
    let own_ring_dark = look::palette(true).focus_ring;

    let forced_signals = Signals {
        accent: Some(0x767676),
        ..forced(AQUATIC)
    };
    assert_eq!(ring(forced_signals, false, "bg/base"), AQUATIC.highlight);

    let increased_signals = Signals {
        accent: Some(0x767676),
        ..increased()
    };
    assert_eq!(ring(increased_signals, false, "bg/base"), own_ring_light);
    assert_eq!(ring(increased_signals, true, "bg/base"), own_ring_dark);

    assert_eq!(
        ring(with_accent(Some(0x767676)), false, "bg/base"),
        0x767676
    );
    assert_eq!(
        ring(with_accent(Some(0xAAAAAA)), false, "bg/base"),
        own_ring_light
    );
    assert_eq!(ring(with_accent(None), false, "bg/base"), own_ring_light);
    // The same accent passes against a dark surface and fails against the light page.
    assert_eq!(
        ring(with_accent(Some(0xAAAAAA)), false, "bg/inverse"),
        0xAAAAAA
    );

    // The 3:1 line itself: an accent just above it on the light page is taken, one just
    // below it is not. The ratios are computed here, so a drifting colour fails loudly.
    let light_base = resolve(&Signals::default(), &choices(theme_for(false))).colour("bg/base");
    let (above, below) = (0x929292, 0x949494);
    assert!(contrast(above, light_base) >= 3.0 && contrast(above, light_base) < 3.1);
    assert!(contrast(below, light_base) < 3.0 && contrast(below, light_base) > 2.9);
    assert_eq!(ring(with_accent(Some(above)), false, "bg/base"), above);
    assert_eq!(
        ring(with_accent(Some(below)), false, "bg/base"),
        own_ring_light
    );

    // The accept path in the dark theme: a light accent clears the dark page.
    let dark_base = resolve(&Signals::default(), &choices(theme_for(true))).colour("bg/base");
    let dark_accent = 0x8AB4F8;
    assert!(contrast(dark_accent, dark_base) > 3.0);
    assert_eq!(
        ring(with_accent(Some(dark_accent)), true, "bg/base"),
        dark_accent
    );
}

/// A control inside a framed block rings in the block's own ink, which clears the block's
/// fill by 3:1 (WCAG 1.4.11); under Forced the ring is the system Highlight, or the block's ink
/// where the block's fill is that Highlight, and clears the fill by 3:1 too. The ordinary
/// ring would be the block's fill itself in Normal, which is why this rule exists.
#[test]
fn the_focus_ring_inside_a_block_is_seen_against_the_block() {
    let blocks = [
        Block::Inverse,
        Block::PrimaryButton,
        Block::AccentButton,
        Block::SelectedRow,
    ];
    for dark in [false, true] {
        for signals in [Signals::default(), increased()] {
            let resolved = resolve(&signals, &choices(theme_for(dark)));
            for block in blocks {
                let frame = resolved.frame(block);
                let ring = resolved.focus_ring_in(block);
                let what = format!("{block:?} ({:?}, dark: {dark})", resolved.mode());
                assert_eq!(ring, frame.ink, "{what}");
                let ratio = contrast(ring, frame.fill);
                assert!(ratio >= 3.0, "{what}: ring on fill is {ratio:.2}:1");
            }
        }
        for system in [AQUATIC, DESERT] {
            let resolved = resolve(&forced(system), &choices(theme_for(dark)));
            for block in blocks {
                let fill = resolved.frame(block).fill;
                let ring = resolved.focus_ring_in(block);
                let what = format!("{block:?} (forced, dark: {dark})");
                assert_ne!(ring, fill, "{what}");
                let ratio = contrast(ring, fill);
                assert!(ratio >= 3.0, "{what}: ring on fill is {ratio:.2}:1");
            }
        }
    }
}

/// A status mark inside the selected row stays readable on the row's Highlight fill under both
/// triggers, is unchanged under Normal, and on the inverted block is the binding's own colour.
#[test]
fn a_status_mark_in_a_block_reads_on_the_blocks_fill() {
    for dark in [false, true] {
        let choices = choices(theme_for(dark));
        let normal = resolve(&Signals::default(), &choices);
        let increased = resolve(&increased(), &choices);
        let forced: Vec<_> = [AQUATIC, DESERT]
            .into_iter()
            .map(|system| (system, resolve(&forced(system), &choices)))
            .collect();
        for binding in STATUS_BINDINGS {
            let status = binding.status;
            let what = format!("{status} (dark: {dark})");
            assert_eq!(
                normal.status_mark_in(Block::SelectedRow, status),
                normal.status(status).mark,
                "{what}"
            );
            let frame = increased.frame(Block::SelectedRow);
            let mark = increased.status_mark_in(Block::SelectedRow, status);
            assert_eq!(mark, frame.ink, "{what}");
            assert!(contrast(mark, frame.fill) >= 3.0, "{what}");
            for (system, resolved) in &forced {
                let mark = resolved.status_mark_in(Block::SelectedRow, status);
                assert_eq!(mark, system.highlight_text, "{what}");
                assert_ne!(mark, system.highlight, "{what}");
            }
            for resolved in [&normal, &increased]
                .into_iter()
                .chain(forced.iter().map(|(_, resolved)| resolved))
            {
                assert_eq!(
                    resolved.status_mark_in(Block::Inverse, status),
                    resolved.status_on_inverse(status),
                    "{what}"
                );
            }
        }
    }
}

/// The window's base is Solid under Forced, Increased or Reduce Transparency, else
/// Translucent where a platform backdrop may show through.
#[test]
fn the_base_layer_is_solid_for_each_cause() {
    let reduce = Signals {
        reduce_transparency: Some(true),
        ..Signals::default()
    };
    let not_reduced = Signals {
        reduce_transparency: Some(false),
        ..Signals::default()
    };
    let rows = [
        (Signals::default(), BaseLayer::Translucent),
        (not_reduced, BaseLayer::Translucent),
        (reduce, BaseLayer::Solid),
        (increased(), BaseLayer::Solid),
        (forced(AQUATIC), BaseLayer::Solid),
    ];
    for (signals, expected) in rows {
        let resolved = resolve(&signals, &choices(Theme::Light));
        assert_eq!(resolved.base_layer(), expected, "{signals:?}");
    }
}

/// The widget kit's light or dark mode must match the ground the window draws on, and under
/// Forced that ground is the system's Window colour whatever the theme says.
#[test]
fn the_ground_is_dark_by_the_colour_it_resolves_to() {
    let rows = [
        (Signals::default(), false, false),
        (Signals::default(), true, true),
        (forced(AQUATIC), false, true),
        (forced(AQUATIC), true, true),
        (forced(DESERT), false, false),
        (forced(DESERT), true, false),
    ];
    for (signals, dark, expected) in rows {
        let resolved = resolve(&signals, &choices(theme_for(dark)));
        assert_eq!(
            resolved.is_ground_dark(),
            expected,
            "{signals:?}, dark: {dark}"
        );
    }
}

#[test]
fn motion_stops_only_when_reduce_motion_is_on() {
    for (reduce, expected) in [(None, true), (Some(false), true), (Some(true), false)] {
        let signals = Signals {
            reduce_motion: reduce,
            ..Signals::default()
        };
        let resolved = resolve(&signals, &choices(Theme::Light));
        assert_eq!(resolved.animates(), expected, "{reduce:?}");
    }
}

/// The OS factor wins over the app's step, the app's step is used where the OS has none
/// (macOS) or gave a value that is not a positive number, the OS factor is clamped, and the
/// resolver says which of the two it used.
#[test]
fn the_text_scale_follows_os_then_app_step() {
    let rows = [
        (Some(1.5), 200, 1.5, true),
        (Some(1.0), 150, 1.0, true),
        (None, 125, 1.25, false),
        (None, 100, 1.0, false),
        (None, 200, 2.0, false),
        (Some(f32::NAN), 175, 1.75, false),
        (Some(0.0), 175, 1.75, false),
        (Some(-2.0), 100, 1.0, false),
        (Some(f32::INFINITY), 150, 1.5, false),
        (Some(10.0), 100, MAX_TEXT_SCALE, true),
        (Some(0.1), 100, MIN_TEXT_SCALE, true),
    ];
    for (os, app, expected, from_os) in rows {
        let signals = Signals {
            text_scale: os,
            ..Signals::default()
        };
        let choices = Choices {
            app_text_size: size(app),
            ..choices(Theme::Light)
        };
        let resolved = resolve(&signals, &choices);
        let what = format!("os {os:?}, app {app}%");
        assert_eq!(resolved.text_scale(), expected, "{what}");
        assert_eq!(resolved.rem_size(), BASE_REM_PX * expected, "{what}");
        assert_eq!(resolved.is_text_size_from_os(), from_os, "{what}");
    }
}
