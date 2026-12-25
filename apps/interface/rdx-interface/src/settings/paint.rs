//! The Settings page's elements, drawn with the shared [`Kit`]. Every colour comes from the
//! resolved look, every size from `look::metrics()` and `look::type_scale()`. Nothing here
//! decides what a group shows or what a section asked twice draws: that is [`super::model`],
//! [`super::viewer::Shown`] and [`super::armed::Section`]. The viewer's groups and the Quality
//! section are drawn in `viewer_paint`.

use super::armed::{Armed, Button, Control, Twice};
use super::model::{Availability, Model};
use super::{Group, MONOS, SettingsPage, Slot, Spot, THEMES, TwiceShown, ViewerShown};
use crate::a11y::mark_disabled;
use crate::appearance::{Choice, colour, rem};
use crate::fonts::Faces;
use crate::kit::{
    ButtonLook, CONTENT_MAX_WIDTH, ChoiceLook, Kit, SECTION_GAP, Voice, arrowed, press, pressable,
    size,
};
use crate::text_size::from_percent;
use gpui::{
    AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Toggled, div,
};
use rdx_app::look::resolve::Resolved;
use rdx_app::prefs::TextSize;
use rdx_app_chrome::connect;
use rdx_app_chrome::hub::Mark;
use rdx_words::{app_shell, interface};
use std::ops::Deref;

/// The widest the page's sections go, in points.
const SECTION_WIDTH: u16 = CONTENT_MAX_WIDTH;

/// The update check's switch: its state, and whether it can be turned yet (once the saved
/// preferences are read); and Check for Updates…'s words and whether it can be pressed.
#[derive(Clone, Copy)]
pub(super) struct Updates {
    pub(super) is_on: bool,
    pub(super) is_open: bool,
    pub(super) check: (&'static str, bool),
}

/// Everything the page draws in this drawing.
pub(super) struct Drawn<'a> {
    pub(super) appearance: &'a Model,
    pub(super) viewer: &'a ViewerShown,
    /// Whether the Appearance failure line is spoken yet ([`crate::live::HeldWords`]).
    pub(super) is_prefs_failure_spoken: bool,
    pub(super) reset_all: &'a TwiceShown,
    pub(super) updates: Updates,
}

/// One option of a group, as drawn.
struct Pick {
    label: SharedString,
    choice: Choice,
    is_selected: bool,
}

/// One group, as drawn.
struct Choices {
    group: Group,
    name: &'static str,
    picks: Vec<Pick>,
    availability: Availability,
    /// The sentence under the options, where the group has one.
    note: Option<String>,
}

/// The Settings page's drawing: the shared [`Kit`] and what the page adds to it.
pub(super) struct Paint {
    kit: Kit,
    /// The narrow layout ([`crate::layout`]): the page under the sidebar's strip.
    is_narrow: bool,
}

impl Deref for Paint {
    type Target = Kit;

    fn deref(&self) -> &Kit {
        &self.kit
    }
}

impl Paint {
    pub(super) fn new(
        resolved: Resolved,
        faces: Faces,
        is_narrow: bool,
        held: Option<FocusHandle>,
    ) -> Self {
        Self {
            kit: Kit::new(resolved, faces, held),
            is_narrow,
        }
    }

    /// The page: its title, the failure lines when a choice or a viewer setting could not be
    /// saved, and the sections in a scrolled area of their own; under it, while an arm stands,
    /// the arm's Cancel and second press in a footer that stays in view (issue #658).
    pub(super) fn page(
        &self,
        page: &SettingsPage,
        drawn: &Drawn<'_>,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let failure = drawn
            .appearance
            .has_failed_save
            .then(|| self.not_saved(drawn.is_prefs_failure_spoken, cx));
        let viewer_failure = self.viewer_not_saved(drawn.viewer);
        self.pane(self.is_narrow)
            .child(self.heading("settings-title", 1, app_shell::SETTINGS.into()))
            .children(failure)
            .children(viewer_failure)
            .child(
                div()
                    .id("settings-scroll")
                    .track_scroll(&page.scroll)
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .pb(size(self.metrics.space_l))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .max_w(rem(SECTION_WIDTH))
                            .child(self.appearance(page, drawn.appearance, cx))
                            .children(self.viewer_groups(page, &drawn.viewer.shown, cx))
                            .child(self.quality(page, drawn, cx))
                            .child(self.updates_section(page, drawn.updates, cx)),
                    ),
            )
            .into_any_element()
    }

    /// A choice that is in use and could not be saved: said with its mark in the failure's
    /// colour, as a told live region, with Retry beside it.
    fn not_saved(&self, is_spoken: bool, cx: &mut Context<SettingsPage>) -> AnyElement {
        let voice = if is_spoken { Voice::Told } else { Voice::Held };
        let retry = connect::retry_label();
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_l))
            .child(self.status_line(
                "prefs-not-saved",
                Mark::Failure,
                interface::PREFS_NOT_SAVED.into(),
                voice,
            ))
            .child(self.button(
                "prefs-retry",
                retry.into(),
                retry.into(),
                self.page_button_look(),
                Some(press(cx, |page: &mut SettingsPage, window, cx| {
                    page.retry(window, cx)
                })),
            ))
            .into_any_element()
    }

    /// A change of the viewer's settings that was not saved: the failure's mark and the sheet's
    /// sentence, a told live region. It has no Retry: the files were read again, so the page
    /// shows what is saved, and choosing again is the retry.
    fn viewer_not_saved(&self, viewer: &ViewerShown) -> Option<AnyElement> {
        let super::viewer::Shown::Read {
            failure: Some(failure),
            ..
        } = &viewer.shown
        else {
            return None;
        };
        let voice = if viewer.is_failure_spoken {
            Voice::Told
        } else {
            Voice::Held
        };
        Some(self.status_line("viewer-not-saved", Mark::Failure, (*failure).into(), voice))
    }

    /// The Appearance section: its heading and divider, then the three groups.
    fn appearance(
        &self,
        page: &SettingsPage,
        shown: &Model,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .pt(size(self.metrics.space_s))
            .child(self.section_header(self.heading("appearance", 2, interface::APPEARANCE.into())))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(size(self.metrics.space_m))
                    .mt(size(self.metrics.space_m))
                    .children(
                        groups(shown)
                            .into_iter()
                            .enumerate()
                            .map(|(index, choices)| self.choices(page, index, choices, cx)),
                    ),
            )
            .into_any_element()
    }

    /// A group: its name, its options as a wrapping horizontal radio group, and its note.
    fn choices(
        &self,
        page: &SettingsPage,
        index: usize,
        choices: Choices,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let Choices {
            group,
            name,
            picks,
            availability,
            note,
        } = choices;
        let spots = page.spots.clone();
        let siblings: Vec<Choice> = picks.iter().map(|pick| pick.choice).collect();
        let options = div()
            .on_children_prepainted(move |placed, _, _| {
                let mut spots = spots.borrow_mut();
                for (position, place) in placed.into_iter().enumerate() {
                    spots.insert(Spot::Appearance((group, position)), place);
                }
            })
            .id(("choices", index))
            .role(Role::RadioGroup)
            .aria_label(name)
            .aria_size_of_set(picks.len())
            .flex()
            .flex_wrap()
            .gap(size(self.metrics.space_s))
            .children(picks.into_iter().enumerate().map(|(position, pick)| {
                self.radio(page, (group, position), pick, &siblings, availability, cx)
            }));
        div()
            .flex()
            .flex_col()
            .gap(size(6))
            .pb(size(self.metrics.space_s))
            .border_b(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/subtle"))
            .child(self.sentence(
                ("choices-name", index),
                name.into(),
                self.types.row_title,
                self.colour("fg/primary"),
            ))
            .child(options)
            .children(note.map(|note| {
                self.sentence(
                    ("choices-note", index),
                    note.into(),
                    self.types.meta,
                    self.colour("fg/secondary"),
                )
            }))
            .into_any_element()
    }

    /// An option pill in the Appearance radio group.
    fn radio(
        &self,
        page: &SettingsPage,
        (group, position): Slot,
        pick: Pick,
        siblings: &[Choice],
        availability: Availability,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let is_open = availability.is_open();
        let toggled = if pick.is_selected {
            Toggled::True
        } else {
            Toggled::False
        };
        let option = div()
            .id((group.id(), position))
            .role(Role::RadioButton)
            .aria_label(pick.label.clone())
            .aria_toggled(toggled)
            // GPUI's ARIA-named builder takes AccessKit's 0-based index.
            .aria_position_in_set(position);
        let option = if is_open {
            let choose = |to: usize| {
                let choice = *siblings.get(to)?;
                Some(press(cx, move |page: &mut SettingsPage, window, cx| {
                    page.press_appearance((group, to), choice, window, cx)
                }))
            };
            let option = arrowed(option, position, siblings.len(), choose);
            let on_press = choose(position).expect("an option of the group");
            pressable(option, page.focus.get(&(group, position)), on_press)
        } else {
            option.a11y_synthetic_children(mark_disabled)
        };
        let ring = colour(self.resolved.focus_ring_on("bg/base"));
        self.choice_face(
            option,
            pick.label,
            ChoiceLook {
                is_chosen: pick.is_selected,
                is_enabled: is_open,
                ink: self.colour("fg/primary"),
                ring,
            },
        )
        .into_any_element()
    }
}

/// The three groups for what the page shows.
fn groups(shown: &Model) -> [Choices; 3] {
    let theme = THEMES.map(|(theme, words)| Pick {
        label: words.into(),
        choice: Choice::Theme(theme),
        is_selected: theme == shown.theme,
    });
    let mono = MONOS.map(|(mono, words)| Pick {
        label: words.into(),
        choice: Choice::Mono(mono),
        is_selected: mono == shown.mono,
    });
    let text = TextSize::STEPS.into_iter().filter_map(|percent| {
        Some(Pick {
            label: interface::text_size_percent(percent).into(),
            choice: Choice::TextSize(from_percent(percent)?),
            is_selected: Some(percent) == shown.text_percent,
        })
    });
    [
        Choices {
            group: Group::Theme,
            name: interface::THEME,
            picks: theme.into(),
            availability: shown.choices,
            note: None,
        },
        Choices {
            group: Group::Mono,
            name: interface::CODE_FONT,
            picks: mono.into(),
            availability: shown.choices,
            note: None,
        },
        Choices {
            group: Group::TextSize,
            name: interface::TEXT_SIZE,
            picks: text.collect(),
            availability: shown.text,
            note: shown.system_percent.map(interface::text_size_from_system),
        },
    ]
}

impl Paint {
    /// A section opened by a heading that takes the keyboard from code only, `which`'s, and its
    /// heavy rule; where the heading was last prepainted is kept for scrolling it into view.
    pub(super) fn section_with_heading(
        &self,
        page: &SettingsPage,
        which: Twice,
        id: &'static str,
        title: SharedString,
    ) -> gpui::Div {
        let spots = page.spots.clone();
        div()
            .flex()
            .flex_col()
            .pt(size(SECTION_GAP))
            .on_children_prepainted(move |placed, _, _| {
                if let Some(place) = placed.first() {
                    spots.borrow_mut().insert(Spot::Heading(which), *place);
                }
            })
            .child(self.section_header(self.focusable_heading(
                id,
                2,
                title,
                &page.twice(which).heading,
            )))
    }

    /// What a section asked twice draws under its note: its status line, its row of buttons or
    /// the inline confirmation card in its place, and why the arm button cannot be pressed.
    pub(super) fn twice_body(
        &self,
        page: &SettingsPage,
        twice: &TwiceShown,
        cx: &mut Context<SettingsPage>,
    ) -> Vec<AnyElement> {
        let which = twice.which;
        let ids = which.ids();
        let section = &twice.section;
        let line = section.line.as_ref().map(|line| {
            let voice = match (line.is_live, twice.is_line_spoken) {
                (false, _) => Voice::Plain,
                (true, true) => Voice::Told,
                (true, false) => Voice::Held,
            };
            self.status_line(ids.line, line.mark, line.words.clone().into(), voice)
        });
        let controls = match &section.armed {
            Some(armed) => Some(self.armed(page, twice, armed, cx)),
            None => self.twice_buttons(page, which, &section.buttons, cx),
        };
        let spots = page.spots.clone();
        let controls = div()
            .on_children_prepainted(move |placed, _, _| {
                let mut spots = spots.borrow_mut();
                match placed.first() {
                    Some(place) => spots.insert(Spot::Controls(which), *place),
                    None => spots.remove(&Spot::Controls(which)),
                };
            })
            .children(controls)
            .into_any_element();
        let reason = section.reason.map(|reason| {
            self.sentence(
                ids.reason,
                reason.into(),
                self.types.meta,
                self.colour("fg/secondary"),
            )
            .into_any_element()
        });
        line.into_iter()
            .chain(std::iter::once(controls))
            .chain(reason)
            .collect()
    }

    /// The row of buttons: the arm button and the retry, on the page's base.
    fn twice_buttons(
        &self,
        page: &SettingsPage,
        which: Twice,
        buttons: &[Button],
        cx: &mut Context<SettingsPage>,
    ) -> Option<AnyElement> {
        if buttons.is_empty() {
            return None;
        }
        let drawn: Vec<AnyElement> = buttons
            .iter()
            .map(|button| self.twice_button(page, which, button, self.page_button_look(), cx))
            .collect();
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(size(self.metrics.space_s))
                .children(drawn)
                .into_any_element(),
        )
    }

    /// Inline confirmation card replacing the arm button: question, body, and [Cancel] [Confirm].
    fn armed(
        &self,
        page: &SettingsPage,
        twice: &TwiceShown,
        armed: &Armed,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let which = twice.which;
        let ids = which.ids();
        let (question, body) = which.question();
        let question = SharedString::from(question);
        let (card, ink) = self.style_armed_card(
            div()
                .id(ids.armed)
                .role(Role::Group)
                .aria_label(question.clone())
                .relative()
                .flex()
                .flex_col()
                .gap(size(self.metrics.space_xs)),
            false,
        );
        let buttons = armed.buttons.iter().map(|button| {
            let look = if button.control == Control::Confirm {
                self.primary_button_look("bg/raised")
            } else {
                self.sheet_button_look()
            };
            self.twice_button(page, which, button, look, cx)
        });
        self.typed(card, self.types.body)
            .child(self.sentence(ids.question, question, self.types.row_title, ink))
            .child(self.sentence(
                ids.body,
                body.into(),
                self.types.body,
                if self.is_high_contrast() {
                    ink
                } else {
                    self.colour("fg/secondary")
                },
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .mt(size(self.metrics.space_xs))
                    .children(buttons),
            )
            .children(twice.announcement.as_ref().map(|(words, is_spoken)| {
                self.sr_live_region(
                    ids.announcement,
                    SharedString::from(words.clone()),
                    if *is_spoken { Voice::Told } else { Voice::Held },
                )
            }))
            .into_any_element()
    }

    /// One of a section's buttons, with the focus handle the page keeps for its control. A
    /// press sends exactly the act [`super::armed::Section`] gave it; one with none is drawn
    /// disabled.
    fn twice_button(
        &self,
        page: &SettingsPage,
        which: Twice,
        button: &Button,
        look: ButtonLook,
        cx: &mut Context<SettingsPage>,
    ) -> AnyElement {
        let control = button.control;
        let on_press = button.act.clone().map(|act| {
            press(cx, move |page: &mut SettingsPage, window, cx| {
                page.press_twice(which, control, act.clone(), window, cx)
            })
        });
        self.tracked_button(
            which.control_id(control),
            button.label.into(),
            look,
            &page.twice(which).focus[&control],
            on_press,
        )
    }
}
