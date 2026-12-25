//! The hub's five text fields, made once with the window and kept for its life, as the hub
//! expects: what a person typed stays while the blocks around a field are drawn again.

use crate::appearance::{Appearance, colour};
use crate::hub::HubEvent;
use gpui::{App, AppContext, Entity, Role, SharedString, Window};
use gpui_base::input::{InputAccessibility, InputEditorStyle, InputState};
use rdx_app::look::resolve::Resolved;
use rdx_app_chrome::hub::Field;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use zeroize::Zeroizing;

const ALL: [Field; 5] = [
    Field::Email,
    Field::Code,
    Field::Password,
    Field::PasswordAgain,
    Field::PairingName,
];

pub struct Fields {
    inputs: Rc<Inputs>,
    /// The name each field was last given for accessibility: its block's label.
    named: RefCell<HashMap<Field, SharedString>>,
}

impl Fields {
    /// The fields, styled from the window's look. The two password fields show dots and give
    /// assistive technology no value.
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let style = editor_style(&cx.global::<Appearance>().resolved(window));
        let inputs = ALL
            .into_iter()
            .map(|field| {
                let style = style.clone();
                let input = cx.new(|cx| {
                    let mut input = InputState::new(window, cx).masked(is_concealed(field));
                    input.set_editor_style(style);
                    input
                });
                (field, input)
            })
            .collect();
        Self {
            inputs: Rc::new(Inputs(inputs)),
            named: RefCell::default(),
        }
    }

    pub fn input(&self, field: Field) -> &Entity<InputState> {
        self.inputs.input(field)
    }

    /// Every field with its input, for the window to hear Enter in each.
    pub fn each(&self) -> impl Iterator<Item = (Field, &Entity<InputState>)> {
        ALL.into_iter().map(|field| (field, self.input(field)))
    }

    /// The fields themselves, for a press to read when it happens.
    pub(super) fn inputs(&self) -> Rc<Inputs> {
        self.inputs.clone()
    }

    /// Empties the fields a [`HubEvent::ClearFields`] names; any other event changes nothing.
    pub fn apply(&self, event: &HubEvent, window: &mut Window, cx: &mut App) {
        let HubEvent::ClearFields(cleared) = event else {
            return;
        };
        for field in cleared {
            self.input(*field)
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// The look changed: every field takes its colours from the resolver again.
    pub fn restyle(&self, resolved: &Resolved, cx: &mut App) {
        let style = editor_style(resolved);
        for input in self.inputs.0.values() {
            let style = style.clone();
            input.update(cx, |input, cx| {
                input.set_editor_style(style);
                cx.notify();
            });
        }
    }

    /// Names `field` for accessibility by its block's label, when that label is new.
    pub(super) fn name(&self, field: Field, label: &str, cx: &mut App) {
        let mut named = self.named.borrow_mut();
        if named.get(&field).is_some_and(|known| known == label) {
            return;
        }
        let label = SharedString::from(label.to_owned());
        named.insert(field, label.clone());
        drop(named);
        let concealed = is_concealed(field);
        let role = if concealed {
            Role::PasswordInput
        } else {
            Role::TextInput
        };
        self.input(field).update(cx, |input, _| {
            input.set_accessibility(
                InputAccessibility::new(Some(role))
                    .with_label(Some(label))
                    .with_value_exposed(!concealed),
            )
        });
    }
}

pub(super) struct Inputs(HashMap<Field, Entity<InputState>>);

impl Inputs {
    fn input(&self, field: Field) -> &Entity<InputState> {
        &self.0[&field]
    }

    /// SECRET: what `field` holds now, read at the moment it is needed.
    pub(super) fn text(&self, field: Field, cx: &App) -> Zeroizing<String> {
        Zeroizing::new(self.input(field).read(cx).text().to_string())
    }
}

fn is_concealed(field: Field) -> bool {
    matches!(field, Field::Password | Field::PasswordAgain)
}

/// The search field's colours (`crate::home`): the look's selected fill under the glyphs, and
/// the words in `fg/primary`, since `InputEditorStyle` has no ink for selected text.
fn editor_style(resolved: &Resolved) -> InputEditorStyle {
    let colour = |token: &str| colour(resolved.colour(token));
    InputEditorStyle {
        foreground: colour("fg/primary"),
        muted_foreground: colour("fg/muted"),
        background: colour("bg/raised"),
        border: colour("border/strong"),
        selection: colour("bg/selected"),
        caret: colour("fg/primary"),
        ..InputEditorStyle::default()
    }
}
