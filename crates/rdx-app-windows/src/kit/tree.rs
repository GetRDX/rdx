//! The kit itself: the tree of controls, pointer and keyboard routing, focus and the Tab
//! order, hit-testing, drawing, and the automation snapshot.
//!
//! A [`Kit`] belongs to one window and one thread. Every call that changes something
//! leaves the change to be picked up by [`Kit::flush`], which publishes the new snapshot
//! and says what the window must repaint and tell automation clients.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::automation::{diff, AutomationEvent, ControlId, ElementRef, Snapshot};
use super::button::{Button, Toggle, ToggleRole};
use super::control::{Content, Interaction, Shape, Signal, Tone};
use super::draw::Align;
use super::geometry::{Rect, Scale};
use super::meter::{BadgeTone, Meter, StatusDot};
use super::slider::{Slider, SliderRange};
use super::text::{PanelShape, Text, TextRole};
use super::theme::Theme;

mod input;
mod snapshot;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KitError {
    /// The parent is not a control that can hold the new one.
    BadParent,
    NoSuchControl,
    /// The root cannot be removed.
    Root,
}

/// What the kit tells the application.
#[derive(Clone, Debug, PartialEq)]
pub enum KitEvent {
    Control {
        id: ControlId,
        signal: Signal,
    },
    /// Tab went past the last control (or before the first) and the kit's
    /// [`TabPolicy`] is to hand focus on.
    FocusLeft {
        forward: bool,
    },
}

/// What the window must do for the kit, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    /// Give keyboard focus to the kit's own window.
    FocusWindow,
    /// Take or release the pointer capture, so a press that is dragged off a control
    /// still ends at the kit.
    Capture(bool),
}

/// What the window does when Tab leaves the last control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabPolicy {
    /// Come round to the first control.
    Wrap,
    /// Report [`KitEvent::FocusLeft`] and let the caller place focus.
    Exit,
}

/// The result of a key: whether the kit used it, and what happened.
#[derive(Clone, Debug, PartialEq)]
pub struct Keyed {
    pub handled: bool,
    pub events: Vec<KitEvent>,
}

/// What a [`Kit::flush`] found changed.
#[derive(Clone, Debug)]
pub struct Flush {
    pub automation: Vec<AutomationEvent>,
    pub repaint: bool,
    pub snapshot: Arc<Snapshot>,
}

#[derive(Clone, Debug)]
pub struct ButtonSpec {
    pub name: String,
    pub content: Content,
    pub tone: Tone,
    pub shape: Shape,
    pub bounds: Rect,
    pub enabled: bool,
}

impl ButtonSpec {
    pub fn new(name: impl Into<String>, content: Content, bounds: Rect) -> ButtonSpec {
        ButtonSpec {
            name: name.into(),
            content,
            tone: Tone::Standard,
            shape: Shape::Rounded,
            bounds,
            enabled: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ToggleSpec {
    pub name: String,
    pub content: Content,
    pub role: ToggleRole,
    pub off_tone: Tone,
    pub shape: Shape,
    pub bounds: Rect,
    pub on: bool,
    pub enabled: bool,
}

impl ToggleSpec {
    pub fn new(
        name: impl Into<String>,
        content: Content,
        role: ToggleRole,
        bounds: Rect,
    ) -> ToggleSpec {
        ToggleSpec {
            name: name.into(),
            content,
            role,
            off_tone: Tone::Standard,
            shape: Shape::Rounded,
            bounds,
            on: false,
            enabled: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SliderSpec {
    pub name: String,
    pub range: SliderRange,
    pub value: f64,
    pub bounds: Rect,
    pub enabled: bool,
}

/// A group that draws a surface behind what it holds: the pill, a card, a popover.
#[derive(Clone, Debug)]
pub struct PanelSpec {
    pub name: String,
    pub bounds: Rect,
    pub shape: PanelShape,
    pub has_shadow: bool,
}

/// A line of static text, or a wrapped sentence, in a place the caller sized.
#[derive(Clone, Debug)]
pub struct TextSpec {
    pub text: String,
    pub role: TextRole,
    pub align: Align,
    pub wrap: bool,
    pub bounds: Rect,
}

/// A read-only horizontal level meter (e.g. live microphone input level in `0..=100`).
#[derive(Clone, Debug)]
pub struct MeterSpec {
    pub name: String,
    pub value: u32,
    pub max: u32,
    pub bounds: Rect,
    pub enabled: bool,
}

/// A standalone circular status dot (e.g. live microphone indicator beside the pill anchor).
#[derive(Clone, Debug)]
pub struct DotSpec {
    pub name: String,
    pub tone: BadgeTone,
    pub bounds: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupKind {
    Pane,
    Panel { shape: PanelShape, has_shadow: bool },
}

#[derive(Clone, Debug)]
enum Kind {
    Group(GroupKind),
    Button(Button),
    Toggle(Toggle),
    Slider(Slider),
    Text(Text),
    Meter(Meter),
    Dot(StatusDot),
}

impl Kind {
    fn ix(&self) -> Option<&Interaction> {
        match self {
            Kind::Group(_) | Kind::Text(_) | Kind::Meter(_) | Kind::Dot(_) => None,
            Kind::Button(c) => Some(&c.ix),
            Kind::Toggle(c) => Some(&c.ix),
            Kind::Slider(c) => Some(&c.ix),
        }
    }

    fn ix_mut(&mut self) -> Option<&mut Interaction> {
        match self {
            Kind::Group(_) | Kind::Text(_) | Kind::Meter(_) | Kind::Dot(_) => None,
            Kind::Button(c) => Some(&mut c.ix),
            Kind::Toggle(c) => Some(&mut c.ix),
            Kind::Slider(c) => Some(&mut c.ix),
        }
    }

    fn is_enabled(&self) -> bool {
        match self {
            Kind::Meter(meter) => meter.enabled,
            _ => self.ix().is_none_or(Interaction::is_enabled),
        }
    }

    /// Whether the pointer can reach it through the kit.
    fn takes_pointer(&self) -> bool {
        matches!(self, Kind::Button(_) | Kind::Toggle(_) | Kind::Slider(_))
    }
}

#[derive(Clone, Debug)]
struct Node {
    parent: Option<ControlId>,
    children: Vec<ControlId>,
    bounds: Rect,
    name: String,
    kind: Kind,
    /// A short line shown beside the pointer while it is over the control, also when the
    /// control is turned off: why it is off ("Premium only"). A screen reader reads it as the
    /// control's help text.
    hint: Option<String>,
}

/// The control a pointer is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hit {
    id: ControlId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusVia {
    Keyboard,
    Pointer,
}

pub struct Kit {
    theme: Theme,
    scale: Scale,
    viewport: Rect,
    nodes: BTreeMap<ControlId, Node>,
    root: ControlId,
    next_id: u64,
    tab_policy: TabPolicy,
    /// The control that has, or would have, keyboard focus.
    focus: Option<ControlId>,
    focus_visible: bool,
    /// Whether the window has the keyboard.
    window_active: bool,
    captured: Option<Hit>,
    /// The control whose hint shows, and where the pointer stood over it, in DIPs.
    shown_hint: Option<(ControlId, f32, f32)>,
    out: Vec<KitEvent>,
    host_actions: Vec<HostAction>,
    pending_events: Vec<AutomationEvent>,
    /// What clients were last told has the focus; None while the window lacks the keyboard.
    told_focus: Option<ElementRef>,
    snapshot: Arc<Snapshot>,
    dirty: bool,
}

impl Kit {
    /// A kit for a window whose client area is `viewport` DIPs wide and high.
    pub fn new(theme: Theme, scale: Scale, viewport: Rect) -> Kit {
        let root = ControlId(0);
        let mut nodes = BTreeMap::new();
        nodes.insert(
            root,
            Node {
                parent: None,
                children: Vec::new(),
                bounds: viewport,
                name: String::new(),
                kind: Kind::Group(GroupKind::Pane),
                hint: None,
            },
        );
        Kit {
            theme,
            scale,
            viewport,
            nodes,
            root,
            next_id: 1,
            tab_policy: TabPolicy::Wrap,
            focus: None,
            focus_visible: false,
            window_active: false,
            captured: None,
            shown_hint: None,
            out: Vec::new(),
            host_actions: Vec::new(),
            pending_events: Vec::new(),
            told_focus: None,
            snapshot: Arc::new(snapshot::root_only(scale.rect(viewport))),
            dirty: true,
        }
        .published()
    }

    fn published(mut self) -> Kit {
        self.snapshot = Arc::new(self.build_snapshot());
        self
    }

    pub fn root(&self) -> ControlId {
        self.root
    }

    pub fn scale(&self) -> Scale {
        self.scale
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// The control that has keyboard focus, or would have it when the window does.
    pub fn focus(&self) -> Option<ControlId> {
        self.focus
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot)
    }

    pub fn set_tab_policy(&mut self, policy: TabPolicy) {
        self.tab_policy = policy;
    }

    fn node(&self, id: ControlId) -> Result<&Node, KitError> {
        self.nodes.get(&id).ok_or(KitError::NoSuchControl)
    }

    fn node_mut(&mut self, id: ControlId) -> Result<&mut Node, KitError> {
        self.nodes.get_mut(&id).ok_or(KitError::NoSuchControl)
    }

    fn insert(
        &mut self,
        parent: ControlId,
        name: String,
        bounds: Rect,
        kind: Kind,
    ) -> Result<ControlId, KitError> {
        match self.node(parent)?.kind {
            Kind::Group(GroupKind::Pane | GroupKind::Panel { .. }) => {}
            _ => return Err(KitError::BadParent),
        }
        let id = ControlId(self.next_id);
        self.next_id += 1;
        self.nodes.insert(
            id,
            Node {
                parent: Some(parent),
                children: Vec::new(),
                bounds,
                name,
                kind,
                hint: None,
            },
        );
        self.node_mut(parent)?.children.push(id);
        self.dirty = true;
        Ok(id)
    }

    pub fn add_group(
        &mut self,
        parent: ControlId,
        name: impl Into<String>,
        bounds: Rect,
    ) -> Result<ControlId, KitError> {
        self.insert(parent, name.into(), bounds, Kind::Group(GroupKind::Pane))
    }

    /// A group with a surface behind it, drawn before what it holds.
    pub fn add_panel(&mut self, parent: ControlId, spec: PanelSpec) -> Result<ControlId, KitError> {
        let kind = Kind::Group(GroupKind::Panel {
            shape: spec.shape,
            has_shadow: spec.has_shadow,
        });
        self.insert(parent, spec.name, spec.bounds, kind)
    }

    /// Static text. It takes no pointer and no keyboard, and a screen reader reads it as
    /// itself.
    pub fn add_text(&mut self, parent: ControlId, spec: TextSpec) -> Result<ControlId, KitError> {
        let text = Text {
            role: spec.role,
            text: spec.text.clone(),
            align: spec.align,
            wrap: spec.wrap,
        };
        self.insert(parent, spec.text, spec.bounds, Kind::Text(text))
    }

    pub fn add_button(
        &mut self,
        parent: ControlId,
        spec: ButtonSpec,
    ) -> Result<ControlId, KitError> {
        let button = Button::new(spec.content, spec.tone, spec.shape, spec.enabled);
        self.insert(parent, spec.name, spec.bounds, Kind::Button(button))
    }

    /// Marks a button as standing for the page that is shown, or not, without a signal.
    pub fn set_button_selected(&mut self, id: ControlId, selected: bool) -> Result<(), KitError> {
        match &mut self.node_mut(id)?.kind {
            Kind::Button(b) => b.selected = selected,
            _ => return Err(KitError::BadParent),
        }
        self.dirty = true;
        Ok(())
    }

    pub fn add_toggle(
        &mut self,
        parent: ControlId,
        spec: ToggleSpec,
    ) -> Result<ControlId, KitError> {
        let toggle = Toggle::new(
            spec.content,
            spec.role,
            spec.off_tone,
            spec.shape,
            spec.on,
            spec.enabled,
        );
        self.insert(parent, spec.name, spec.bounds, Kind::Toggle(toggle))
    }

    pub fn add_slider(
        &mut self,
        parent: ControlId,
        spec: SliderSpec,
    ) -> Result<ControlId, KitError> {
        let slider = Slider::new(spec.range, spec.value, spec.enabled);
        self.insert(parent, spec.name, spec.bounds, Kind::Slider(slider))
    }

    /// A read-only level meter: takes no pointer or keyboard focus and draws from theme tokens.
    pub fn add_meter(&mut self, parent: ControlId, spec: MeterSpec) -> Result<ControlId, KitError> {
        let meter = Meter::new(spec.value, spec.max, spec.enabled);
        self.insert(parent, spec.name, spec.bounds, Kind::Meter(meter))
    }

    /// A standalone status dot indicator: takes no pointer or keyboard focus.
    pub fn add_status_dot(
        &mut self,
        parent: ControlId,
        spec: DotSpec,
    ) -> Result<ControlId, KitError> {
        let dot = StatusDot::new(spec.tone);
        self.insert(parent, spec.name, spec.bounds, Kind::Dot(dot))
    }

    /// Moves a control, and what it holds, to the end of another group: it then draws over
    /// that group's earlier children and comes after them in the Tab order.
    pub fn reparent(&mut self, id: ControlId, parent: ControlId) -> Result<(), KitError> {
        if id == self.root {
            return Err(KitError::Root);
        }
        match self.node(parent)?.kind {
            Kind::Group(GroupKind::Pane | GroupKind::Panel { .. }) => {}
            _ => return Err(KitError::BadParent),
        }
        let mut inside = Vec::new();
        self.collect(id, &mut inside);
        if inside.contains(&parent) {
            return Err(KitError::BadParent);
        }
        let old = self.node(id)?.parent;
        if let Some(old) = old.and_then(|p| self.nodes.get_mut(&p)) {
            old.children.retain(|c| *c != id);
        }
        self.node_mut(id)?.parent = Some(parent);
        self.node_mut(parent)?.children.push(id);
        self.dirty = true;
        Ok(())
    }

    /// Removes a control and everything under it.
    pub fn remove(&mut self, id: ControlId) -> Result<(), KitError> {
        if id == self.root {
            return Err(KitError::Root);
        }
        let parent = self.node(id)?.parent;
        let mut doomed = Vec::new();
        self.collect(id, &mut doomed);
        if self.focus.is_some_and(|f| doomed.contains(&f)) {
            self.focus = None;
        }
        if self.captured.is_some_and(|c| doomed.contains(&c.id)) {
            self.captured = None;
            self.host_actions.push(HostAction::Capture(false));
        }
        for gone in &doomed {
            self.nodes.remove(gone);
        }
        if let Some(parent) = parent.and_then(|p| self.nodes.get_mut(&p)) {
            parent.children.retain(|c| *c != id);
        }
        self.refresh_focus_flags();
        self.dirty = true;
        Ok(())
    }

    fn collect(&self, id: ControlId, out: &mut Vec<ControlId>) {
        out.push(id);
        if let Some(node) = self.nodes.get(&id) {
            for child in &node.children {
                self.collect(*child, out);
            }
        }
    }

    pub fn set_bounds(&mut self, id: ControlId, bounds: Rect) -> Result<(), KitError> {
        self.node_mut(id)?.bounds = bounds;
        self.dirty = true;
        Ok(())
    }

    pub fn set_name(&mut self, id: ControlId, name: impl Into<String>) -> Result<(), KitError> {
        self.node_mut(id)?.name = name.into();
        self.dirty = true;
        Ok(())
    }

    /// Enables or disables a control. A disabled control leaves the Tab order and loses
    /// focus.
    /// Gives a control the short line shown beside the pointer while it is over it, or
    /// takes it away.
    pub fn set_hint(&mut self, id: ControlId, hint: Option<String>) -> Result<(), KitError> {
        let node = self.node_mut(id)?;
        if node.hint != hint {
            node.hint = hint;
            if self.shown_hint.is_some_and(|(shown, ..)| shown == id) {
                self.shown_hint = None;
            }
            self.dirty = true;
        }
        Ok(())
    }

    pub fn set_enabled(&mut self, id: ControlId, enabled: bool) -> Result<(), KitError> {
        let node = self.node_mut(id)?;
        if let Some(ix) = node.kind.ix_mut() {
            ix.set_enabled(enabled);
        }
        if let Kind::Meter(meter) = &mut node.kind {
            meter.enabled = enabled;
        }
        if !enabled {
            if let Kind::Slider(s) = &mut node.kind {
                s.dragging = false;
            }
            if self.focus == Some(id) {
                self.focus = None;
            }
            if self.captured.is_some_and(|c| c.id == id) {
                self.captured = None;
                self.host_actions.push(HostAction::Capture(false));
            }
        }
        self.refresh_focus_flags();
        self.dirty = true;
        Ok(())
    }

    /// Changes what a text says, and so what a screen reader reads for it.
    pub fn set_text(&mut self, id: ControlId, text: impl Into<String>) -> Result<(), KitError> {
        let text = text.into();
        let node = self.node_mut(id)?;
        match &mut node.kind {
            Kind::Text(t) => t.text.clone_from(&text),
            _ => return Err(KitError::BadParent),
        }
        node.name = text;
        self.dirty = true;
        Ok(())
    }

    pub fn set_content(&mut self, id: ControlId, content: Content) -> Result<(), KitError> {
        match &mut self.node_mut(id)?.kind {
            Kind::Button(b) => b.content = content,
            Kind::Toggle(t) => t.content = content,
            _ => return Err(KitError::BadParent),
        }
        self.dirty = true;
        Ok(())
    }

    /// Sets a toggle without telling the application, which is the one that asked.
    pub fn set_toggled(&mut self, id: ControlId, on: bool) -> Result<(), KitError> {
        match &mut self.node_mut(id)?.kind {
            Kind::Toggle(t) => t.on = on,
            _ => return Err(KitError::BadParent),
        }
        self.dirty = true;
        Ok(())
    }

    pub fn set_slider_value(&mut self, id: ControlId, value: f64) -> Result<(), KitError> {
        match &mut self.node_mut(id)?.kind {
            Kind::Slider(s) => {
                s.assign(value);
            }
            _ => return Err(KitError::BadParent),
        }
        self.dirty = true;
        Ok(())
    }

    /// Updates a read-only level meter's current value in place.
    pub fn set_meter_value(&mut self, id: ControlId, value: u32) -> Result<(), KitError> {
        let changed = match &mut self.node_mut(id)?.kind {
            Kind::Meter(meter) => meter.set_value(value),
            _ => return Err(KitError::BadParent),
        };
        if changed {
            self.dirty = true;
        }
        Ok(())
    }

    /// The window moved to a monitor of another scale.
    pub fn set_scale(&mut self, scale: Scale) {
        self.scale = scale;
        self.dirty = true;
    }

    /// The system's looks changed: light or dark, the accent, high contrast, text size.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.dirty = true;
    }

    pub fn set_viewport(&mut self, viewport: Rect) {
        self.viewport = viewport;
        if let Some(root) = self.nodes.get_mut(&self.root) {
            root.bounds = viewport;
        }
        self.dirty = true;
    }

    /// What the window must now do for the kit, oldest first.
    pub fn take_host_actions(&mut self) -> Vec<HostAction> {
        std::mem::take(&mut self.host_actions)
    }

    /// What clients were last told has the focus, or `None` while the window lacks the
    /// keyboard: what a client that has just begun listening for focus must be told.
    pub fn told_focus(&self) -> Option<ElementRef> {
        self.told_focus
    }

    /// Publishes the new automation snapshot and says what changed. Called by the window
    /// after every call into the kit.
    pub fn flush(&mut self) -> Flush {
        if !self.dirty && self.pending_events.is_empty() {
            let now = self.window_active.then(|| {
                self.snapshot
                    .focus()
                    .unwrap_or_else(|| self.snapshot.root())
            });
            if now == self.told_focus {
                return Flush {
                    automation: Vec::new(),
                    repaint: false,
                    snapshot: Arc::clone(&self.snapshot),
                };
            }
        }
        let new = Arc::new(self.build_snapshot());
        let mut automation = diff(&self.snapshot, &new);
        automation.append(&mut self.pending_events);
        let now = self
            .window_active
            .then(|| new.focus().unwrap_or_else(|| new.root()));
        if now != self.told_focus && now == Some(new.root()) {
            automation.push(AutomationEvent::FocusChanged(new.root()));
        }
        self.told_focus = now;
        self.snapshot = Arc::clone(&new);
        Flush {
            automation,
            repaint: std::mem::take(&mut self.dirty),
            snapshot: new,
        }
    }
}
