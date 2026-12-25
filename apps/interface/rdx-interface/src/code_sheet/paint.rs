//! The code sheet's drawing over the shared [`crate::sheet`]: its line ([`Line`]) as a status mark
//! beside its words, a live region (told, or ambient for an expiry), then This PC's pairing section
//! as the block renderer drew it, and Close at its foot.

use super::Line;
use crate::a11y::{mark_ambient, mark_told};
use crate::appearance::colour;
use crate::kit::{Kit, Press, size};
use crate::sheet::{self, Modal, Parts};
use gpui::{
    AnyElement, FocusHandle, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use rdx_words::{app, app_shell};

/// What the sheet holds besides its line.
pub struct Sheet {
    /// The section, drawn by the block renderer.
    pub section: AnyElement,
    /// The sheet's title, which takes the keyboard as the sheet opens and where nothing else in
    /// it can hold it. It is no Tab stop.
    pub heading: FocusHandle,
    pub close: FocusHandle,
    pub on_close: Press,
    /// The line's words reach its live region in this drawing (`crate::live`).
    pub is_line_spoken: bool,
}

pub fn code_sheet(kit: &Kit, modal: &Modal, line: &Line, parts: Sheet) -> AnyElement {
    let title = SharedString::from(app_shell::SECTION_PAIRING);
    let mut body: Vec<AnyElement> = line_of(kit, line, parts.is_line_spoken)
        .into_iter()
        .collect();
    body.push(parts.section);
    let close = kit.tracked_button(
        "close",
        app::CLOSE.into(),
        kit.sheet_button_look(),
        &parts.close,
        Some(parts.on_close.clone()),
    );
    sheet::sheet(
        kit,
        modal,
        Parts {
            id: "pair-new-device",
            title,
            body,
            actions: vec![close],
            heading: Some(parts.heading),
            first: parts.close,
            on_cancel: parts.on_close,
        },
    )
}

/// The line: each state a status mark beside its words in that status's colour, never the
/// colour alone, as a live region: told (the outcome of a press), except an expiry, which is the
/// world's and ambient. What went well is said in the secondary ink, with no
/// mark: it is no state of the world. While it is not `is_spoken`, its words are drawn but the
/// region carries no value and is not live, so nothing reaches a screen reader yet.
fn line_of(kit: &Kit, line: &Line, is_spoken: bool) -> Option<AnyElement> {
    let words = SharedString::from(line.words()?.to_owned());
    let status = match line {
        Line::None | Line::Said(_) => None,
        Line::Asking => Some("progress"),
        Line::Expired => Some("idle"),
        Line::Failed(_) => Some("failure"),
    };
    let (mark, ink) = match status {
        Some(status) => {
            let status = kit.resolved.status(status);
            (Some(kit.mark(colour(status.mark))), colour(status.words))
        }
        None => (None, kit.colour("fg/secondary")),
    };
    let sentence = if is_spoken {
        let mark_class = match line {
            Line::Expired => mark_ambient,
            _ => mark_told,
        };
        kit.sentence("code-sheet-line", words, kit.types.body, ink)
            .a11y_synthetic_children(mark_class)
    } else {
        kit.typed(
            div()
                .id("code-sheet-line")
                .role(Role::Label)
                .text_color(ink),
            kit.types.body,
        )
        .child(words)
    };
    Some(
        div()
            .flex()
            .items_center()
            .gap(size(kit.metrics.space_s))
            .children(mark)
            .child(sentence.flex_1().min_w_0())
            .into_any_element(),
    )
}
