//! Tests of the kit at its public boundary: input in, signals, draw operations, host
//! actions and the automation snapshot out. None needs a window or a device.

mod automation;
mod controls;
mod focus;
mod grid;
mod layout;
mod surfaces;
mod theme;

use super::*;

/// The app's look, from `rdx_app::look`, where both shells take it from.
pub(super) fn grid() -> GridLook {
    use rdx_app::look;
    let rgb = |v: u32| Rgba::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
    let colors = |dark| {
        let p = look::palette(dark);
        GridColors {
            ground: rgb(p.ground),
            card: rgb(p.card),
            ink: rgb(p.ink),
            ink2: rgb(p.ink2),
            muted: rgb(p.muted),
            line: rgb(p.line),
            skeleton: rgb(p.skeleton),
            line_strong: rgb(p.line_strong),
            sunk: rgb(p.sunk),
            hover: rgb(p.hover),
            inverse: rgb(p.inverse),
            on_inverse: rgb(p.on_inverse),
            on_inverse_muted: rgb(p.on_inverse_muted),
            skeleton_on_inverse: rgb(p.skeleton_on_inverse),
            accent: rgb(p.accent),
            on_accent: rgb(p.on_accent),
            accent_text: rgb(p.accent_text),
            live: rgb(p.live),
            live_text: rgb(p.live_text),
            idle: rgb(p.idle),
            warning: rgb(p.warning),
            progress: rgb(p.progress),
            failure: rgb(p.failure),
            live_on_inverse: rgb(p.live_on_inverse),
        }
    };
    let role = |r: look::TypeRole| GridRole {
        size: f32::from(r.size),
        weight: r.weight,
    };
    let (m, t) = (look::metrics(), look::type_scale());
    GridLook {
        light: colors(false),
        dark: colors(true),
        sizes: GridSizes {
            space_xs: f32::from(m.space_xs),
            space_s: f32::from(m.space_s),
            space_m: f32::from(m.space_m),
            space_l: f32::from(m.space_l),
            space_xl: f32::from(m.space_xl),
            space_xxl: f32::from(m.space_xxl),
            page_margin: f32::from(m.page_margin),
            section_gap: f32::from(m.section_gap),
            row_padding: f32::from(m.row_padding),
            card_radius: f32::from(m.card_radius),
            control_radius: f32::from(m.control_radius),
            frame_radius: f32::from(m.frame_radius),
            picture_radius: f32::from(m.picture_radius),
            control_height: f32::from(m.control_height),
            rule_hairline: f32::from(m.rule_hairline),
            rule_heavy: f32::from(m.rule_heavy),
            rule_tab: f32::from(m.rule_tab),
            status_mark: f32::from(m.status_mark),
            type_scale: GridType {
                figure: role(t.figure),
                page_title: role(t.page_title),
                lead: role(t.lead),
                section: role(t.section),
                row_title: role(t.row_title),
                body: role(t.body),
                meta: role(t.meta),
                label: role(t.label),
            },
        },
    }
}

/// The system's defaults with the app's look.
pub(super) fn light() -> SystemAppearance {
    SystemAppearance::light(grid())
}

pub(super) fn theme() -> Theme {
    Theme::resolve(&light(), Variant::FollowSystem)
}

pub(super) fn kit_at(dpi: u32) -> Kit {
    Kit::new(
        theme(),
        Scale::from_dpi(dpi),
        Rect::new(0.0, 0.0, 400.0, 300.0),
    )
}

/// An active kit at 100 percent, as when its window has the keyboard.
pub(super) fn kit() -> Kit {
    let mut kit = kit_at(96);
    kit.window_focus(true);
    kit
}

pub(super) fn button(kit: &mut Kit, name: &str, x: f32) -> ControlId {
    let spec = ButtonSpec::new(
        name,
        Content::Text(name.to_owned()),
        Rect::new(x, 10.0, 80.0, 28.0),
    );
    kit.add_button(kit.root(), spec).unwrap()
}

pub(super) fn toggle(kit: &mut Kit, name: &str, x: f32) -> ControlId {
    let spec = ToggleSpec::new(
        name,
        Content::Text(name.to_owned()),
        ToggleRole::Button,
        Rect::new(x, 50.0, 80.0, 28.0),
    );
    kit.add_toggle(kit.root(), spec).unwrap()
}

pub(super) fn slider(kit: &mut Kit) -> ControlId {
    let spec = SliderSpec {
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
    };
    kit.add_slider(kit.root(), spec).unwrap()
}

pub(super) fn element(kit: &mut Kit, el: ElementRef) -> ElementData {
    kit.flush()
        .snapshot
        .get(el)
        .cloned()
        .expect("element is in the tree")
}

/// The middle pixel of an element, as the pointer would aim at it.
pub(super) fn centre(kit: &mut Kit, el: ElementRef) -> PxPoint {
    let b = element(kit, el).bounds;
    PxPoint {
        x: (b.left + b.right) / 2,
        y: (b.top + b.bottom) / 2,
    }
}

pub(super) fn click(kit: &mut Kit, at: PxPoint) -> Vec<KitEvent> {
    let mut events = kit.pointer(PointerEvent::Down(at));
    events.extend(kit.pointer(PointerEvent::Up(at)));
    events
}

pub(super) fn signals(events: &[KitEvent]) -> Vec<(ControlId, Signal)> {
    events
        .iter()
        .filter_map(|e| match e {
            KitEvent::Control { id, signal } => Some((*id, *signal)),
            KitEvent::FocusLeft { .. } => None,
        })
        .collect()
}

pub(super) fn press(kit: &mut Kit, key: Key) -> Keyed {
    let down = kit.key(KeyEvent::down(key));
    let up = kit.key(KeyEvent::up(key));
    Keyed {
        handled: down.handled,
        events: [down.events, up.events].concat(),
    }
}

pub(super) fn tab(kit: &mut Kit) {
    kit.key(KeyEvent::down(Key::Tab));
    kit.key(KeyEvent::up(Key::Tab));
}

pub(super) fn shift_tab(kit: &mut Kit) {
    kit.key(KeyEvent::down(Key::Tab).with_shift());
    kit.key(KeyEvent::up(Key::Tab).with_shift());
}

/// The fill of the first filled surface a control draws, which is its state's fill, or no
/// colour where it draws none (a secondary button of the Grid look is an outline at rest).
pub(super) fn first_fill(kit: &Kit) -> Rgba {
    kit.draw()
        .into_iter()
        .find_map(|op| match op {
            DrawOp::Fill { color, .. } => Some(color),
            _ => None,
        })
        .unwrap_or(Rgba::TRANSPARENT)
}

pub(super) fn has_focus_ring(kit: &Kit) -> bool {
    let ring = kit.theme().palette.focus_ring;
    kit.draw()
        .iter()
        .any(|op| matches!(op, DrawOp::Stroke { color, width, .. } if *color == ring && *width == Metrics::FOCUS_RING_WIDTH))
}
