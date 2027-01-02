//! The viewer's groups and the Quality section, drawn with the shared kit in the Grid look:
//! each group an L2 heading closed by the heavy rule, its rows split by hairlines, a row's
//! title and its note under it. A switch stands at its row's trailing edge; a menu or the
//! radios are one radio group whose options stand side by side and wrap, reached by Tab at its
//! choice and moved through by the arrow keys. Both look exactly as the block renderer's do
//! ([`Kit::switch_face`], [`Kit::choice_face`]). Nothing here decides a row, a word or a choice:
//! the sheet does, through [`super::viewer::Shown`].

use super::armed::Twice;
use super::paint::{Drawn, Paint, Updates};
use super::viewer::{Group, Key, Row, RowControl, Shown};
use super::{SettingsPage, Spot};
use crate::a11y::mark_disabled;
use crate::appearance::rem;
use crate::kit::{
    CONTROL_HEIGHT, ChoiceLook, Kit, RADIUS_CONTROL, RADIUS_PANEL, ROW_PADDING, SECTION_GAP,
    arrowed, press, pressable, size,
};
use crate::updates::switch_note;
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, Toggled, div, prelude::*,
};
use rdx_app_chrome::settings_sheet::{SettingGroup, SettingId};
use rdx_words::{app_shell, interface};

/// Choices with more than this many options collapse into a compact dropdown menu instead of a
/// wrapping cloud of radio pills.
pub(super) const DROPDOWN_THRESHOLD: usize = 4;

/// A row's element id, from its setting.
fn row_id(id: SettingId, part: &str) -> SharedString {
    format!("viewer-{id:?}-{part}").into()
}

fn toggled(is_on: bool) -> Toggled {
    if is_on { Toggled::True } else { Toggled::False }
}

impl Paint {
    /// The viewer's groups above Quality: nothing before the files are read, the one sentence
    /// where this copy keeps no settings folder.
    pub(super) fn viewer_groups(
        &self,
        page: &SettingsPage,
        shown: &Shown,
        cx: &mut Context<SettingsPage>,
    ) -> Vec<AnyElement> {
        if *shown == Shown::Unavailable {
            return vec![
                div()
                    .pt(size(self.metrics.section_gap))
                    .child(self.sentence(
                        "viewer-unavailable",
                        interface::VIEWER_SETTINGS_UNAVAILABLE.into(),
                        self.types.body,
                        self.colour("fg/secondary"),
                    ))
                    .into_any_element(),
            ];
        }
        shown
            .groups()
            .iter()
            .filter(|group| group.group != SettingGroup::Quality)
            .map(|group| {
                div()
                    .flex()
                    .flex_col()
                    .pt(size(SECTION_GAP))
                    .child(self.section_header(self.heading(
                        format!("viewer-group-{:?}", group.group),
                        2,
                        group.title.into(),
                    )))
                    .child(self.rows(page, group, cx))
                    .into_any_element()
            })
            .collect()
    }

    /// The Quality section: its heading (which takes the keyboard from code only, for after
    /// Reset Now), the sheet's quality rows once read, Reset Quality for Every Device as its
    /// section says, and the update check's switch.
    pub(super) fn quality(
        &self,
        page: &SettingsPage,
        drawn: &Drawn<'_>,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let rows = drawn
            .viewer
            .shown
            .groups()
            .iter()
            .find(|group| group.group == SettingGroup::Quality)
            .map(|group| self.rows(page, group, cx));
        let reset_all = div()
            .flex()
            .flex_col()
            .gap(size(self.metrics.space_m))
            .py(size(self.metrics.space_l))
            .children(self.twice_body(page, drawn.reset_all, cx));
        self.section_with_heading(
            page,
            Twice::ResetAll,
            "viewer-group-Quality",
            SettingGroup::Quality.title().into(),
        )
        .children(rows)
        .child(reset_all)
        .into_any_element()
    }

    /// Dedicated Updates section at the end of Settings.
    pub(super) fn updates_section(
        &self,
        page: &SettingsPage,
        updates: Updates,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .pt(size(SECTION_GAP))
            .child(self.section_header(self.heading(
                "settings-updates",
                2,
                interface::SECTION_UPDATES.into(),
            )))
            .child(self.updates(page, updates, cx))
            .into_any_element()
    }

    /// A group's rows, each closed by a hairline; where each row was last prepainted is kept
    /// for every control in it, so the row a control holds the keyboard in is scrolled whole
    /// into view.
    fn rows(
        &self,
        page: &SettingsPage,
        group: &Group,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let keys: Vec<(SettingId, Vec<Key>)> = group
            .rows
            .iter()
            .map(|row| (row.id, keys_of(row)))
            .collect();
        let spots = page.spots.clone();
        div()
            .flex()
            .flex_col()
            .on_children_prepainted(move |placed, _, _| {
                let mut spots = spots.borrow_mut();
                for (place, (id, keys)) in placed.into_iter().zip(&keys) {
                    spots.insert(Spot::ViewerMenu(*id), place);
                    for key in keys {
                        spots.insert(Spot::Viewer(*key), place);
                    }
                }
            })
            .children(group.rows.iter().map(|row| self.row(page, row, cx)))
            .into_any_element()
    }

    fn row(&self, page: &SettingsPage, row: &Row, cx: &mut Context<SettingsPage>) -> AnyElement {
        let title = row.title.clone().unwrap_or_default();
        let note = row.note.clone().map(|note| {
            self.sentence(
                row_id(row.id, "note"),
                note.into(),
                self.types.meta,
                self.colour("fg/secondary"),
            )
            .into_any_element()
        });
        let heading = self.sentence(
            row_id(row.id, "title"),
            title.clone().into(),
            self.types.row_title,
            self.colour("fg/primary"),
        );
        let content = match &row.control {
            RowControl::Switch { is_on } => div()
                .flex()
                .items_center()
                .gap(size(self.metrics.space_m))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(size(self.metrics.space_xs))
                        .child(heading)
                        .children(note),
                )
                .child(self.viewer_switch(page, row, *is_on, title, cx)),
            RowControl::Choices { options, .. } if options.len() > DROPDOWN_THRESHOLD => {
                self.dropdown_row(page, row, heading, note, cx)
            }
            RowControl::Choices { options, selected } => div()
                .flex()
                .flex_col()
                .gap(size(self.metrics.space_xs))
                .child(heading)
                .child(self.radio_group(page, row, options, *selected, title, cx))
                .children(note),
        };
        div()
            .flex()
            .flex_col()
            .child(content.py(size(ROW_PADDING + 2)))
            .child(self.rule(self.metrics.rule_hairline, "border/subtle"))
            .into_any_element()
    }

    /// A row's switch, named by the row's title, with its state said as on or off and its
    /// note as its description.
    fn viewer_switch(
        &self,
        page: &SettingsPage,
        row: &Row,
        is_on: bool,
        name: String,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let key = (row.id, 0);
        let element = div()
            .id(row_id(row.id, "switch"))
            .role(Role::Switch)
            .aria_label(SharedString::from(name))
            .aria_toggled(toggled(is_on))
            .when_some(row.note.clone(), |element, note| {
                element.aria_description(SharedString::from(note))
            });
        let element = match row.press_of(0) {
            Some(pressed) => {
                let on_press = press(cx, move |page: &mut SettingsPage, window, cx| {
                    page.press_viewer(key, pressed.clone(), window, cx)
                });
                pressable(element, page.viewer_focus.get(&key), on_press)
            }
            None => element.a11y_synthetic_children(mark_disabled),
        };
        self.ringed(element, page_ring(self))
            .flex_none()
            .child(self.switch_face(is_on, true, self.colour("fg/primary")))
            .into_any_element()
    }

    /// Compact dropdown select for viewer settings with 5+ options (bitrates, frame rate caps,
    /// audio delay, reconnect limit). Clicking the trigger opens a clean scrollable option list
    /// directly beneath the row.
    fn dropdown_row(
        &self,
        page: &SettingsPage,
        row: &Row,
        heading: gpui::Stateful<gpui::Div>,
        note: Option<AnyElement>,
        cx: &mut Context<SettingsPage>,
    ) -> gpui::Div {
        let RowControl::Choices { options, selected } = &row.control else {
            return div();
        };
        let id = row.id;
        let name = row.title.as_deref().unwrap_or_default();
        let is_open = page.open_menu == Some(id);
        let current = (*selected)
            .and_then(|idx| options.get(idx))
            .map(String::as_str)
            .unwrap_or("—");
        let on_toggle = press(cx, move |page: &mut SettingsPage, window, cx| {
            page.toggle_menu(id, window, cx)
        });
        let trigger = div()
            .id(row_id(id, "select"))
            .role(Role::ComboBox)
            .aria_expanded(is_open)
            .aria_label(SharedString::from(format!("{name}: {current}")))
            .when_some(row.note.clone(), |el, note| {
                el.aria_description(SharedString::from(note))
            })
            .on_key_down(cx.listener(
                move |page: &mut SettingsPage, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    match event.keystroke.key.as_str() {
                        "down" | "up" => {
                            cx.stop_propagation();
                            if is_open {
                                page.focus_active_menu_option(id, window, cx);
                            } else {
                                page.open_menu_for(id, window, cx);
                            }
                        }
                        "escape" if is_open => {
                            cx.stop_propagation();
                            page.close_menu(id, window, cx);
                        }
                        _ => {}
                    }
                },
            ));
        let trigger = pressable(trigger, page.menu_triggers.get(&id), on_toggle);
        let chevron = if is_open { "\u{25b4}" } else { "\u{25be}" };
        let trigger = self.ringed(trigger, page_ring(self)).flex_none().child(
            self.typed(
                div()
                    .h(rem(CONTROL_HEIGHT))
                    .min_w(rem(176))
                    .max_w(rem(260))
                    .px(size(self.metrics.space_m))
                    .rounded(size(RADIUS_CONTROL))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(size(self.metrics.space_m))
                    .border(size(self.metrics.rule_hairline))
                    .border_color(if is_open {
                        self.colour("accent")
                    } else {
                        self.colour("border/strong")
                    })
                    .bg(self.colour("bg/raised"))
                    .hover(|s| s.bg(self.colour("bg/hover")))
                    .text_color(self.colour("fg/primary")),
                self.types.body,
            )
            .child(
                div()
                    .truncate()
                    .child(SharedString::from(current.to_owned())),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(self.colour("fg/secondary"))
                    .child(chevron),
            ),
        );
        let count = options.len();
        let menu = is_open.then(|| {
            let items = options.iter().enumerate().map(|(index, option)| {
                let is_chosen = *selected == Some(index);
                let pressed_for_key = row.press_of(index);
                let item = div()
                    .id(row_id(id, &format!("opt-{index}")))
                    .role(Role::RadioButton)
                    .aria_label(SharedString::from(option.clone()))
                    .aria_toggled(toggled(is_chosen))
                    .aria_position_in_set(index)
                    .on_key_down(cx.listener(
                        move |page: &mut SettingsPage, event: &gpui::KeyDownEvent, window, cx| {
                            if event.keystroke.modifiers.modified() {
                                return;
                            }
                            let key = event.keystroke.key.as_str();
                            if let Some(next) = super::viewer::dropdown_step(key, index, count) {
                                cx.stop_propagation();
                                page.focus_menu_option(id, next, window, cx);
                                return;
                            }
                            match key {
                                "enter" | "space" => {
                                    if let Some(pressed) = pressed_for_key.clone() {
                                        cx.stop_propagation();
                                        page.pick_menu_option(id, pressed, window, cx);
                                    }
                                }
                                "escape" => {
                                    cx.stop_propagation();
                                    page.close_menu(id, window, cx);
                                }
                                _ => {}
                            }
                        },
                    ));
                let item = match row.press_of(index) {
                    Some(pressed) => {
                        let on_pick = press(cx, move |page: &mut SettingsPage, window, cx| {
                            page.pick_menu_option(id, pressed.clone(), window, cx)
                        });
                        pressable(item, page.viewer_focus.get(&(id, index)), on_pick)
                    }
                    None => item.a11y_synthetic_children(mark_disabled),
                };
                self.ringed(
                    self.typed(
                        item.w_full()
                            .min_h(rem(CONTROL_HEIGHT))
                            .px(size(self.metrics.space_m))
                            .rounded(size(RADIUS_CONTROL))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(size(self.metrics.space_s))
                            .when(is_chosen, |el| el.bg(self.colour("bg/selected")))
                            .hover(|s| s.bg(self.colour("bg/hover")))
                            .text_color(self.colour("fg/primary")),
                        self.types.body,
                    ),
                    page_ring(self),
                )
                .child(SharedString::from(option.clone()))
                .when(is_chosen, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_color(self.colour("accent"))
                            .child("\u{2713}"),
                    )
                })
                .into_any_element()
            });
            let option_bounds = page.menu_option_bounds.clone();
            div()
                .on_children_prepainted(move |placed, _, _| {
                    let mut bounds = option_bounds.borrow_mut();
                    bounds.clear();
                    for (index, place) in placed.into_iter().enumerate() {
                        bounds.insert(index, place);
                    }
                })
                .id(row_id(id, "menu"))
                .role(Role::RadioGroup)
                .aria_label(SharedString::from(name))
                .aria_size_of_set(count)
                .track_scroll(&page.menu_scroll)
                .mt(size(self.metrics.space_s))
                .p(size(4))
                .max_h(rem(224))
                .overflow_y_scroll()
                .rounded(size(RADIUS_PANEL))
                .border(size(self.metrics.rule_hairline))
                .border_color(self.colour("border/strong"))
                .bg(self.colour("bg/raised"))
                .flex()
                .flex_col()
                .gap(size(2))
                .children(items)
        });
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(size(self.metrics.space_m))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(size(self.metrics.space_xs))
                            .child(heading)
                            .children(note),
                    )
                    .child(trigger),
            )
            .children(menu)
    }

    /// A menu or the radios as one radio group named by the row's title, its options side by
    /// side and wrapping.
    fn radio_group(
        &self,
        page: &SettingsPage,
        row: &Row,
        options: &[String],
        selected: Option<usize>,
        name: String,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let choices = options.iter().enumerate().map(|(index, option)| {
            self.viewer_choice(page, row, index, option, selected == Some(index), cx)
        });
        div()
            .id(row_id(row.id, "choices"))
            .role(Role::RadioGroup)
            .aria_label(SharedString::from(name))
            // AccessKit puts the set size on the container and a 0-based index on each item.
            .aria_size_of_set(options.len())
            .when_some(row.note.clone(), |group, note| {
                group.aria_description(SharedString::from(note))
            })
            .flex()
            .flex_wrap()
            .gap(size(self.metrics.space_s))
            .children(choices)
            .into_any_element()
    }

    /// One option, a radio button. Enter, Space, a click and a screen reader's Click choose it;
    /// the arrow keys move the keyboard to the neighbouring option and choose it, as a radio
    /// group's do. Only the group's choice is a Tab stop.
    fn viewer_choice(
        &self,
        page: &SettingsPage,
        row: &Row,
        index: usize,
        option: &str,
        is_chosen: bool,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let id = row.id;
        let count = match &row.control {
            RowControl::Choices { options, .. } => options.len(),
            RowControl::Switch { .. } => 0,
        };
        let choose = |to: usize| {
            let pressed = row.press_of(to)?;
            Some(press(cx, move |page: &mut SettingsPage, window, cx| {
                page.press_viewer((id, to), pressed.clone(), window, cx)
            }))
        };
        let element = div()
            .id(row_id(id, &index.to_string()))
            .role(Role::RadioButton)
            .aria_label(SharedString::from(option.to_owned()))
            .aria_toggled(toggled(is_chosen))
            // GPUI's ARIA-named builder takes AccessKit's 0-based index.
            .aria_position_in_set(index);
        let element = arrowed(element, index, count, choose);
        let element = match choose(index) {
            Some(on_press) => pressable(element, page.viewer_focus.get(&(id, index)), on_press),
            None => element.a11y_synthetic_children(mark_disabled),
        };
        self.choice_face(
            element,
            SharedString::from(option.to_owned()),
            ChoiceLook {
                is_chosen,
                is_enabled: true,
                ink: self.colour("fg/primary"),
                ring: page_ring(self),
            },
        )
        .into_any_element()
    }

    /// The update check's switch, an interface preference: a row as the viewer's switches are,
    /// which can be turned once the saved preferences are read and is drawn disabled before;
    /// and under it Check for Updates…, disabled while a check on request or an update runs.
    fn updates(
        &self,
        page: &SettingsPage,
        updates: Updates,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let Updates {
            is_on,
            is_open,
            check,
        } = updates;
        let element = div()
            .id("check-for-updates")
            .role(Role::Switch)
            .aria_label(SharedString::from(app_shell::AUTO_UPDATE_CHECK))
            .aria_toggled(toggled(is_on))
            .aria_description(SharedString::from(switch_note()));
        let element = if is_open {
            let on_press = press(cx, move |page: &mut SettingsPage, window, cx| {
                page.press_updates(!is_on, window, cx)
            });
            pressable(element, Some(&page.updates_focus), on_press)
        } else {
            element.a11y_synthetic_children(mark_disabled)
        };
        let switch = self
            .ringed(element, page_ring(self))
            .flex_none()
            .child(self.switch_face(is_on, is_open, self.colour("fg/primary")));
        let spots = page.spots.clone();
        div()
            .flex()
            .flex_col()
            .on_children_prepainted(move |placed, _, _| {
                let mut spots = spots.borrow_mut();
                for (spot, place) in [Spot::Updates, Spot::CheckNow].into_iter().zip(placed) {
                    spots.insert(spot, place);
                }
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(size(self.metrics.space_m))
                    .py(size(self.metrics.space_m))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(size(self.metrics.space_xs))
                            .child(self.sentence(
                                "check-for-updates-title",
                                app_shell::AUTO_UPDATE_CHECK.into(),
                                self.types.row_title,
                                self.colour("fg/primary"),
                            ))
                            .child(self.sentence(
                                "check-for-updates-note",
                                switch_note().into(),
                                self.types.meta,
                                self.colour("fg/secondary"),
                            )),
                    )
                    .child(switch),
            )
            .child(self.check_now(page, check, cx))
            .child(self.rule(self.metrics.rule_hairline, "border/subtle"))
            .into_any_element()
    }

    /// Check for Updates…, under the switch: a check on request. While one runs, or an update,
    /// it says it is checking and is disabled, as the Windows app's button is.
    fn check_now(
        &self,
        page: &SettingsPage,
        (label, is_enabled): (&'static str, bool),
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let on_press = is_enabled.then(|| {
            press(cx, |page: &mut SettingsPage, window, cx| {
                page.press_check(window, cx)
            })
        });
        div()
            .flex()
            .pb(size(self.metrics.space_m))
            .child(self.tracked_button(
                "check-for-updates-now",
                label.into(),
                self.page_button_look(),
                &page.check_focus,
                on_press,
            ))
            .into_any_element()
    }
}

/// The ring a control on the page's base takes on keyboard focus.
fn page_ring(kit: &Kit) -> gpui::Hsla {
    crate::appearance::colour(kit.resolved.focus_ring_on("bg/base"))
}

/// Every control of `row`, as the page keys their focus.
fn keys_of(row: &Row) -> Vec<Key> {
    match &row.control {
        RowControl::Switch { .. } => vec![(row.id, 0)],
        RowControl::Choices { options, .. } => {
            (0..options.len()).map(|index| (row.id, index)).collect()
        }
    }
}
