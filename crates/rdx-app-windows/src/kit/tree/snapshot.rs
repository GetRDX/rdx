//! The tree as automation sees it, and as the painter draws it.

use super::{GroupKind, Kind, Kit};
use crate::kit::automation::{
    ControlId, ControlType, ElementData, ElementRef, Patterns, RangeState, Snapshot, ToggleState,
};
use crate::kit::button::ToggleRole;
use crate::kit::draw::{Align, DrawOp};
use crate::kit::geometry::PxRect;
use crate::kit::geometry::Rect;
use crate::kit::text::TextRole;
use crate::kit::theme::Metrics;

/// The tree of a kit that has no controls yet.
pub(super) fn root_only(bounds: PxRect) -> Snapshot {
    let root = ElementData {
        key: ElementRef::control(ControlId(0)),
        parent: None,
        children: Vec::new(),
        control_type: ControlType::Pane,
        name: String::new(),
        enabled: true,
        focusable: false,
        offscreen: false,
        bounds,
        position: None,
        patterns: Patterns::default(),
        help: String::new(),
    };
    Snapshot::new(vec![root], None)
}

impl Kit {
    pub(super) fn build_snapshot(&self) -> Snapshot {
        let mut elements = Vec::new();
        self.push_element(self.root, None, &mut elements);
        Snapshot::new(elements, self.focus_element())
    }

    /// What automation reports as focused.
    fn focus_element(&self) -> Option<ElementRef> {
        if !self.window_active {
            return None;
        }
        let id = self.focus?;
        self.nodes
            .contains_key(&id)
            .then(|| ElementRef::control(id))
    }

    fn push_element(&self, id: ControlId, parent: Option<ElementRef>, out: &mut Vec<ElementData>) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        let key = ElementRef::control(id);
        let mut data = ElementData {
            key,
            parent,
            children: Vec::new(),
            control_type: ControlType::Pane,
            name: node.name.clone(),
            help: node.hint.clone().unwrap_or_default(),
            enabled: node.kind.is_enabled(),
            focusable: false,
            offscreen: false,
            bounds: self.scale.rect(node.bounds),
            position: self.position_of(id),
            patterns: Patterns::default(),
        };
        match &node.kind {
            Kind::Group(GroupKind::Pane | GroupKind::Panel { .. }) => {}
            Kind::Text(_) | Kind::Meter(_) | Kind::Dot(_) => data.control_type = ControlType::Text,
            Kind::Button(_) => {
                data.control_type = ControlType::Button;
                data.focusable = true;
                data.patterns.invoke = true;
            }
            Kind::Toggle(toggle) => {
                data.control_type = match toggle.role {
                    ToggleRole::Button => ControlType::Button,
                    ToggleRole::CheckBox => ControlType::CheckBox,
                    ToggleRole::Radio => ControlType::RadioButton,
                    ToggleRole::Switch => ControlType::Button,
                };
                data.focusable = true;
                data.patterns.toggle = Some(if toggle.on {
                    ToggleState::On
                } else {
                    ToggleState::Off
                });
            }
            Kind::Slider(slider) => {
                data.control_type = ControlType::Slider;
                data.focusable = true;
                data.patterns.range_value = Some(RangeState {
                    value: slider.value,
                    min: slider.min,
                    max: slider.max,
                    small_change: slider.step,
                    large_change: slider.large_step,
                });
            }
        }
        let child_ids = node.children.clone();
        data.children = child_ids.iter().map(|c| ElementRef::control(*c)).collect();
        out.push(data);
        for child in &child_ids {
            self.push_element(*child, Some(key), out);
        }
    }

    /// A button's, toggle's or slider's place among those of its panel, which is the "3 of 6"
    /// a screen reader says.
    fn position_of(&self, id: ControlId) -> Option<(u32, u32)> {
        let node = self.nodes.get(&id)?;
        let parent = self.nodes.get(&node.parent?)?;
        let counts = |kind: &Kind| {
            matches!(
                (&parent.kind, kind),
                (
                    Kind::Group(GroupKind::Panel { .. }),
                    Kind::Button(_) | Kind::Toggle(_) | Kind::Slider(_)
                )
            )
        };
        if !counts(&node.kind) {
            return None;
        }
        let like: Vec<ControlId> = parent
            .children
            .iter()
            .copied()
            .filter(|c| self.nodes.get(c).is_some_and(|n| counts(&n.kind)))
            .collect();
        let at = like.iter().position(|c| *c == id)?;
        Some((at as u32 + 1, like.len() as u32))
    }

    /// Everything the window paints, in order.
    pub fn draw(&self) -> Vec<DrawOp> {
        let mut ops = Vec::new();
        self.draw_node(self.root, &mut ops);
        self.draw_hint(&mut ops);
        ops
    }

    fn hint_layout(&self) -> Option<(ControlId, String, Rect, f32)> {
        let (id, x, y) = self.shown_hint?;
        let text = self.nodes.get(&id).and_then(|n| n.hint.clone())?;
        let style = TextRole::Secondary.style(&self.theme.metrics);
        const WIDEST: f32 = 300.0;
        let line = text.chars().count() as f32 * style.size * 0.55;
        let width = (line + 20.0).min(WIDEST);
        let lines = (line / (WIDEST - 20.0)).ceil().max(1.0);
        let height = lines * style.size * 1.4 + 14.0;
        let view = self.viewport;
        let left = (x + 12.0).min(view.right() - width - 4.0).max(view.x + 4.0);
        let below = y + 20.0;
        let top = if below + height > view.bottom() - 4.0 {
            y - height - 8.0
        } else {
            below
        };
        Some((id, text, Rect::new(left, top, width, height), lines))
    }

    fn is_in_subtree(&self, root: ControlId, mut node: ControlId) -> bool {
        loop {
            if node == root {
                return true;
            }
            let Some(parent) = self.nodes.get(&node).and_then(|n| n.parent) else {
                return false;
            };
            node = parent;
        }
    }

    fn draw_hint(&self, ops: &mut Vec<DrawOp>) {
        let Some((_, text, rect, lines)) = self.hint_layout() else {
            return;
        };
        let style = TextRole::Secondary.style(&self.theme.metrics);
        ops.push(DrawOp::Fill {
            rect,
            radius: self.theme.metrics.card_radius(),
            color: self.theme.palette.surface,
        });
        ops.push(DrawOp::Stroke {
            rect: rect.inset(Metrics::HAIRLINE / 2.0),
            radius: self.theme.metrics.card_radius(),
            width: Metrics::HAIRLINE,
            color: self.theme.palette.popup_border,
        });
        ops.push(DrawOp::Paragraph {
            rect: rect.inset(7.0),
            text,
            style,
            align: if lines > 1.0 {
                Align::Start
            } else {
                Align::Center
            },
            color: self.theme.palette.text,
        });
    }

    pub fn subtree_hint_rect(&self, id: ControlId) -> Option<Rect> {
        let (hint_id, _, rect, _) = self.hint_layout()?;
        self.is_in_subtree(id, hint_id).then_some(rect)
    }

    pub fn draw_subtree(&self, id: ControlId) -> Vec<DrawOp> {
        let mut ops = Vec::new();
        self.draw_node(id, &mut ops);
        if let Some((hint_id, ..)) = self.shown_hint {
            if self.is_in_subtree(id, hint_id) {
                self.draw_hint(&mut ops);
            }
        }
        ops
    }

    fn draw_node(&self, id: ControlId, ops: &mut Vec<DrawOp>) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        // A control parked out of reach with no room draws nothing; a group still draws what
        // it holds, whose bounds are its own.
        let has_room = node.bounds.w > 0.0 && node.bounds.h > 0.0;
        if !has_room && !matches!(node.kind, Kind::Group(_)) {
            return;
        }
        match &node.kind {
            Kind::Group(group) => {
                if let (true, GroupKind::Panel { shape, has_shadow }) = (has_room, group) {
                    super::super::text::draw_panel(
                        *shape,
                        *has_shadow,
                        node.bounds,
                        &self.theme,
                        ops,
                    );
                }
                for child in &node.children {
                    self.draw_node(*child, ops);
                }
            }
            Kind::Text(c) => c.draw(node.bounds, &self.theme, ops),
            Kind::Meter(c) => c.draw(node.bounds, &self.theme, ops),
            Kind::Dot(c) => c.draw(node.bounds, &self.theme, ops),
            Kind::Button(c) => c.draw(node.bounds, &self.theme, ops),
            Kind::Toggle(c) => c.draw(node.bounds, &self.theme, ops),
            Kind::Slider(c) => c.draw(node.bounds, &self.theme, ops),
        }
    }
}
