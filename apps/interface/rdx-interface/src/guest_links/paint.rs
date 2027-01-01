//! The Guest Links page's elements, drawn with the shared [`Kit`]. Every colour comes from the
//! resolved look, every size from `look::metrics()` and `look::type_scale()`. Nothing here
//! decides what the page shows or what a button sends: that is [`super::model::Shown`].

use super::model::{Armed, Button, Choice, Create, Heading, Line, Links, Now, Row, Said, Target};
use super::{Drawing, GuestLinksPage};
use crate::a11y::{mark_ambient, mark_disabled, mark_told};
use crate::appearance::{colour, rem};
use crate::fonts::Faces;
use crate::kit::{
    ButtonLook, CONTENT_MAX_WIDTH, CONTROL_HEIGHT, ChoiceLook, Kit, SECTION_GAP, Voice, arrowed,
    press, pressable, size, status_of,
};
use gpui::{
    AnyElement, Context, FocusHandle, Hsla, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Toggled, div, prelude::*,
};
use rdx_app::look::resolve::{Block, Resolved};
use rdx_words::{app_shell as words, interface};
use std::ops::Deref;

/// The widest the page's sections go, in points.
const SECTION_WIDTH: u16 = CONTENT_MAX_WIDTH;

/// Where a block is drawn: on the page's base, or in the page's one inverted block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ground {
    Base,
    Inverse,
}

pub(super) struct Paint {
    kit: Kit,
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
        is_keyboard: bool,
    ) -> Self {
        Self {
            kit: Kit::new(resolved, faces, held).with_keyboard(is_keyboard),
            is_narrow,
        }
    }

    /// The page: its title and blurb, its status line and what the last press told, then the
    /// inverted block or the create section, and the list, in a scrolled area of their own;
    /// under it, while an arm stands, the arm's Cancel and second press in a footer that stays
    /// in view (issue #658).
    pub(super) fn page(
        &self,
        page: &GuestLinksPage,
        drawing: &Drawing,
        told: Option<&Line>,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let shown = &drawing.shown;
        let voices = &drawing.voices;
        let status = shown
            .status
            .as_ref()
            .map(|said| self.said(page, "guest-status", said, voices.status, cx));
        let told = told.map(|line| self.line("guest-told", line, voices.told));
        let upper = match (&shown.now, &shown.create) {
            (Some(now), _) => Some(self.now(page, now, drawing, cx)),
            (None, Some(create)) => Some(self.create(page, create, drawing, cx)),
            (None, None) => None,
        };
        let is_now_up = shown.now.is_some();
        let join_card = crate::commands::CAN_PASTE_LINK.then(|| self.join_card(page, cx));
        self.pane(self.is_narrow)
            .child(self.placed(
                page,
                Target::Heading(Heading::Page),
                self.focusable_heading(
                    "guest-title",
                    1,
                    words::GUEST_LINKS.into(),
                    &page.headings[&Heading::Page],
                ),
            ))
            .child(self.sentence(
                "guest-blurb",
                words::GUEST_BLURB.into(),
                self.types.body,
                self.colour("fg/secondary"),
            ))
            .children(status)
            .children(told)
            .child(
                div()
                    .id("guest-scroll")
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
                            .children(join_card)
                            .children(upper)
                            .child(self.links(page, &shown.links, drawing, is_now_up, cx)),
                    ),
            )
            .into_any_element()
    }

    /// Compact card to join someone else's guest link directly from the clipboard.
    fn join_card(&self, page: &GuestLinksPage, cx: &mut Context<GuestLinksPage>) -> AnyElement {
        let on_paste = (!page.is_pasting).then(|| {
            press(cx, |page: &mut GuestLinksPage, _, cx| {
                page.request_paste_link(cx)
            })
        });
        let card = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(size(self.metrics.space_m))
            .mt(size(self.metrics.space_m))
            .px(size(self.metrics.space_l))
            .py(size(self.metrics.space_m))
            .rounded(size(self.metrics.card_radius))
            .border(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/subtle"))
            .bg(self.colour("bg/raised"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(size(2))
                    .child(self.sentence(
                        "guest-join-title",
                        interface::JOIN_GUEST_LINK.into(),
                        self.types.row_title,
                        self.colour("fg/primary"),
                    ))
                    .child(self.sentence(
                        "guest-join-note",
                        interface::JOIN_GUEST_LINK_NOTE.into(),
                        self.types.meta,
                        self.colour("fg/secondary"),
                    )),
            )
            .child(self.tracked_button(
                "guest-join-paste",
                interface::GUEST_LINK_PASTE_BUTTON.into(),
                self.sheet_button_look(),
                &page.paste_focus,
                on_paste,
            ))
            .into_any_element();
        self.placed(page, Target::Paste, card)
    }

    /// `element`, whose place is kept as `target`'s when it is prepainted.
    fn placed(&self, page: &GuestLinksPage, target: Target, element: AnyElement) -> AnyElement {
        let bounds = page.bounds.clone();
        div()
            .on_children_prepainted(move |placed, _, _| {
                if let Some(place) = placed.first() {
                    bounds.borrow_mut().insert(target.clone(), *place);
                }
            })
            .child(element)
            .into_any_element()
    }

    /// `element`, the armed block, whose place is kept apart from the focusable things': the
    /// scroll that follows its Cancel or second press, drawn in the footer, shows it.
    fn placed_armed(&self, page: &GuestLinksPage, element: AnyElement) -> AnyElement {
        let bounds = page.armed_bounds.clone();
        div()
            .on_children_prepainted(move |placed, _, _| {
                *bounds.borrow_mut() = placed.first().copied();
            })
            .child(element)
            .into_any_element()
    }

    /// `element`, the create section's outcome line, whose place is kept apart from the
    /// focusable things': it takes no keyboard, and is only scrolled to.
    fn placed_ended(&self, page: &GuestLinksPage, element: AnyElement) -> AnyElement {
        let bounds = page.ended_bounds.clone();
        div()
            .on_children_prepainted(move |placed, _, _| {
                *bounds.borrow_mut() = placed.first().copied();
            })
            .child(element)
            .into_any_element()
    }

    fn line(&self, id: &'static str, line: &Line, voice: Voice) -> AnyElement {
        self.status_line(id, line.mark, line.words.clone().into(), voice)
    }

    /// A line with its retry beside it.
    fn said(
        &self,
        page: &GuestLinksPage,
        id: &'static str,
        said: &Said,
        voice: Voice,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let retry = said
            .retry
            .as_ref()
            .map(|retry| self.button(page, retry, Ground::Base, cx));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_m))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.line(id, &said.line, voice)),
            )
            .children(retry)
            .into_any_element()
    }

    /// A section's heading (taking the keyboard from code only) and its divider.
    fn section_heading(
        &self,
        page: &GuestLinksPage,
        heading: Heading,
        id: &'static str,
        title: &'static str,
    ) -> AnyElement {
        let drawn = self
            .section_header(self.focusable_heading(id, 2, title.into(), &page.headings[&heading]))
            .into_any_element();
        self.placed(page, Target::Heading(heading), drawn)
    }

    /// The live guest link card: elevated status card in normal mode, inverted under high
    /// contrast.
    fn now(
        &self,
        page: &GuestLinksPage,
        now: &Now,
        drawing: &Drawing,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let is_hc = self.is_high_contrast();
        let card = self.status_card_look();
        let control_ground = if is_hc { Ground::Inverse } else { Ground::Base };
        let status = if is_hc {
            self.inverse_line("guest-now", &now.line, drawing.voices.now, card.ink)
        } else {
            self.line("guest-now", &now.line, drawing.voices.now)
        };
        let address = drawing
            .address
            .as_ref()
            .filter(|_| now.has_address)
            .map(|url| {
                self.typed(
                    div()
                        .id("guest-address")
                        // Named, never valued: the address is the link's secret.
                        .role(Role::Group)
                        .aria_label(SharedString::from(words::GUEST_LINK_ADDRESS))
                        .text_color(card.ink),
                    self.types.body,
                )
                .font_family(self.faces.mono)
                .child(SharedString::from(url.as_str().to_owned()))
                .into_any_element()
            });
        let note = now.has_address.then(|| {
            self.sentence(
                "guest-address-note",
                words::GUEST_ADDRESS_NOTE.into(),
                self.types.meta,
                card.muted,
            )
        });
        let buttons: Vec<AnyElement> = now
            .copy
            .iter()
            .chain(now.turn_off.iter())
            .map(|button| self.button(page, button, control_ground, cx))
            .collect();
        let armed = now.armed.as_ref().map(|armed| {
            self.armed(
                page,
                "guest-turn-off-armed",
                armed,
                drawing,
                control_ground,
                cx,
            )
        });
        let host_line = now.host_line.as_ref().map(|line| {
            self.sentence(
                "guest-host-line",
                line.clone().into(),
                self.types.meta,
                card.muted,
            )
        });
        self.typed(
            self.apply_card_frame(
                div()
                    .flex()
                    .flex_col()
                    .gap(size(self.metrics.space_m))
                    .mt(size(self.metrics.space_m))
                    .p(size(self.metrics.space_l)),
                &card,
            ),
            self.types.body,
        )
        .child(status)
        .children(address)
        .children(note)
        .child(self.row_of(buttons))
        .children(armed)
        .children(host_line)
        .into_any_element()
    }

    /// A status line in the inverted block: its mark in the status's colour on the inverse,
    /// its words in the block's ink.
    fn inverse_line(&self, id: &'static str, line: &Line, voice: Voice, ink: Hsla) -> AnyElement {
        let words = SharedString::from(line.words.clone());
        let region = div().id(id).role(Role::Label).text_color(ink);
        let region = match voice {
            Voice::Plain => region.aria_value(words.clone()),
            Voice::Told => region
                .aria_value(words.clone())
                .a11y_synthetic_children(mark_told),
            Voice::Ambient => region
                .aria_value(words.clone())
                .a11y_synthetic_children(mark_ambient),
            Voice::Held => region,
        };
        div()
            .flex()
            .items_center()
            .gap(size(self.metrics.space_s))
            .child(self.mark(colour(
                self.resolved.status_on_inverse(status_of(line.mark)),
            )))
            .child(region.flex_1().min_w_0().child(words))
            .into_any_element()
    }

    fn row_of(&self, buttons: Vec<AnyElement>) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_s))
            .children(buttons)
            .into_any_element()
    }

    /// The create section: its heading, how the last link ended, why creating waits, the
    /// duration and the two switches, then "Create Link…" or the armed block in its place.
    fn create(
        &self,
        page: &GuestLinksPage,
        create: &Create,
        drawing: &Drawing,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let ended = create
            .ended
            .as_ref()
            .map(|line| self.line("guest-ended", line, drawing.voices.ended))
            .map(|line| self.placed_ended(page, line));
        let gate = create.gate.as_ref().map(|gate| {
            let button = gate
                .button
                .as_ref()
                .map(|button| self.button(page, button, Ground::Base, cx));
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(size(self.metrics.space_s))
                .p(size(self.metrics.space_m))
                .border(size(self.metrics.rule_hairline))
                .border_color(self.colour("border/subtle"))
                .child(self.sentence(
                    "guest-gate",
                    gate.sentence.clone().into(),
                    self.types.body,
                    self.colour("fg/primary"),
                ))
                .children(button)
        });
        let radios: Vec<AnyElement> = create
            .durations
            .iter()
            .enumerate()
            .map(|(position, choice)| self.radio(page, position, choice, &create.durations, cx))
            .collect();
        let durations = div()
            .flex()
            .flex_col()
            .gap(size(6))
            .child(self.sentence(
                "guest-duration-title",
                words::GUEST_DURATION.into(),
                self.types.row_title,
                self.colour("fg/primary"),
            ))
            .child(
                div()
                    .id("guest-duration")
                    .role(Role::RadioGroup)
                    .aria_label(SharedString::from(words::GUEST_DURATION))
                    // AccessKit puts the set size on the container and a 0-based index on each item.
                    .aria_size_of_set(create.durations.len())
                    .flex()
                    .flex_wrap()
                    .gap(size(self.metrics.space_s))
                    .children(radios),
            );
        let arm = self.row_of(vec![self.button(page, &create.arm, Ground::Base, cx)]);
        let pointer_note = create.pointer_note.map(|note| {
            self.sentence(
                "guest-pointer-note",
                note.into(),
                self.types.meta,
                self.colour("fg/secondary"),
            )
        });
        let mic = create.mic.as_ref().map(|mic| {
            let mic_note = (!create.pointer.is_on).then(|| {
                self.sentence(
                    "guest-mic-note",
                    rdx_words::mic::GUEST_MIC_NOTE.into(),
                    self.types.meta,
                    self.colour("fg/secondary"),
                )
            });
            div()
                .flex()
                .flex_col()
                .gap(size(self.metrics.space_xs))
                .child(self.switch(page, mic, cx))
                .children(mic_note)
        });
        div()
            .flex()
            .flex_col()
            .pt(size(self.metrics.space_s))
            .child(self.section_heading(page, Heading::Create, "guest-create", words::GUEST_TITLE))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(size(self.metrics.space_m))
                    .mt(size(self.metrics.space_m))
                    .children(ended)
                    .children(gate)
                    .child(durations)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(size(self.metrics.space_xs))
                            .child(self.switch(page, &create.pointer, cx))
                            .children(pointer_note),
                    )
                    .child(self.switch(page, &create.sound, cx))
                    .children(mic)
                    .child(arm),
            )
            .into_any_element()
    }

    /// The "Your links" section: its heading, each link, the list's line with its retry, and
    /// what `rdx` said under it.
    fn links(
        &self,
        page: &GuestLinksPage,
        links: &Links,
        drawing: &Drawing,
        is_now_up: bool,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let rows = self.rows(page, links, drawing, is_now_up, cx);
        let empty = links.is_empty.then(|| {
            self.sentence(
                "guest-no-links",
                words::NO_LINKS.into(),
                self.types.body,
                self.colour("fg/secondary"),
            )
        });
        let said = links
            .said
            .as_ref()
            .map(|said| self.said(page, "guest-list-line", said, drawing.voices.list, cx));
        let lines = links.lines.iter().enumerate().map(|(index, line)| {
            self.sentence(
                ("guest-list-lines", index),
                line.clone().into(),
                self.types.meta,
                self.colour("fg/secondary"),
            )
        });
        div()
            .flex()
            .flex_col()
            .pt(size(SECTION_GAP))
            .child(self.section_heading(
                page,
                Heading::Links,
                "guest-your-links",
                words::YOUR_LINKS,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(size(self.metrics.space_m))
                    .mt(size(self.metrics.space_m))
                    .children(rows)
                    .children(empty)
                    .children(said)
                    .children(lines),
            )
            .into_any_element()
    }

    /// The links as a list that holds only its rows (a screen reader counts "n of m" over a
    /// list's children), named as its section is; None while there are none. Each row's place is
    /// kept as `Target::Row`'s when the list is prepainted, so a reveal shows the whole row.
    fn rows(
        &self,
        page: &GuestLinksPage,
        links: &Links,
        drawing: &Drawing,
        is_now_up: bool,
        cx: &mut Context<GuestLinksPage>,
    ) -> Option<AnyElement> {
        if links.rows.is_empty() {
            return None;
        }
        let ids: Vec<String> = links.rows.iter().map(|row| row.id.clone()).collect();
        let bounds = page.bounds.clone();
        Some(
            div()
                .on_children_prepainted(move |placed, _, _| {
                    let mut bounds = bounds.borrow_mut();
                    for (id, place) in ids.iter().zip(placed) {
                        bounds.insert(Target::Row(id.clone()), place);
                    }
                })
                .id("guest-links-list")
                .role(Role::List)
                .aria_label(SharedString::from(words::YOUR_LINKS))
                .aria_size_of_set(links.rows.len())
                .flex()
                .flex_col()
                .gap(size(self.metrics.space_m))
                .children(
                    links.rows.iter().enumerate().map(|(position, row)| {
                        self.row(page, row, position, drawing, is_now_up, cx)
                    }),
                )
                .into_any_element(),
        )
    }

    /// One link: its words (the lead) are a Tab stop that reads as its name and state
    /// (`row.spoken`) and keeps the keyboard while its revoke is under way: its computer, what
    /// it grants and when, and billing's word with its mark. Beside the lead, not inside it,
    /// stand "Revoke…" or the armed block in its place, closed by a hairline: VoiceOver does
    /// not follow the keyboard from a button onto an element that contains it, so the list
    /// item is neither named nor a Tab stop, and the ring is drawn round the whole row while
    /// the lead holds the keyboard. The lead is a section, not a group: Orca says a focused panel
    /// (a group) only when nothing comes before it, so a Tab into the row from the row above was
    /// said as the list alone, while it says a focused section's name always.
    fn row(
        &self,
        page: &GuestLinksPage,
        row: &Row,
        position: usize,
        drawing: &Drawing,
        is_now_up: bool,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let title = self.sentence(
            format!("guest-row-title-{}", row.id),
            row.computer.clone().into(),
            self.types.row_title,
            self.colour("fg/primary"),
        );
        let revoke = row
            .revoke
            .as_ref()
            .map(|revoke| self.button(page, revoke, Ground::Base, cx));
        // The page's one inverted block is the link's while one is up.
        let ground = if is_now_up {
            Ground::Base
        } else {
            Ground::Inverse
        };
        let armed = row
            .armed
            .as_ref()
            .map(|armed| self.armed(page, "guest-revoke-armed", armed, drawing, ground, cx));
        let focus = page.rows.get(&row.id);
        let lead = div()
            .id("guest-row-lead")
            .role(Role::Section)
            .aria_label(SharedString::from(row.spoken.clone()))
            .when_some(focus, |lead, focus| lead.track_focus(focus))
            .flex()
            .flex_col()
            .gap(size(self.metrics.space_xs))
            .child(title)
            .child(self.sentence(
                format!("guest-row-detail-{}", row.id),
                row.detail.clone().into(),
                self.types.meta,
                self.colour("fg/secondary"),
            ))
            .child(self.status_line(
                format!("guest-row-status-{}", row.id),
                row.status.mark,
                row.status.words.clone().into(),
                Voice::Plain,
            ));
        self.ringed_for(
            div()
                .id(format!("guest-row-{}", row.id))
                .role(Role::ListItem)
                // GPUI's ARIA-named builder takes AccessKit's 0-based index.
                .aria_position_in_set(position),
            focus,
            colour(self.resolved.focus_ring_on("bg/base")),
        )
        .flex()
        .flex_col()
        .gap(size(self.metrics.space_xs))
        .child(lead)
        .children(revoke.map(|revoke| self.row_of(vec![revoke])))
        .children(armed)
        .child(self.rule(self.metrics.rule_hairline, "border/subtle"))
        .into_any_element()
    }

    /// An inline confirmation card where the destructive button stood: question, effect, and
    /// [Cancel] [Confirm] right below.
    fn armed(
        &self,
        page: &GuestLinksPage,
        id: &'static str,
        armed: &Armed,
        drawing: &Drawing,
        ground: Ground,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let question = SharedString::from(armed.question.clone());
        let announcement = drawing
            .voices
            .announcement
            .as_ref()
            .map(|(words, is_spoken)| {
                self.sr_live_region(
                    "guest-announcement",
                    SharedString::from(words.clone()),
                    if *is_spoken { Voice::Told } else { Voice::Held },
                )
            });
        let (block, ink) = self.style_armed_card(
            div()
                .id(id)
                .role(Role::Group)
                .aria_label(question.clone())
                .relative()
                .flex()
                .flex_col()
                .gap(size(self.metrics.space_xs)),
            ground == Ground::Inverse,
        );
        let button_ground = if self.is_high_contrast() && ground == Ground::Inverse {
            Ground::Inverse
        } else {
            Ground::Base
        };
        let actions = self.row_of(vec![
            self.button(page, &armed.cancel, button_ground, cx),
            self.button(page, &armed.confirm, button_ground, cx),
        ]);
        let drawn = self
            .typed(block, self.types.body)
            .child(self.sentence(
                format!("{id}-question"),
                question,
                self.types.row_title,
                ink,
            ))
            .child(self.sentence(
                format!("{id}-effect"),
                armed.effect.clone().into(),
                self.types.body,
                if self.is_high_contrast() && ground == Ground::Inverse {
                    ink
                } else {
                    self.colour("fg/secondary")
                },
            ))
            .child(div().mt(size(self.metrics.space_xs)).child(actions))
            .children(announcement);
        self.placed_armed(page, drawn.into_any_element())
    }

    /// One of the page's buttons, with the focus handle the page keeps for its control. A
    /// press sends exactly the act the model gave it; one with none is drawn disabled.
    fn button(
        &self,
        page: &GuestLinksPage,
        button: &Button,
        ground: Ground,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let control = button.control.clone();
        let on_press = button.act.clone().map(|act| {
            let control = control.clone();
            press(cx, move |page: &mut GuestLinksPage, window, cx| {
                page.press(control.clone(), act.clone(), window, cx)
            })
        });
        let id = format!("guest-control-{}", control_key(&control));
        let label = SharedString::from(button.label.clone());
        let spoken = SharedString::from(button.name().to_owned());
        let focus = &page.focus[&control];
        let drawn = if button.is_accent && on_press.is_some() {
            self.accent_button(id, (label, spoken), ground, focus, on_press)
        } else {
            self.button_with(id, label, spoken, self.look(ground), Some(focus), on_press)
        };
        self.placed(page, Target::Control(control), drawn)
    }

    fn look(&self, ground: Ground) -> ButtonLook {
        match ground {
            Ground::Base => self.page_button_look(),
            Ground::Inverse => self.framed_button_look(Block::Inverse),
        }
    }

    /// A button filled with the accent (the page's one primary action), a tab stop that takes
    /// a press as the kit's buttons do; `(label, spoken)` are its words and its accessible name.
    fn accent_button(
        &self,
        id: String,
        (label, spoken): (SharedString, SharedString),
        ground: Ground,
        focus: &gpui::FocusHandle,
        on_press: Option<crate::kit::Press>,
    ) -> AnyElement {
        let base = div().id(id).role(Role::Button).aria_label(spoken);
        let base = match on_press {
            Some(on_press) => pressable(base, Some(focus), on_press),
            None => base.a11y_synthetic_children(mark_disabled),
        };
        self.button_element(base, label, self.accent_button_look(self.look(ground).ring))
    }

    /// A duration pill option in the Guest Links duration radio group.
    fn radio(
        &self,
        page: &GuestLinksPage,
        position: usize,
        choice: &Choice,
        durations: &[Choice],
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let label = SharedString::from(choice.button.label.clone());
        let control = choice.button.control.clone();
        let option = div()
            .id(format!("guest-control-{}", control_key(&control)))
            .role(Role::RadioButton)
            .aria_label(label.clone())
            .aria_toggled(toggled(choice.is_on))
            // GPUI's ARIA-named builder takes AccessKit's 0-based index.
            .aria_position_in_set(position);
        let is_open = choice.button.act.is_some();
        // A duration that cannot be chosen (no act) is no press and no arrow's target.
        let choose = |to: usize| {
            let sibling = durations.get(to)?;
            let (control, act) = (sibling.button.control.clone(), sibling.button.act.clone()?);
            Some(press(cx, move |page: &mut GuestLinksPage, window, cx| {
                page.press_duration(control.clone(), act.clone(), window, cx)
            }))
        };
        let option = match choose(position) {
            Some(on_press) => {
                let option = arrowed(option, position, durations.len(), choose);
                pressable(option, page.focus.get(&control), on_press)
            }
            None => option.a11y_synthetic_children(mark_disabled),
        };
        let drawn = self
            .choice_face(
                option,
                label,
                ChoiceLook {
                    is_chosen: choice.is_on,
                    is_enabled: is_open,
                    ink: self.colour("fg/primary"),
                    ring: colour(self.resolved.focus_ring_on("bg/base")),
                },
            )
            .into_any_element();
        self.placed(page, Target::Control(control), drawn)
    }

    /// A switch, named by what it lets the guest do, with its state said as on or off.
    fn switch(
        &self,
        page: &GuestLinksPage,
        choice: &Choice,
        cx: &mut Context<GuestLinksPage>,
    ) -> AnyElement {
        let label = SharedString::from(choice.button.label.clone());
        let control = choice.button.control.clone();
        let is_open = choice.button.act.is_some();
        let element = div()
            .id(format!("guest-control-{}", control_key(&control)))
            .role(Role::Switch)
            .aria_label(label.clone())
            .aria_toggled(toggled(choice.is_on));
        let element = self.chosen(page, element, choice, cx);
        let ink = if is_open {
            self.colour("fg/primary")
        } else {
            colour(self.resolved.disabled().ink)
        };
        let drawn = self
            .ringed(element, colour(self.resolved.focus_ring_on("bg/base")))
            .child(
                self.typed(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(size(self.metrics.space_m))
                        .min_h(rem(CONTROL_HEIGHT))
                        .px(size(self.metrics.space_xs))
                        .text_color(ink),
                    self.types.body,
                )
                .child(label)
                .child(self.switch_face(choice.is_on, is_open, ink)),
            )
            .into_any_element();
        self.placed(page, Target::Control(control), drawn)
    }

    /// A radio's or a switch's element made to take a press that sends its act, or marked
    /// disabled where it has none.
    fn chosen(
        &self,
        page: &GuestLinksPage,
        element: gpui::Stateful<gpui::Div>,
        choice: &Choice,
        cx: &mut Context<GuestLinksPage>,
    ) -> gpui::Stateful<gpui::Div> {
        let control = choice.button.control.clone();
        match choice.button.act.clone() {
            Some(act) => {
                let pressed = control.clone();
                let on_press = press(cx, move |page: &mut GuestLinksPage, window, cx| {
                    page.press(pressed.clone(), act.clone(), window, cx)
                });
                pressable(element, page.focus.get(&control), on_press)
            }
            None => element.a11y_synthetic_children(mark_disabled),
        }
    }
}

fn toggled(is_on: bool) -> Toggled {
    if is_on { Toggled::True } else { Toggled::False }
}

/// A control's element id within the page.
fn control_key(control: &super::model::Control) -> SharedString {
    use super::model::Control;
    match control {
        Control::Retry => "retry".into(),
        Control::CopyLink => "copy".into(),
        Control::TurnOffArm => "turn-off-arm".into(),
        Control::Cancel => "cancel".into(),
        Control::Confirm => "confirm".into(),
        Control::Gate => "gate".into(),
        Control::Duration(index) => format!("duration-{index}").into(),
        Control::Pointer => "pointer".into(),
        Control::Sound => "sound".into(),
        Control::Mic => "mic".into(),
        Control::CreateArm => "create-arm".into(),
        Control::ListRetry => "list-retry".into(),
        Control::Revoke(id) => format!("revoke-{id}").into(),
    }
}
