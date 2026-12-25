//! The update card's element, drawn with the shared [`Kit`] at the foot of the page's pane,
//! above the told line, as the told line is: a band split from the page by a hairline, no
//! shadow and no corners. Every colour and size comes from the kit.

use super::{Card, Face};
use crate::commands;
use crate::kit::{Kit, Press, Voice, size};
use gpui::{
    AnyElement, FocusHandle, Hsla, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, div,
};
use rdx_app_chrome::hub::Mark;
use rdx_words::{app_shell, interface};

/// The card's buttons' focus handles (Tab stops), kept for the window's life.
pub struct CardFocus {
    pub update: FocusHandle,
    pub later: FocusHandle,
    pub retry: FocusHandle,
    pub dismiss: FocusHandle,
}

/// What the card's buttons do.
pub struct CardPresses {
    pub update: Press,
    pub later: Press,
    pub retry: Press,
    pub dismiss: Press,
}

/// The card: a group named "Update" holding its face. `voice` is how its news is said
/// ([`Card::news`]); the rest of its words are read where a reader comes to them.
pub fn card(
    kit: &Kit,
    card: &Card,
    voice: Voice,
    focus: &CardFocus,
    presses: CardPresses,
    is_narrow: bool,
) -> AnyElement {
    let parts: Vec<AnyElement> = match &card.face {
        Face::Offer { title, failure } => {
            let title_voice = if failure.is_some() {
                Voice::Plain
            } else {
                voice
            };
            let mut parts = lead(kit, &card.face, title, title_voice);
            if let Some(failure) = failure {
                parts.push(kit.status_line(
                    "update-failure",
                    Mark::Failure,
                    SharedString::from(failure.clone()),
                    voice,
                ));
            }
            let mut buttons = Vec::new();
            if commands::can_update_app() {
                buttons.push(kit.tracked_button(
                    "update-app",
                    app_shell::INSTALL_AND_RELAUNCH.into(),
                    kit.primary_button_look("bg/raised"),
                    &focus.update,
                    Some(presses.update),
                ));
            }
            buttons.push(button(
                kit,
                "update-later",
                app_shell::LATER,
                &focus.later,
                presses.later,
            ));
            parts.push(row(kit, buttons));
            parts
        }
        Face::Installing { title } => {
            let mut parts = lead(kit, &card.face, title, Voice::Plain);
            parts.push(kit.status_line(
                "update-installing",
                Mark::Progress,
                interface::UPDATE_INSTALLING.into(),
                voice,
            ));
            parts
        }
        Face::CheckFailed { sentence } => vec![
            kit.status_line(
                "update-check-failed",
                Mark::Failure,
                (*sentence).into(),
                voice,
            ),
            row(
                kit,
                vec![
                    button(
                        kit,
                        "update-retry",
                        app_shell::RETRY,
                        &focus.retry,
                        presses.retry,
                    ),
                    button(
                        kit,
                        "update-dismiss",
                        app_shell::DISMISS,
                        &focus.dismiss,
                        presses.dismiss,
                    ),
                ],
            ),
        ],
    };
    div()
        .id("update-card")
        .role(Role::Group)
        .aria_label(interface::UPDATE_CARD)
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap(size(kit.metrics.space_s))
        .px(kit.pane_padding_x(is_narrow))
        .py(size(kit.metrics.space_m))
        .border_t(size(kit.metrics.rule_hairline))
        .border_color(kit.colour("border/strong"))
        .bg(kit.colour("bg/raised"))
        .children(parts)
        .into_any_element()
}

/// The offer's title, said as `voice` says.
fn heading(kit: &Kit, title: &str, voice: Voice) -> AnyElement {
    voiced(
        kit,
        "update-title",
        title.to_owned().into(),
        kit.colour("fg/primary"),
        voice,
    )
}

/// The title of an offer or of the update under way, then the face's note where it has one
/// ([`Face::note`]): what the update changes, or on Linux how to update instead.
fn lead(kit: &Kit, face: &Face, title: &str, title_voice: Voice) -> Vec<AnyElement> {
    let mut parts = vec![heading(kit, title, title_voice)];
    if let Some(note) = face.note() {
        parts.push(
            kit.sentence(
                "update-note",
                note.into(),
                kit.types.meta,
                kit.colour("fg/secondary"),
            )
            .into_any_element(),
        );
    }
    parts
}

/// Words in `ink` in the row title's type, read as `voice` says, as the kit's status line reads
/// its words.
fn voiced(kit: &Kit, id: &'static str, words: SharedString, ink: Hsla, voice: Voice) -> AnyElement {
    match voice {
        Voice::Plain => kit.sentence(id, words, kit.types.row_title, ink),
        Voice::Told => kit
            .sentence(id, words, kit.types.row_title, ink)
            .a11y_synthetic_children(crate::a11y::mark_told),
        Voice::Ambient => kit
            .sentence(id, words, kit.types.row_title, ink)
            .a11y_synthetic_children(crate::a11y::mark_ambient),
        Voice::Held => kit
            .typed(
                div().id(id).role(Role::Label).text_color(ink),
                kit.types.row_title,
            )
            .child(words),
    }
    .into_any_element()
}

fn button(
    kit: &Kit,
    id: &'static str,
    label: &'static str,
    focus: &FocusHandle,
    on_press: Press,
) -> AnyElement {
    kit.tracked_button(
        id,
        label.into(),
        kit.sheet_button_look(),
        focus,
        Some(on_press),
    )
}

fn row(kit: &Kit, buttons: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(size(kit.metrics.space_s))
        .children(buttons)
        .into_any_element()
}
