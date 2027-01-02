//! The pairing sheet's drawing, from its [`Face`] alone, over the shared [`crate::sheet`]. The
//! code field is an element of the sheet's own, not a text input: it shows only what the core
//! reports, and every key it takes is handed to the window, which passes it to the core.

use super::state::Face;
use super::{announced_progress, field_name};
use crate::a11y::push_told_words;
use crate::appearance::{colour, rem};
use crate::kit::{Kit, Press, RADIUS_CONTROL, RADIUS_RING, Voice, size};
use crate::sheet::{self, Modal, Parts};
use crate::text_input as input;
use gpui::{
    AnyElement, App, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyBinding,
    KeyDownEvent, MouseButton, ParentElement, Role, SharedString, StatefulInteractiveElement,
    Styled, Window, div, prelude::*, px,
};
use rdx_app_chrome::connect;
use rdx_words::{app, app_shell, interface};
use std::rc::Rc;

gpui::actions!(rdx_interface, [CodeBackspace, CodeSubmit, CodePaste]);

/// The key context the code field gives its bindings in.
pub const KEY_CONTEXT: &str = "PairingCode";

/// Paste is Cmd+V on macOS, Ctrl+V elsewhere.
#[cfg(target_os = "macos")]
const PASTE_KEY: &str = "cmd-v";
#[cfg(not(target_os = "macos"))]
const PASTE_KEY: &str = "ctrl-v";

const PROGRESS_WIDTH: u16 = 96;
/// The caret beside the code, in pixels.
const CARET_WIDTH: f32 = 2.;

/// The field's bindings: Backspace, Enter and Paste, given in its own key context.
pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", CodeBackspace, context),
        KeyBinding::new("enter", CodeSubmit, context),
        KeyBinding::new(PASTE_KEY, CodePaste, context),
    ]);
}

/// A key the field was given, for the window to read and pass on.
pub type OnKey = Rc<dyn Fn(&KeyDownEvent, &mut Window, &mut App)>;

/// What the sheet's controls do.
pub struct Handlers {
    pub on_key: OnKey,
    pub on_backspace: Press,
    pub on_paste: Press,
    pub on_submit: Press,
    pub on_retry: Press,
    pub on_cancel: Press,
}

pub fn pairing_sheet(
    kit: &Kit,
    modal: &Modal,
    face: &Face,
    field: &FocusHandle,
    handlers: Handlers,
    voice: Voice,
    window: &Window,
) -> AnyElement {
    let title = SharedString::from(app::enter_code(face.name));
    let hint = kit.sentence(
        "pairing-hint",
        interface::pairing_code_hint(face.name).into(),
        kit.types.meta,
        kit.colour("fg/secondary"),
    );
    let paste_btn = kit.button(
        "pairing-paste",
        interface::PASTE_CODE.into(),
        interface::PASTE_CODE.into(),
        kit.sheet_button_look(),
        face.accepts_input.then(|| handlers.on_paste.clone()),
    );
    let input_row = div()
        .flex()
        .items_center()
        .gap(size(kit.metrics.space_s))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(code_field(kit, face, field, &handlers, window)),
        )
        .child(paste_btn)
        .into_any_element();
    let mut body = vec![hint.into_any_element(), input_row];
    if face.is_pairing {
        // The sheet's one told line is its failure where it has one.
        let working_voice = if face.failure.is_some() {
            Voice::Plain
        } else {
            voice
        };
        body.push(working(kit, working_voice));
    }
    if let Some(failure) = face.failure {
        body.push(failure_line(kit, failure, voice));
    }
    let primary = if face.is_not_started {
        sheet::primary_button(
            kit,
            "retry",
            connect::retry_label().into(),
            Some(handlers.on_retry.clone()),
        )
    } else {
        let on_submit = face.can_submit.then(|| handlers.on_submit.clone());
        sheet::primary_button(kit, "pair", app::PAIR.into(), on_submit)
    };
    let cancel = kit.button(
        "cancel",
        app::CANCEL.into(),
        app::CANCEL.into(),
        kit.sheet_button_look(),
        Some(handlers.on_cancel.clone()),
    );
    sheet::sheet(
        kit,
        modal,
        Parts {
            id: "pairing",
            title,
            body,
            actions: vec![cancel, primary],
            heading: None,
            first: field.clone(),
            on_cancel: handlers.on_cancel,
        },
    )
}

/// The code field: named by the sheet's title and the typed characters spelled out and counted
/// ([`field_name`]), with the told live region that says each change ([`announced_progress`])
/// as its child. It shows the core's `shown` in the mono face, or the code's form in muted ink
/// while empty, and a caret while it takes keys. A field shows its focus however it got it, so
/// its ring follows focus, as the search field's does.
fn code_field(
    kit: &Kit,
    face: &Face,
    field: &FocusHandle,
    handlers: &Handlers,
    window: &Window,
) -> AnyElement {
    let announced = announced_progress(face);
    let is_focused = field.is_focused(window);
    let is_empty = face.shown.is_empty();
    let (words, ink) = if is_empty {
        (
            SharedString::from(app::CODE_PLACEHOLDER),
            kit.colour("fg/muted"),
        )
    } else {
        // Drawn and spoken only, as the core reports it.
        (
            SharedString::from(face.shown.to_owned()),
            kit.colour("fg/primary"),
        )
    };
    let ground = if face.accepts_input {
        kit.colour("bg/raised")
    } else {
        kit.colour("bg/sunken")
    };
    let ring = colour(kit.resolved.focus_ring_on("bg/raised"));
    let on_key = handlers.on_key.clone();
    let on_backspace = handlers.on_backspace.clone();
    let on_paste = handlers.on_paste.clone();
    let on_paste_from_menu = handlers.on_paste.clone();
    let on_submit = handlers.on_submit.clone();
    let focus_on_click = field.clone();
    let lead = kit.types.lead;
    let has_caret = is_focused && face.accepts_input;
    let caret_color = kit.colour("fg/primary");
    let make_caret = || {
        div()
            .w(px(CARET_WIDTH))
            .h(rem(lead.size))
            .flex_none()
            .bg(caret_color)
    };
    div()
        .rounded(size(RADIUS_RING))
        .border(size(kit.metrics.rule_heavy))
        .border_color(if is_focused {
            ring
        } else {
            kit.colour("bg/raised")
        })
        .child(
            div()
                .id("code")
                .role(Role::Group)
                .aria_label(field_name(face))
                .a11y_synthetic_children(move |builder| {
                    if let Some(words) = &announced {
                        push_told_words(builder, "rdx-code-progress", words);
                    }
                })
                .track_focus(field)
                .key_context(KEY_CONTEXT)
                .on_key_down(move |event, window, cx| on_key(event, window, cx))
                .on_action(move |_: &CodeBackspace, window, cx| on_backspace(window, cx))
                .on_action(move |_: &CodePaste, window, cx| on_paste(window, cx))
                // Edit > Paste (macOS) sends the text input's own Paste, and the field takes it as
                // it takes its key: the menu item is enabled here and does what Cmd+V does.
                .on_action(move |_: &input::Paste, window, cx| on_paste_from_menu(window, cx))
                .on_action(move |_: &CodeSubmit, window, cx| on_submit(window, cx))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    window.focus(&focus_on_click, cx)
                })
                .min_h(rem(kit.metrics.target))
                .rounded(size(RADIUS_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(1.))
                .border(size(kit.metrics.rule_hairline))
                .border_color(kit.colour("border/strong"))
                .bg(ground)
                .font_family(kit.faces.mono)
                .text_size(rem(lead.size))
                .font_weight(FontWeight(f32::from(lead.weight)))
                .text_color(ink)
                .when(has_caret && is_empty, |field| field.child(make_caret()))
                .child(words)
                .when(has_caret && !is_empty, |field| field.child(make_caret())),
        )
        .into_any_element()
}

/// The code's status and progress bar, read as `voice` says (held until the keyboard settles).
fn working(kit: &Kit, voice: Voice) -> AnyElement {
    let progress = kit.resolved.status("progress");
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(size(kit.metrics.space_m))
        .child(
            div()
                .flex()
                .items_center()
                .gap(size(kit.metrics.space_s))
                .child(kit.mark(colour(progress.mark)))
                .child(kit.voiced_sentence(
                    "working",
                    app_shell::WORKING.into(),
                    kit.types.label,
                    colour(progress.words),
                    voice,
                )),
        )
        .child(kit.progress_bar(
            "pairing-progress",
            "pairing-slide",
            app_shell::WORKING,
            PROGRESS_WIDTH,
        ))
        .into_any_element()
}

/// The core's sentence for a code the host did not take, or that pairing could not begin,
/// with the failure mark, as a told live region read as `voice` says.
fn failure_line(kit: &Kit, sentence: &str, voice: Voice) -> AnyElement {
    let failure = kit.resolved.status("failure");
    div()
        .flex()
        .items_center()
        .gap(size(kit.metrics.space_s))
        .child(kit.mark(colour(failure.mark)))
        .child(
            kit.voiced_sentence(
                "pairing-failure",
                SharedString::from(sentence.to_owned()),
                kit.types.body,
                colour(failure.words),
                voice,
            )
            .flex_1()
            .min_w_0(),
        )
        .into_any_element()
}
