//! The told line's element, drawn with the shared [`Kit`]. Every colour and size comes from the
//! kit, which takes them from the resolver and the look's metrics.

use super::Drawing;
use crate::kit::{Kit, Press, size};
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, Role, StatefulInteractiveElement,
    Styled, div,
};
use rdx_words::{app_shell, interface};

/// Where the line is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// At the foot of a page's pane (`is_narrow`: the narrow layout's margins), split from the
    /// page by a hairline.
    Pane { is_narrow: bool },
    /// In the Welcome's footer, which already has its hairline and lines up with the column.
    Cover,
}

/// The told line: a group named for its place, holding the status line and optional Dismiss button.
pub fn line(kit: &Kit, drawing: &Drawing, place: Place, on_dismiss: Option<Press>) -> AnyElement {
    let words = kit.status_line(
        "told-words",
        drawing.mark,
        drawing.words.clone().into(),
        drawing.voice,
    );
    let dismiss_look = match place {
        Place::Cover => kit.page_button_look(),
        Place::Pane { .. } => kit.sheet_button_look(),
    };
    let dismiss = on_dismiss.map(|on_press| {
        kit.button(
            "told-dismiss",
            app_shell::DISMISS.into(),
            app_shell::DISMISS.into(),
            dismiss_look,
            Some(on_press),
        )
    });
    let group = div()
        .id("told")
        .role(Role::Group)
        .aria_label(interface::TOASTS)
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap(size(kit.metrics.space_m))
        .child(div().flex_1().min_w_0().child(words))
        .children(dismiss);
    match place {
        Place::Cover => group.into_any_element(),
        Place::Pane { is_narrow } => group
            .px(kit.pane_padding_x(is_narrow))
            .py(size(kit.metrics.space_s))
            .border_t(size(kit.metrics.rule_hairline))
            .border_color(kit.colour("border/subtle"))
            .bg(kit.colour("bg/raised"))
            .into_any_element(),
    }
}
