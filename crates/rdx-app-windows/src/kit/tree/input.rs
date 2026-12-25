//! Pointer, keyboard, focus and automation actions: how the kit routes each to a control.

use super::{FocusVia, Hit, HostAction, Keyed, Kind, Kit, KitEvent, TabPolicy};
use crate::kit::automation::{Action, ActionError, AutomationEvent, ControlId, ElementRef};
use crate::kit::control::{Interaction, Signal};
use crate::kit::geometry::PxPoint;
use crate::kit::input::{Key, KeyEvent, KeyPhase, PointerEvent};

impl Kit {
    fn finish(&mut self) -> Vec<KitEvent> {
        std::mem::take(&mut self.out)
    }

    fn kind_mut(&mut self, id: ControlId) -> Option<&mut Kind> {
        self.nodes.get_mut(&id).map(|n| &mut n.kind)
    }

    fn emit(&mut self, id: ControlId, signal: Signal) {
        if signal == Signal::Invoked {
            self.pending_events
                .push(AutomationEvent::Invoked(ElementRef::control(id)));
        }
        self.out.push(KitEvent::Control { id, signal });
        self.dirty = true;
    }

    /// Whether the focused control shows as focused follows the window: a window that is
    /// not active has no focus ring, though the kit remembers where focus was.
    pub(super) fn refresh_focus_flags(&mut self) {
        let (focus, active, visible) = (self.focus, self.window_active, self.focus_visible);
        for (id, node) in &mut self.nodes {
            if let Some(ix) = node.kind.ix_mut() {
                ix.set_focus(Some(*id) == focus && active, visible);
            }
        }
        self.dirty = true;
    }

    fn set_focus(&mut self, new: Option<ControlId>, via: FocusVia) {
        let old = self.focus;
        self.focus = new;
        self.focus_visible = via == FocusVia::Keyboard;
        if new.is_some() && new != old && !self.window_active {
            self.host_actions.push(HostAction::FocusWindow);
        }
        self.refresh_focus_flags();
    }

    /// The window took or lost the keyboard. The kit remembers where focus was, and brings it
    /// back when the window does.
    pub fn window_focus(&mut self, active: bool) -> Vec<KitEvent> {
        if active == self.window_active {
            return Vec::new();
        }
        self.window_active = active;
        self.refresh_focus_flags();
        self.finish()
    }

    /// The keyboard leaves the controls for whatever else the window holds: nothing is
    /// focused and no ring shows, though the window itself still has the keyboard.
    pub fn clear_focus(&mut self) {
        self.focus = None;
        self.focus_visible = false;
        self.refresh_focus_flags();
    }

    /// Focus comes into the kit from outside, from its first control or its last.
    pub fn enter(&mut self, forward: bool) -> Vec<KitEvent> {
        self.window_active = true;
        self.focus = None;
        self.tab(forward);
        self.finish()
    }

    /// The Tab stops in order.
    fn tab_stops(&self) -> Vec<ControlId> {
        let mut stops = Vec::new();
        self.collect_stops(self.root, &mut stops);
        stops
    }

    fn collect_stops(&self, id: ControlId, out: &mut Vec<ControlId>) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        match &node.kind {
            Kind::Group(_) => {
                for child in &node.children {
                    self.collect_stops(*child, out);
                }
            }
            Kind::Text(_) | Kind::Meter(_) | Kind::Dot(_) => {}
            other if other.is_enabled() => out.push(id),
            _ => {}
        }
    }

    fn row_is_enabled(&self, id: ControlId) -> bool {
        self.nodes.get(&id).is_some_and(|n| n.kind.is_enabled())
    }

    fn tab(&mut self, forward: bool) {
        let stops = self.tab_stops();
        let at = self.focus.and_then(|f| stops.iter().position(|s| *s == f));
        let next = match (at, forward) {
            (Some(i), true) => stops.get(i + 1).copied(),
            (Some(i), false) => i.checked_sub(1).map(|j| stops[j]),
            (None, true) => stops.first().copied(),
            (None, false) => stops.last().copied(),
        };
        let wrapped = if forward { stops.first() } else { stops.last() }.copied();
        match (next, wrapped) {
            (Some(id), _) => self.set_focus(Some(id), FocusVia::Keyboard),
            (None, Some(id)) if self.tab_policy == TabPolicy::Wrap => {
                self.set_focus(Some(id), FocusVia::Keyboard);
            }
            _ => {
                self.set_focus(None, FocusVia::Keyboard);
                self.out.push(KitEvent::FocusLeft { forward });
            }
        }
    }

    pub fn key(&mut self, ev: KeyEvent) -> Keyed {
        let handled = self.dispatch_key(ev);
        Keyed {
            handled,
            events: self.finish(),
        }
    }

    fn dispatch_key(&mut self, ev: KeyEvent) -> bool {
        if ev.key == Key::Tab && !ev.modifiers.ctrl && !ev.modifiers.alt {
            if ev.phase == KeyPhase::Down {
                self.tab(!ev.modifiers.shift);
            }
            return true;
        }
        let Some(id) = self.focus.filter(|_| self.window_active) else {
            return false;
        };
        match self.nodes.get(&id).map(|n| &n.kind) {
            Some(Kind::Button(_)) => self.activation_key(id, ev),
            Some(Kind::Toggle(_)) => self.activation_key(id, ev),
            Some(Kind::Slider(_)) => self.slider_key(id, ev),
            _ => false,
        }
    }

    fn activation_key(&mut self, id: ControlId, ev: KeyEvent) -> bool {
        if !Interaction::is_activation_key(ev.key) {
            return false;
        }
        let signal = match self.kind_mut(id) {
            Some(Kind::Button(b)) => b.key(ev),
            Some(Kind::Toggle(t)) => t.key(ev),
            _ => None,
        };
        self.dirty = true;
        if let Some(signal) = signal {
            self.emit(id, signal);
        }
        true
    }

    fn slider_key(&mut self, id: ControlId, ev: KeyEvent) -> bool {
        let outcome = match self.kind_mut(id) {
            Some(Kind::Slider(slider)) => slider.key(ev),
            _ => None,
        };
        self.dirty = true;
        match outcome {
            Some(signal) => {
                if let Some(signal) = signal {
                    self.emit(id, signal);
                }
                true
            }
            None => false,
        }
    }

    /// Where a pixel lands: the topmost control the pointer can reach.
    fn hit_test(&self, p: PxPoint) -> Option<Hit> {
        let mut order = Vec::new();
        self.collect(self.root, &mut order);
        order.into_iter().rev().find_map(|id| {
            let node = self.nodes.get(&id)?;
            (node.kind.takes_pointer() && self.scale.rect(node.bounds).contains(p))
                .then_some(Hit { id })
        })
    }

    pub fn pointer(&mut self, ev: PointerEvent) -> Vec<KitEvent> {
        match ev {
            PointerEvent::Move(p) => self.pointer_move(p),
            // No control of the kit takes a double click as anything but a press.
            PointerEvent::Down(p) | PointerEvent::DoubleDown(p) => self.pointer_down(p),
            PointerEvent::Up(p) => self.pointer_up(p),
            PointerEvent::Leave => {
                self.set_hover(None);
                self.show_hint(None);
            }
            PointerEvent::CaptureLost => self.cancel_capture(),
        }
        self.finish()
    }

    fn set_hover(&mut self, target: Option<ControlId>) {
        let mut changed = false;
        for (id, node) in &mut self.nodes {
            if let Some(ix) = node.kind.ix_mut() {
                let want = Some(*id) == target && ix.is_enabled();
                changed |= ix.is_hovered() != want;
                ix.set_hovered(want);
            }
        }
        self.dirty |= changed;
    }

    fn pointer_move(&mut self, p: PxPoint) {
        let hit = self.hit_test(p);
        if let Some(captured) = self.captured {
            self.drag_body(captured.id, hit.is_some_and(|h| h == captured), p);
            return;
        }
        let target = hit.map(|h| h.id);
        self.set_hover(target);
        // A hint shows also over a control that is off, and over a text that has one: it
        // says why.
        let hinted = match hit {
            Some(hit) => {
                Some(hit.id).filter(|id| self.nodes.get(id).is_some_and(|n| n.hint.is_some()))
            }
            None => self.hinted_text_at(p),
        }
        .map(|id| (id, self.scale.dip(p.x), self.scale.dip(p.y)));
        self.show_hint(hinted);
    }

    /// The topmost text under `p` that has a hint. A text takes no pointer otherwise.
    fn hinted_text_at(&self, p: PxPoint) -> Option<ControlId> {
        let mut order = Vec::new();
        self.collect(self.root, &mut order);
        order.into_iter().rev().find(|id| {
            self.nodes.get(id).is_some_and(|node| {
                matches!(node.kind, Kind::Text(_))
                    && node.hint.is_some()
                    && self.scale.rect(node.bounds).contains(p)
            })
        })
    }

    fn show_hint(&mut self, hint: Option<(ControlId, f32, f32)>) {
        let was = self.shown_hint.map(|(id, ..)| id);
        if was != hint.map(|(id, ..)| id) {
            self.dirty = true;
        }
        // The hint stays where it first showed while the pointer moves over the control.
        if was.is_none() || was != hint.map(|(id, ..)| id) {
            self.shown_hint = hint;
        }
    }

    /// A press that took the pointer follows it: a button shows pressed only while the
    /// pointer is over it, a slider follows it.
    fn drag_body(&mut self, id: ControlId, over: bool, p: PxPoint) {
        if !self.row_is_enabled(id) {
            self.release_capture();
            return;
        }
        let (scale, metrics) = (self.scale, self.theme.metrics);
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        let bounds = node.bounds;
        let signal = match &mut node.kind {
            Kind::Slider(s) => {
                let value = s.value_at(bounds, scale.dip(p.x), &metrics);
                s.set_value(value)
            }
            Kind::Button(b) => {
                b.ix.set_hovered(over);
                None
            }
            Kind::Toggle(t) => {
                t.ix.set_hovered(over);
                None
            }
            _ => None,
        };
        self.dirty = true;
        if let Some(signal) = signal {
            self.emit(id, signal);
        }
    }

    fn capture(&mut self, hit: Hit) {
        self.captured = Some(hit);
        self.host_actions.push(HostAction::Capture(true));
    }

    fn release_capture(&mut self) -> Option<Hit> {
        let captured = self.captured.take();
        if captured.is_some() {
            self.host_actions.push(HostAction::Capture(false));
        }
        captured
    }

    fn pointer_down(&mut self, p: PxPoint) {
        if let Some(hit) = self.hit_test(p) {
            self.press_body(hit, p);
        }
    }

    fn press_body(&mut self, hit: Hit, p: PxPoint) {
        let id = hit.id;
        if !self.row_is_enabled(id) {
            return;
        }
        self.set_focus(Some(id), FocusVia::Pointer);
        let (scale, metrics) = (self.scale, self.theme.metrics);
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        let bounds = node.bounds;
        self.dirty = true;
        let signal = match &mut node.kind {
            Kind::Button(b) => {
                b.ix.arm_pointer();
                b.ix.set_hovered(true);
                self.capture(hit);
                None
            }
            Kind::Toggle(t) => {
                t.ix.arm_pointer();
                t.ix.set_hovered(true);
                self.capture(hit);
                None
            }
            Kind::Slider(s) => {
                s.dragging = true;
                let value = s.value_at(bounds, scale.dip(p.x), &metrics);
                let signal = s.set_value(value);
                self.capture(hit);
                signal
            }
            _ => None,
        };
        if let Some(signal) = signal {
            self.emit(id, signal);
        }
    }

    fn pointer_up(&mut self, p: PxPoint) {
        let hit = self.hit_test(p);
        let Some(captured) = self.release_capture() else {
            return;
        };
        let id = captured.id;
        let inside = hit == Some(captured);
        let signal = match self.kind_mut(id) {
            Some(Kind::Button(b)) => b.ix.release_pointer(inside).then_some(Signal::Invoked),
            Some(Kind::Toggle(t)) => {
                if t.ix.release_pointer(inside) {
                    t.flip()
                } else {
                    None
                }
            }
            Some(Kind::Slider(s)) => {
                s.dragging = false;
                None
            }
            _ => None,
        };
        self.dirty = true;
        if let Some(signal) = signal {
            self.emit(id, signal);
        }
    }

    /// The window lost the capture: the press ends without activating anything.
    fn cancel_capture(&mut self) {
        self.captured = None;
        for node in self.nodes.values_mut() {
            if let Some(ix) = node.kind.ix_mut() {
                ix.cancel_press();
            }
            if let Kind::Slider(s) = &mut node.kind {
                s.dragging = false;
            }
        }
        self.dirty = true;
    }

    /// Carries out what an automation client asked for, as the user would have done it
    /// but without moving the pointer. The action was checked against the snapshot the
    /// client answered from; it is checked again against the tree as it is now.
    pub fn perform(&mut self, action: Action) -> Result<Vec<KitEvent>, ActionError> {
        self.build_snapshot().check(&action)?;
        let id = action.target().control;
        match action {
            Action::Invoke(_) => self.emit(id, Signal::Invoked),
            Action::Toggle(_) => {
                if let Some(Kind::Toggle(t)) = self.kind_mut(id) {
                    if let Some(signal) = t.flip() {
                        self.emit(id, signal);
                    }
                }
            }
            Action::SetValue(_, value) => {
                if let Some(Kind::Slider(s)) = self.kind_mut(id) {
                    if let Some(signal) = s.set_value(value) {
                        self.emit(id, signal);
                    }
                }
            }
            Action::SetFocus(_) => self.set_focus(Some(id), FocusVia::Keyboard),
        }
        self.dirty = true;
        Ok(self.finish())
    }
}
