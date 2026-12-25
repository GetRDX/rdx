//! The controls a block holds: buttons, switches and menus. Each keeps the reserved focus ring,
//! is pressed by mouse, keyboard or a screen reader's Click, and is drawn disabled (marked so,
//! out of the Tab order, taking no click) when it cannot be used. Hover changes a colour only.
//! The accent is the state of a control (an accent button, a switch that is on, the choice
//! made); status colours are kept for the state of the world.

use super::paint::Painter;
use super::rules::{Dispatch, Place, dispatch, pressed_act};
use crate::a11y::mark_disabled;
use crate::appearance::{colour, rem};
use crate::hub::HubRunner;
use crate::kit::{ChoiceLook, Press, RADIUS_CONTROL, arrowed, size};
use gpui::{
    AccessibleAction, AnyElement, App, AppContext, Context, Entity, Hsla, InteractiveElement,
    IntoElement, ParentElement, Rems, Render, Role, SharedString, StatefulInteractiveElement,
    Styled, Toggled, Window, div, prelude::*,
};
use rdx_app::look::resolve::Block as Framed;
use rdx_app_chrome::hub::{Control, Field, Page};
use std::rc::Rc;

const HINT_WIDTH: u16 = 320;

/// What a control sits on, which sets its ring and its plain ink.
#[derive(Clone, Copy)]
pub(super) enum Ground {
    Page,
    /// An elevated panel (`bg/raised`) in normal mode.
    Elevated,
    /// The page's inverted block (used under high contrast / forced colours).
    Inverse,
}

/// How an enabled control is pressed, or that it is disabled.
enum Use {
    Pressed(Press),
    /// Enabled, but a press changes nothing: the choice already made.
    Idle,
    Disabled,
}

impl Painter<'_> {
    pub(super) fn control(
        &self,
        place: Place,
        control: &Control,
        ground: Ground,
        name: &str,
    ) -> AnyElement {
        match control {
            Control::Button {
                label,
                is_accent,
                hint,
                ..
            } => self.button(place, control, label, *is_accent, hint.as_deref(), ground),
            Control::Switch { on, .. } => self.switch(place, control, *on, name, ground),
            Control::Menu {
                items, selected, ..
            } => self.menu(place, control, items, *selected, name, ground),
        }
    }

    fn use_of(&self, place: Place, control: &Control) -> Use {
        let is_enabled = match control {
            Control::Switch { enabled, .. }
            | Control::Button { enabled, .. }
            | Control::Menu { enabled, .. } => *enabled,
        };
        match dispatch(control, place.option) {
            Some(sent) => Use::Pressed(self.press(place, control, sent)),
            None if is_enabled => Use::Idle,
            None => Use::Disabled,
        }
    }

    /// The press: the control takes the keyboard (a screen reader's Click does not move it
    /// there by itself), the surface keeps what was pressed for its next drawing and its owner
    /// hears of it, then the hub hears of it with the fields read now.
    fn press(&self, place: Place, control: &Control, sent: Dispatch) -> Press {
        let runner = self.surface.runner.clone();
        let inputs = self.surface.fields.inputs();
        let page = self.surface.page;
        let handle = self.placed.get(&place).cloned();
        let on_act = self.on_act.cloned();
        let pressed = self.pressed.clone();
        let act = pressed_act(control, &sent).clone();
        Rc::new(move |window, cx| {
            if let Some(handle) = &handle {
                window.focus(handle, cx);
            }
            pressed.set(Some(act.clone()));
            if let Some(on_act) = &on_act {
                on_act(&act, window, cx);
            }
            send(page, &sent, &runner, &inputs, window, cx);
        })
    }

    /// A control's own element made a stop: focusable and pressed when enabled; disabled ones
    /// keep only a focus they already hold, and are said to be unavailable.
    fn stop(
        &self,
        element: gpui::Stateful<gpui::Div>,
        place: Place,
        used: Use,
    ) -> gpui::Stateful<gpui::Div> {
        let handle = self.placed.get(&place);
        let keeps_focus = handle.is_some_and(|handle| handle.is_focused(self.window));
        match used {
            Use::Pressed(on_press) => {
                let on_click = on_press.clone();
                element
                    .cursor_pointer()
                    .when_some(handle, |element, handle| element.track_focus(handle))
                    .on_click(move |_, window, cx| on_click(window, cx))
                    .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                        on_press(window, cx)
                    })
            }
            Use::Idle => element.when_some(handle, |element, handle| element.track_focus(handle)),
            Use::Disabled => element
                .when_some(handle.filter(|_| keeps_focus), |element, handle| {
                    element.track_focus(handle)
                })
                .a11y_synthetic_children(mark_disabled),
        }
    }

    fn ring_on(&self, ground: Ground) -> Hsla {
        colour(match ground {
            Ground::Page => self.resolved.focus_ring_on("bg/base"),
            Ground::Elevated => self.resolved.focus_ring_on("bg/raised"),
            Ground::Inverse => self.resolved.focus_ring_in(Framed::Inverse),
        })
    }

    /// The plain ink of a control on `ground`.
    fn ink_on(&self, ground: Ground) -> Hsla {
        match ground {
            Ground::Page | Ground::Elevated => self.colour("fg/primary"),
            Ground::Inverse => colour(self.resolved.frame(Framed::Inverse).ink),
        }
    }

    /// A button: the accent one framed as the look's accent block, the others subtle filled
    /// buttons with crisp borders. Its hint shows beside the pointer and is its accessible
    /// description, so a disabled button still says why.
    fn button(
        &self,
        place: Place,
        control: &Control,
        label: &str,
        is_accent: bool,
        hint: Option<&str>,
        ground: Ground,
    ) -> AnyElement {
        let used = self.use_of(place, control);
        let is_enabled = !matches!(used, Use::Disabled);
        let label = SharedString::from(label.to_owned());
        let ring = self.ring_on(ground);
        let look = if !is_enabled {
            self.disabled_button_look(ring)
        } else if is_accent {
            self.accent_button_look(ring)
        } else {
            match ground {
                Ground::Page => self.page_button_look(),
                Ground::Elevated => self.sheet_button_look(),
                Ground::Inverse => self.framed_button_look(Framed::Inverse),
            }
        };
        let hint = hint.map(|hint| SharedString::from(hint.to_owned()));
        // The name a screen reader says: the button's spoken name where its label alone does
        // not say what it acts on (issue 713). The label is drawn either way.
        let spoken = control
            .spoken()
            .map_or_else(|| label.clone(), |name| SharedString::from(name.to_owned()));
        let element = div()
            .id(("control", place.control))
            .role(Role::Button)
            .aria_label(spoken)
            .when_some(hint.clone(), |button, hint| {
                let tip = self.hint_look(hint.clone());
                button
                    .aria_description(hint)
                    .tooltip(move |_, cx| cx.new(|_| tip.clone()).into())
            });
        self.button_element(self.stop(element, place, used), label, look)
    }

    fn hint_look(&self, words: SharedString) -> Hint {
        Hint {
            words,
            text_size: rem(self.types.meta.size),
            family: self.faces.sans.into(),
            ink: self.colour("fg/primary"),
            ground: self.colour("bg/raised"),
            border: self.colour("border/strong"),
            padding: size(self.metrics.space_s),
            hairline: size(self.metrics.rule_hairline),
            width: rem(HINT_WIDTH),
        }
    }

    /// A switch, named by its card's title, with its state said as on or off. On, its track
    /// takes the accent and its knob stands at the end.
    fn switch(
        &self,
        place: Place,
        control: &Control,
        on: bool,
        name: &str,
        ground: Ground,
    ) -> AnyElement {
        let used = self.use_of(place, control);
        let is_enabled = !matches!(used, Use::Disabled);
        let element = div()
            .id(("control", place.control))
            .role(Role::Switch)
            .aria_label(SharedString::from(name.to_owned()))
            .aria_toggled(if on { Toggled::True } else { Toggled::False });
        self.ringed(self.stop(element, place, used), self.ring_on(ground))
            .flex_none()
            .child(self.switch_face(on, is_enabled, self.ink_on(ground)))
            .into_any_element()
    }

    /// A menu as one choice among its items: a radio group named by its card's title, each
    /// item a radio button that says whether it is the one chosen.
    fn menu(
        &self,
        place: Place,
        control: &Control,
        items: &[String],
        selected: usize,
        name: &str,
        ground: Ground,
    ) -> AnyElement {
        let options = items.iter().enumerate().map(|(option, item)| {
            let place = Place { option, ..place };
            self.choice(
                place,
                control,
                items.len(),
                item,
                option == selected,
                ground,
            )
        });
        div()
            .id(("control", place.control))
            .role(Role::RadioGroup)
            .aria_label(SharedString::from(name.to_owned()))
            // AccessKit puts the set size on the container and a 0-based index on each item.
            .aria_size_of_set(items.len())
            .flex()
            .flex_wrap()
            .gap(size(self.metrics.space_s))
            .children(options)
            .into_any_element()
    }

    /// One choice of a menu, a radio button. The arrow keys move the keyboard to the
    /// neighbouring choice and choose it, as a radio group's do; only the choice made is a Tab
    /// stop ([`super::rules::stops`]).
    fn choice(
        &self,
        place: Place,
        control: &Control,
        count: usize,
        item: &str,
        is_chosen: bool,
        ground: Ground,
    ) -> AnyElement {
        let used = self.use_of(place, control);
        let is_enabled = !matches!(used, Use::Disabled);
        let element = div()
            .id(("option", place.option))
            .role(Role::RadioButton)
            .aria_label(SharedString::from(item.to_owned()))
            .aria_toggled(if is_chosen {
                Toggled::True
            } else {
                Toggled::False
            })
            .aria_position_in_set(place.option);
        let element = arrowed(element, place.option, count, |to| {
            let sent = dispatch(control, to)?;
            Some(self.press(
                Place {
                    option: to,
                    ..place
                },
                control,
                sent,
            ))
        });
        self.choice_face(
            self.stop(element, place, used),
            SharedString::from(item.to_owned()),
            ChoiceLook {
                is_chosen,
                is_enabled,
                ink: self.ink_on(ground),
                ring: self.ring_on(ground),
            },
        )
        .into_any_element()
    }
}

/// Hands a press to the hub, with what its fields hold now. No borrow of a field is held
/// across the runner's update.
pub(super) fn send(
    page: Page,
    sent: &Dispatch,
    runner: &Entity<HubRunner>,
    inputs: &super::fields::Inputs,
    window: &mut Window,
    cx: &mut App,
) {
    match sent {
        Dispatch::Act(act) => {
            let email = inputs.text(Field::Email, cx);
            let code = inputs.text(Field::Code, cx);
            runner.update(cx, |runner, cx| {
                runner.act(page, act.clone(), &email, &code, window, cx)
            });
        }
        Dispatch::SetPassword => {
            let first = inputs.text(Field::Password, cx);
            let again = inputs.text(Field::PasswordAgain, cx);
            runner.update(cx, |runner, cx| {
                runner.set_password(page, &first, &again, cx)
            });
        }
        Dispatch::SaveRename => {
            let name = inputs.text(Field::PairingName, cx);
            runner.update(cx, |runner, cx| runner.set_pairing_name(&name, cx));
        }
    }
}

/// A button's hint beside the pointer: words only, nothing in it takes focus.
#[derive(Clone)]
struct Hint {
    words: SharedString,
    text_size: Rems,
    family: SharedString,
    ink: Hsla,
    ground: Hsla,
    border: Hsla,
    padding: gpui::Pixels,
    hairline: gpui::Pixels,
    width: Rems,
}

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(self.width)
            .p(self.padding)
            .rounded(size(RADIUS_CONTROL))
            .border(self.hairline)
            .border_color(self.border)
            .bg(self.ground)
            .text_color(self.ink)
            .text_size(self.text_size)
            .font_family(self.family.clone())
            .child(self.words.clone())
    }
}
