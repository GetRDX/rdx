//! The accessibility tree of the kit as plain data: what UI Automation (and so a screen
//! reader) is told of every control.
//!
//! A [`Snapshot`] is built on the UI thread after each change and handed whole to the
//! providers, which only read it. That is the one rule of the kit's threading: no
//! provider reaches the live controls. The events a client hears are the difference
//! between two snapshots ([`diff`]), so an event cannot disagree with the answers.

use std::collections::HashMap;

use super::geometry::{PxPoint, PxRect};

/// A control's identity. Ids are never reused, so a provider that outlives its control
/// finds nothing under its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ControlId(pub(crate) u64);

impl ControlId {
    pub fn value(self) -> u64 {
        self.0
    }
}

/// One element of the tree: a control. `item` is part of an element's identity and of its
/// runtime id; no control of the kit has items now, so it is always None.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ElementRef {
    pub control: ControlId,
    pub item: Option<u32>,
}

impl ElementRef {
    pub fn control(control: ControlId) -> ElementRef {
        ElementRef {
            control,
            item: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlType {
    Pane,
    Button,
    CheckBox,
    RadioButton,
    Slider,
    /// Static text.
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleState {
    Off,
    On,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RangeState {
    pub value: f64,
    pub min: f64,
    pub max: f64,
    pub small_change: f64,
    pub large_change: f64,
}

/// The patterns an element owes, each with the state it answers with. Invoke for a
/// button, Toggle for a toggle, RangeValue for a slider.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Patterns {
    pub invoke: bool,
    pub toggle: Option<ToggleState>,
    pub range_value: Option<RangeState>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ElementData {
    pub key: ElementRef,
    pub parent: Option<ElementRef>,
    pub children: Vec<ElementRef>,
    pub control_type: ControlType,
    pub name: String,
    /// A line on why it is as it is ("Premium only"): its hint, read as help text.
    pub help: String,
    pub enabled: bool,
    pub focusable: bool,
    /// Outside what can be seen. No control of the kit is now.
    pub offscreen: bool,
    /// In client pixels.
    pub bounds: PxRect,
    /// This element's place among the like elements around it, counting from 1, and how
    /// many there are: a button of a panel.
    pub position: Option<(u32, u32)>,
    pub patterns: Patterns,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    elements: Vec<ElementData>,
    index: HashMap<ElementRef, usize>,
    root: ElementRef,
    focus: Option<ElementRef>,
}

impl Snapshot {
    /// `elements` are in document order, the root first.
    pub(crate) fn new(elements: Vec<ElementData>, focus: Option<ElementRef>) -> Snapshot {
        let index = elements
            .iter()
            .enumerate()
            .map(|(i, e)| (e.key, i))
            .collect();
        let root = elements[0].key;
        Snapshot {
            elements,
            index,
            root,
            focus,
        }
    }

    pub fn root(&self) -> ElementRef {
        self.root
    }

    pub fn focus(&self) -> Option<ElementRef> {
        self.focus
    }

    pub fn get(&self, key: ElementRef) -> Option<&ElementData> {
        self.index.get(&key).map(|i| &self.elements[*i])
    }

    pub fn elements(&self) -> &[ElementData] {
        &self.elements
    }

    pub fn parent(&self, key: ElementRef) -> Option<ElementRef> {
        self.get(key)?.parent
    }

    pub fn first_child(&self, key: ElementRef) -> Option<ElementRef> {
        self.get(key)?.children.first().copied()
    }

    pub fn last_child(&self, key: ElementRef) -> Option<ElementRef> {
        self.get(key)?.children.last().copied()
    }

    fn sibling(&self, key: ElementRef, forward: bool) -> Option<ElementRef> {
        let siblings = &self.get(self.get(key)?.parent?)?.children;
        let at = siblings.iter().position(|s| *s == key)?;
        if forward {
            siblings.get(at + 1).copied()
        } else {
            at.checked_sub(1).and_then(|i| siblings.get(i)).copied()
        }
    }

    pub fn next_sibling(&self, key: ElementRef) -> Option<ElementRef> {
        self.sibling(key, true)
    }

    pub fn previous_sibling(&self, key: ElementRef) -> Option<ElementRef> {
        self.sibling(key, false)
    }

    /// The element under a point: the last element in document order that holds the point.
    pub fn element_at(&self, p: PxPoint) -> ElementRef {
        self.elements
            .iter()
            .rev()
            .find(|e| !e.offscreen && e.bounds.contains(p))
            .map_or(self.root, |e| e.key)
    }

    /// Whether an action is one this element can take now. The kit applies the same rule
    /// when it carries the action out, on the UI thread.
    pub fn check(&self, action: &Action) -> Result<(), ActionError> {
        let element = self.get(action.target()).ok_or(ActionError::Unavailable)?;
        let owed = match action {
            Action::Invoke(_) => element.patterns.invoke,
            Action::Toggle(_) => element.patterns.toggle.is_some(),
            Action::SetValue(..) => element.patterns.range_value.is_some(),
            Action::SetFocus(_) => element.focusable,
        };
        if !owed {
            return Err(ActionError::NotSupported);
        }
        if !element.enabled {
            return Err(ActionError::NotEnabled);
        }
        if let Action::SetValue(_, v) = action {
            let range = element
                .patterns
                .range_value
                .ok_or(ActionError::NotSupported)?;
            if !(range.min..=range.max).contains(v) {
                return Err(ActionError::InvalidArgument);
            }
        }
        Ok(())
    }
}

/// What a client asks an element to do. Each runs on the UI thread, after the provider
/// checked it against the snapshot it answers from.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Invoke(ElementRef),
    Toggle(ElementRef),
    SetValue(ElementRef, f64),
    SetFocus(ElementRef),
}

impl Action {
    pub fn target(&self) -> ElementRef {
        match self {
            Action::Invoke(e)
            | Action::Toggle(e)
            | Action::SetValue(e, _)
            | Action::SetFocus(e) => *e,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionError {
    /// The element is gone.
    Unavailable,
    NotEnabled,
    NotSupported,
    InvalidArgument,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PropertyValue {
    Bool(bool),
    Int(i32),
    Float(f64),
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Property {
    Name,
    IsEnabled,
    ToggleState,
    RangeValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StructureChange {
    ChildAdded,
    ChildRemoved,
}

/// What the kit tells clients that are listening.
#[derive(Clone, Debug, PartialEq)]
pub enum AutomationEvent {
    FocusChanged(ElementRef),
    Invoked(ElementRef),
    PropertyChanged {
        element: ElementRef,
        property: Property,
        old: PropertyValue,
        new: PropertyValue,
    },
    Structure {
        parent: ElementRef,
        child: ElementRef,
        change: StructureChange,
    },
}

fn toggle_int(state: ToggleState) -> i32 {
    match state {
        ToggleState::Off => 0,
        ToggleState::On => 1,
    }
}

fn changed(
    out: &mut Vec<AutomationEvent>,
    element: ElementRef,
    property: Property,
    old: PropertyValue,
    new: PropertyValue,
) {
    if old != new {
        out.push(AutomationEvent::PropertyChanged {
            element,
            property,
            old,
            new,
        });
    }
}

fn diff_properties(out: &mut Vec<AutomationEvent>, old: &ElementData, new: &ElementData) {
    let key = new.key;
    changed(
        out,
        key,
        Property::Name,
        PropertyValue::Text(old.name.clone()),
        PropertyValue::Text(new.name.clone()),
    );
    changed(
        out,
        key,
        Property::IsEnabled,
        PropertyValue::Bool(old.enabled),
        PropertyValue::Bool(new.enabled),
    );
    if let (Some(a), Some(b)) = (old.patterns.toggle, new.patterns.toggle) {
        let (a, b) = (toggle_int(a), toggle_int(b));
        changed(
            out,
            key,
            Property::ToggleState,
            PropertyValue::Int(a),
            PropertyValue::Int(b),
        );
    }
    if let (Some(a), Some(b)) = (old.patterns.range_value, new.patterns.range_value) {
        changed(
            out,
            key,
            Property::RangeValue,
            PropertyValue::Float(a.value),
            PropertyValue::Float(b.value),
        );
    }
}

/// The events that take a client from the old tree to the new one: structure first, then
/// property and state changes in document order, then the focus.
pub fn diff(old: &Snapshot, new: &Snapshot) -> Vec<AutomationEvent> {
    let mut out = Vec::new();
    for element in new.elements() {
        if let (None, Some(parent)) = (old.get(element.key), element.parent) {
            if old.get(parent).is_some() {
                out.push(AutomationEvent::Structure {
                    parent,
                    child: element.key,
                    change: StructureChange::ChildAdded,
                });
            }
        }
    }
    for element in old.elements() {
        if let (None, Some(parent)) = (new.get(element.key), element.parent) {
            if new.get(parent).is_some() {
                out.push(AutomationEvent::Structure {
                    parent,
                    child: element.key,
                    change: StructureChange::ChildRemoved,
                });
            }
        }
    }
    for element in new.elements() {
        if let Some(before) = old.get(element.key) {
            diff_properties(&mut out, before, element);
        }
    }
    if let Some(focus) = new.focus() {
        if old.focus() != Some(focus) {
            out.push(AutomationEvent::FocusChanged(focus));
        }
    }
    out
}
