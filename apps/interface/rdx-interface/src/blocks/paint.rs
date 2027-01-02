//! Each block drawn in the refined desktop look: consistent rounded controls and cards, rows
//! split by hairlines, headings closed by a subtle divider, and status indicators beside their
//! words. Every colour comes from the resolver through the kit, every text size and every height
//! that holds text is in rem.

use super::controls::Ground;
use super::rules::{self, Place};
use super::{Modules, NowMark, Surface};
use crate::a11y::{mark_ambient, mark_told, spelled};
use crate::appearance::{colour, rem};
use crate::kit::{
    CONTENT_MAX_WIDTH, Kit, RADIUS_PANEL, ROW_PADDING, SECTION_GAP, Voice, size, status_of,
};
use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, Pixels, Role, SharedString,
    StatefulInteractiveElement, Styled, Window, canvas, div, fill, point, prelude::*, relative,
};
use rdx_app::look::resolve::Block as Framed;
use rdx_app_chrome::hub::{Armed, Block, CardState, Control, Field, ListRow, Page, Progress, Tone};
use rdx_words::app_shell;
use std::collections::HashMap;
use std::ops::Deref;
use std::time::Duration;

/// Widths in points.
const HERO_BODY_WIDTH: u16 = 600;
const WORDS_BASIS: u16 = 200;
const CODE_WORDS_BASIS: u16 = 240;
const FIELD_WIDTH: u16 = 384;
const QR_SIDE: u16 = 176;
const METER_HEIGHT: u16 = 8;
const NOW_LEAD_SIZE: u16 = 16;
/// The box of a feature, the ring of a wait and the knob of a switch.
const GLYPH: u16 = 15;
const GLYPH_INSET: u16 = 3;
/// The quiet zone around a QR code, in modules (the standard's four).
const QUIET_MODULES: u16 = 4;
/// One turn of a wait's ring.
const RING_TURN: Duration = Duration::from_millis(900);
/// A hero's sentence is set in its role's size at the body's weight, as `pages.css` has it.
const HERO_BODY_WEIGHT: f32 = 400.;
const CODE_WEIGHT: f32 = 700.;

pub(super) struct Painter<'a> {
    pub(super) kit: &'a Kit,
    pub(super) surface: &'a Surface<'a>,
    /// Where the footer starts among the surface's blocks: those before it are the body.
    pub(super) footer_at: usize,
    pub(super) placed: &'a HashMap<Place, FocusHandle>,
    pub(super) heading: &'a FocusHandle,
    pub(super) qr: Option<Modules>,
    pub(super) on_act: Option<&'a super::OnAct>,
    /// Whether `Buttons` blocks draw at the start, a column's gap apart ([`super::Blocks::with_buttons_at_start`]).
    pub(super) is_buttons_at_start: bool,
    /// Whether this surface renders inside a raised modal sheet (`bg/raised`).
    pub(super) is_sheet: bool,
    pub(super) pressed: &'a super::Pressed,
    pub(super) block_bounds: &'a super::Placed,
    pub(super) control_bounds: &'a super::ControlsPlaced,
    /// The announcement of the arm that stands, and whether it reaches the reader yet.
    pub(super) announcement: Option<(String, bool)>,
    /// Whether the pairing code reaches the reader yet (`crate::live`).
    pub(super) is_code_spoken: bool,
    /// How each failure paragraph is read, by its place ([`super::failures`]).
    pub(super) failure_voices: HashMap<usize, Voice>,
    pub(super) window: &'a Window,
}

impl Deref for Painter<'_> {
    type Target = Kit;

    fn deref(&self) -> &Kit {
        self.kit
    }
}

impl Painter<'_> {
    fn base_ground(&self) -> Ground {
        if self.is_sheet {
            Ground::Elevated
        } else {
            Ground::Page
        }
    }

    pub(super) fn surface(&self, cx: &mut App) -> AnyElement {
        let body = &self.surface.blocks[..self.footer_at];
        let title = self.surface.title.clone().map(|title| {
            self.heading_element("surface-title", 1, title, Some(self.heading))
                .mb(size(self.metrics.space_xl))
                .into_any_element()
        });
        let fold = self
            .surface
            .now
            .as_ref()
            .and_then(|mark| Some((mark, rules::now_fold(body)?)));
        let mut drawn = Vec::with_capacity(body.len());
        // Each drawn child's block, so a folded block is placed with its Hero.
        let mut drawn_blocks = Vec::with_capacity(body.len());
        let mut before = None;
        for (index, block) in body.iter().enumerate() {
            if fold.is_some_and(|(_, fold)| fold.with == Some(index)) {
                continue;
            }
            let gap = self.gap_before(before, block);
            let element = match fold {
                Some((mark, fold)) if fold.hero == index => self.now(mark, fold),
                _ => self.block(index, block, cx),
            };
            drawn.push(div().pt(size(gap)).child(element).into_any_element());
            drawn_blocks.push(index);
            before = Some(block);
        }
        let block_bounds = self.block_bounds.clone();
        let blocks_from = usize::from(title.is_some());
        let folded = fold.and_then(|(_, fold)| fold.with.map(|with| (fold.hero, with)));
        let is_host_strip = self.surface.page == Page::Devices;
        div()
            .on_children_prepainted(move |placed, _, _| {
                let mut bounds = block_bounds.borrow_mut();
                bounds.clear();
                let placed = placed.into_iter().skip(blocks_from);
                bounds.extend(drawn_blocks.iter().copied().zip(placed));
                if let Some((hero, with)) = folded
                    && let Some(now) = bounds.get(&hero).copied()
                {
                    bounds.insert(with, now);
                }
            })
            .id("hub-blocks")
            .flex()
            .flex_col()
            .w_full()
            .when(!is_host_strip, |column| {
                column.max_w(rem(CONTENT_MAX_WIDTH))
            })
            .children(title)
            .children(drawn)
            .into_any_element()
    }

    /// The blocks from `footer_at` on, in one row that stays in view under the body: each
    /// button row side by side, the last one at the end. None where there are none.
    pub(super) fn footer(&self, cx: &mut App) -> Option<AnyElement> {
        let blocks = self.surface.blocks;
        let footer = blocks
            .get(self.footer_at..)
            .filter(|footer| !footer.is_empty())?;
        let last = blocks.len() - 1;
        let drawn: Vec<AnyElement> = footer
            .iter()
            .enumerate()
            .map(|(offset, block)| {
                let index = self.footer_at + offset;
                match block {
                    Block::Buttons(controls) => {
                        self.controls(index, controls, self.base_ground(), "", index == last)
                    }
                    other => self.block(index, other, cx),
                }
            })
            .collect();
        Some(
            div()
                .id("hub-footer")
                .flex()
                .flex_wrap()
                .items_center()
                .w_full()
                .gap(size(self.metrics.space_s))
                .children(drawn)
                .into_any_element(),
        )
    }

    /// The space above a block: rows that belong together touch, split by their hairlines; a
    /// heading opens a section.
    fn gap_before(&self, before: Option<&Block>, block: &Block) -> u16 {
        let Some(before) = before else {
            return 0;
        };
        let is_row = |block: &Block| {
            matches!(
                block,
                Block::Card { .. }
                    | Block::List { .. }
                    | Block::Feature { .. }
                    | Block::Field { .. }
            )
        };
        match (before, block) {
            (_, Block::Heading(_)) => SECTION_GAP,
            // A list of actions: the same gap between them as the column they sit in.
            (Block::Buttons(_) | Block::Armed(_), Block::Buttons(_) | Block::Armed(_))
                if self.is_buttons_at_start =>
            {
                self.metrics.space_s
            }
            (Block::Field { .. }, Block::Field { .. }) => self.metrics.space_m,
            (
                Block::Heading(_)
                | Block::Card { .. }
                | Block::List { .. }
                | Block::Feature { .. }
                | Block::Field { .. }
                | Block::Meter { .. },
                next,
            ) if is_row(next) => 0,
            _ => self.metrics.space_m,
        }
    }

    fn block(&self, index: usize, block: &Block, cx: &mut App) -> AnyElement {
        match block {
            Block::Hero { title, body } => self.hero(index, title, body),
            Block::Heading(text) => self.section_heading(index, text),
            Block::Paragraph { text, tone } => self.paragraph(index, text, *tone),
            Block::Card {
                title,
                spoken_title,
                note,
                state,
                controls,
            } => self.card(
                index,
                title,
                spoken_title.as_deref(),
                note.as_deref(),
                state.as_ref(),
                controls,
            ),
            Block::List { name, rows } => self.list(index, name, rows),
            Block::Code { code, note, .. } => self.code(index, code, note),
            Block::Secret(text) => self.secret(index, text),
            Block::Field { field, label } => self.field(index, *field, label, cx),
            Block::Buttons(controls) => self.buttons(index, controls),
            Block::Meter {
                title,
                amount,
                per_mille,
                note,
            } => self.meter(index, title, amount, *per_mille, note.as_deref()),
            Block::Feature {
                title,
                unlocked,
                hint,
            } => self.feature(index, title, *unlocked, hint),
            Block::Loading(text) => self.loading(index, text),
            Block::Progress {
                title,
                note,
                state,
                controls,
                ..
            } => self.progress(index, title, note.as_deref(), *state, controls),
            Block::Armed(armed) => self.armed_alone(index, armed),
        }
    }

    /// An armed block that is not folded into the now block.
    fn armed_alone(&self, index: usize, armed: &Armed) -> AnyElement {
        let ground = if self.is_high_contrast() {
            Ground::Page
        } else {
            Ground::Elevated
        };
        let (card, _) = self.style_armed_card(
            div()
                .id(("armed", index))
                .relative()
                .flex()
                .flex_wrap()
                .items_center()
                .role(Role::Group)
                .aria_label(SharedString::from(armed.question.clone())),
            false,
        );
        self.typed(card, self.types.body)
            .child(self.armed(index, armed, ground))
            .into_any_element()
    }

    /// An inline confirmation card: question, effect, and [Cancel] [Confirm] right below.
    fn armed(&self, index: usize, armed: &Armed, ground: Ground) -> AnyElement {
        let ink = match ground {
            Ground::Page | Ground::Elevated => self.colour("fg/primary"),
            Ground::Inverse => colour(self.resolved.frame(Framed::Inverse).ink),
        };
        let muted = match ground {
            Ground::Page | Ground::Elevated => self.colour("fg/secondary"),
            Ground::Inverse => colour(self.resolved.frame(Framed::Inverse).ink),
        };
        let buttons = armed.controls.iter().enumerate().map(|(control, item)| {
            let place = Place {
                block: index,
                control,
                option: 0,
            };
            self.control(place, item, ground, &armed.question)
        });
        let actions = div()
            .on_children_prepainted(self.note_controls(index))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_s))
            .mt(size(self.metrics.space_xs))
            .children(buttons);
        // A whole line of its wrapping parent, and no wider: without `min_w_0` a flex item is
        // as wide as its longest sentence unwrapped, so the effect ran off the block's edge.
        div()
            .flex()
            .flex_col()
            .flex_basis(relative(1.))
            .flex_shrink(1.)
            .min_w_0()
            .max_w_full()
            .gap(size(self.metrics.space_xs))
            .child(self.sentence(
                ("armed-question", index),
                armed.question.clone().into(),
                self.types.row_title,
                ink,
            ))
            .child(self.sentence(
                ("armed-effect", index),
                armed.effect.clone().into(),
                self.types.body,
                muted,
            ))
            .child(actions)
            .children(self.announcement.as_ref().map(|(words, is_spoken)| {
                self.sr_live_region(
                    "armed-announcement",
                    SharedString::from(words.clone()),
                    if *is_spoken { Voice::Told } else { Voice::Held },
                )
            }))
            .into_any_element()
    }

    /// The surface's status banner: what this computer's host does now (its mark beside its
    /// label), the Hero's lead and note, and the row of buttons or the armed block right after it.
    /// In normal mode it sits in a compact elevated card with a status accent rail; under high
    /// contrast it uses the look's inverted frame.
    fn now(&self, mark: &NowMark, fold: rules::Fold) -> AnyElement {
        let blocks = self.surface.blocks;
        let Block::Hero { title, body } = &blocks[fold.hero] else {
            return div().into_any_element();
        };
        let is_hc = self.is_high_contrast();
        let card = self.status_card_look();
        let status = if mark.is_live { "live" } else { "idle" };
        let mark_colour = self.status_mark_on_card(status);
        let ground = if is_hc {
            Ground::Inverse
        } else {
            Ground::Elevated
        };
        let label_ink = if !mark.is_live {
            card.muted
        } else if is_hc {
            card.ink
        } else {
            colour(self.resolved.status("live").words)
        };
        let label = self
            .typed(div(), self.types.label)
            .flex()
            .items_center()
            .gap(size(6))
            .text_color(label_ink)
            .child(self.mark(mark_colour))
            .child(mark.label.clone());
        let lead = self
            .heading_element(
                ("now-lead", fold.hero),
                2,
                title.clone().into(),
                Some(self.heading),
            )
            .text_size(rem(NOW_LEAD_SIZE));
        let words = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(WORDS_BASIS))
            .min_w_0()
            .gap(size(2))
            .child(label)
            .child(lead)
            .child(
                self.sentence(
                    ("now-note", fold.hero),
                    body.clone().into(),
                    self.types.meta,
                    card.muted,
                )
                .font_weight(FontWeight(HERO_BODY_WEIGHT)),
            );
        let with = fold.with.and_then(|with| match &blocks[with] {
            Block::Buttons(controls) => Some(self.controls(with, controls, ground, title, true)),
            Block::Armed(armed) => Some(self.armed(with, armed, ground)),
            _ => None,
        });
        let rail = (!is_hc).then_some(mark_colour);
        self.banner_card(div().id(("now", fold.hero)), rail)
            .relative()
            .gap(size(self.metrics.space_m))
            .when(with.is_some(), |now| {
                now.role(Role::Group)
                    .aria_label(SharedString::from(title.clone()))
            })
            .child(words)
            .children(with)
            .into_any_element()
    }

    /// The Welcome's first hero leads as the page's one level-1 heading where the surface has
    /// no title of its own; any other hero is a level-2 line under it.
    fn hero(&self, index: usize, title: &str, body: &str) -> AnyElement {
        let blocks = self.surface.blocks;
        let leads = self.surface.title.is_none()
            && blocks
                .iter()
                .position(|block| matches!(block, Block::Hero { .. }))
                == Some(index);
        let (level, focus, role) = if leads {
            (1, Some(self.heading), self.types.lead)
        } else {
            (2, None, self.types.body)
        };
        div()
            .flex()
            .flex_col()
            .gap(size(self.metrics.space_m))
            .child(self.heading_element(("hero", index), level, title.to_owned().into(), focus))
            .child(
                self.sentence(
                    ("hero-body", index),
                    body.to_owned().into(),
                    role,
                    self.colour("fg/secondary"),
                )
                .font_weight(FontWeight(HERO_BODY_WEIGHT))
                .max_w(rem(HERO_BODY_WIDTH)),
            )
            .into_any_element()
    }

    fn section_heading(&self, index: usize, text: &str) -> AnyElement {
        self.section_header(self.heading_element(
            ("heading", index),
            2,
            text.to_owned().into(),
            None,
        ))
        .into_any_element()
    }

    /// A paragraph in its tone. A failure is its status's mark beside the sentence in the
    /// status's words colour, never the colour alone, read as [`super::failures`] decides.
    fn paragraph(&self, index: usize, text: &str, tone: Tone) -> AnyElement {
        let id = ("paragraph", index);
        let words = SharedString::from(text.to_owned());
        let body = self.types.body;
        match tone {
            Tone::Body => self
                .sentence(id, words, body, self.colour("fg/primary"))
                .into_any_element(),
            Tone::Secondary => self
                .sentence(id, words, body, self.colour("fg/secondary"))
                .into_any_element(),
            Tone::Failure => {
                let failure = self.resolved.status("failure");
                let voice = self
                    .failure_voices
                    .get(&index)
                    .copied()
                    .unwrap_or(Voice::Held);
                div()
                    .flex()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .child(self.mark(colour(failure.mark)))
                    .child(
                        // A told live region: the hub's results that come after a press are
                        // said where they appear, once the keyboard has settled.
                        self.voiced_sentence(id, words, body, colour(failure.words), voice)
                            .flex_1()
                            .min_w_0(),
                    )
                    .into_any_element()
            }
        }
    }

    /// A card: its title and note at the start, a word of state, its controls at the end. A
    /// card with controls is a group named by its title and described by its note, so a screen
    /// reader says the note as the keyboard enters the card, as Settings' groups do. Where
    /// `spoken_title` is given, the group, the title's value and the controls' names say it in
    /// place of the drawn title.
    fn card(
        &self,
        index: usize,
        title: &str,
        spoken_title: Option<&str>,
        note: Option<&str>,
        state: Option<&CardState>,
        controls: &[Control],
    ) -> AnyElement {
        let spoken = spoken_title.unwrap_or(title);
        let name = SharedString::from(spoken.to_owned());
        let words = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(WORDS_BASIS))
            .min_w_0()
            .gap(size(self.metrics.space_xs))
            .child(
                self.sentence(
                    "title",
                    title.to_owned().into(),
                    self.types.row_title,
                    self.colour("fg/primary"),
                )
                // Drawn as the title is; said as `spoken` says it.
                .aria_value(name.clone()),
            )
            .children(note.map(|note| {
                self.sentence(
                    "note",
                    note.to_owned().into(),
                    self.types.meta,
                    self.colour("fg/secondary"),
                )
            }));
        let state = state.map(|state| self.card_state(state));
        let has_controls = !controls.is_empty();
        self.row(div().id(("card", index)))
            .when(has_controls, |card| {
                card.role(Role::Group)
                    .aria_label(name.clone())
                    .when_some(note, |card, note| {
                        card.aria_description(SharedString::from(note.to_owned()))
                    })
            })
            .flex_wrap()
            .items_center()
            .gap_x(size(self.metrics.space_l))
            .gap_y(size(self.metrics.space_s))
            .child(words)
            .children(state)
            .when(has_controls, |card| {
                card.child(self.controls(index, controls, self.base_ground(), spoken, true))
            })
            .into_any_element()
    }

    /// A named list of rows that hold no control, drawn as cards are: a list that holds only its
    /// rows (a screen reader counts "n of m" over a list's children), each row one item read by
    /// its spoken words with its place in the list, as Computers' rows are. A row's words are
    /// drawn without nodes of their own, so they are not read again as loose lines. No row is a
    /// Tab stop: none has an action.
    fn list(&self, index: usize, name: &str, rows: &[ListRow]) -> AnyElement {
        let mut offset = 0;
        let items: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .map(|(position, row)| {
                let start = offset;
                offset += row.controls.len();
                self.list_row(index, position, start, row)
            })
            .collect();
        div()
            .id(("list", index))
            .role(Role::List)
            .aria_label(SharedString::from(name.to_owned()))
            .aria_size_of_set(rows.len())
            .flex()
            .flex_col()
            .children(items)
            .into_any_element()
    }

    fn list_row(
        &self,
        block: usize,
        position: usize,
        control_offset: usize,
        row: &ListRow,
    ) -> AnyElement {
        let quiet = |words: &str, role, token| {
            self.typed(div().min_w_0(), role)
                .text_color(self.colour(token))
                .child(words.to_owned())
        };
        let words = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(WORDS_BASIS))
            .min_w_0()
            .gap(size(self.metrics.space_xs))
            .child(quiet(&row.title, self.types.row_title, "fg/primary"))
            .children(
                row.note
                    .as_deref()
                    .map(|note| quiet(note, self.types.meta, "fg/secondary")),
            );
        let state = row.state.as_ref().map(|state| {
            let Some(mark) = state.mark else {
                return quiet(&state.word, self.types.label, "fg/secondary").flex_none();
            };
            let status = self.resolved.status(status_of(mark));
            self.typed(div(), self.types.label)
                .flex()
                .flex_none()
                .items_center()
                .gap(size(self.metrics.space_s))
                .text_color(colour(status.words))
                .child(self.mark(colour(status.mark)))
                .child(state.word.clone())
        });
        let row_controls = (!row.controls.is_empty()).then(|| {
            let items = row.controls.iter().enumerate().map(|(idx, item)| {
                self.control(
                    Place {
                        block,
                        control: control_offset + idx,
                        option: 0,
                    },
                    item,
                    self.base_ground(),
                    &row.title,
                )
            });
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(size(self.metrics.space_s))
                .children(items)
        });
        self.row(div().id(("list-row", position)))
            .role(Role::ListItem)
            .aria_label(SharedString::from(row.spoken.clone()))
            .aria_position_in_set(position)
            .flex_wrap()
            .items_center()
            .gap_x(size(self.metrics.space_l))
            .gap_y(size(self.metrics.space_s))
            .child(words)
            .children(state)
            .children(row_controls)
            .into_any_element()
    }

    /// A card's word of state. One with a mark is a status of the world, never the accent: its
    /// status's square mark, then the word, both in that status's colours. The word is the one
    /// Label that is read; the mark has no node of its own. One without a mark is a quiet word.
    fn card_state(&self, state: &CardState) -> AnyElement {
        let words: SharedString = state.word.clone().into();
        let Some(mark) = state.mark else {
            return self
                .sentence(
                    "state",
                    words,
                    self.types.label,
                    self.colour("fg/secondary"),
                )
                .flex_none()
                .into_any_element();
        };
        let status = self.resolved.status(status_of(mark));
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(size(self.metrics.space_s))
            .child(self.mark(colour(status.mark)))
            .child(self.sentence("state", words, self.types.label, colour(status.words)))
            .into_any_element()
    }

    /// A row of the page: padded, split from the next by a hairline.
    fn row(&self, row: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
        row.flex()
            .px(size(self.metrics.space_s))
            .py(size(ROW_PADDING))
            .border_b(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/subtle"))
    }

    /// Notes where each child of a row of `block`'s controls was prepainted, by its place among
    /// them, so a surface can scroll to the control that holds the keyboard when its block is
    /// taller than the view.
    fn note_controls(
        &self,
        block: usize,
    ) -> impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + use<> {
        let control_bounds = self.control_bounds.clone();
        move |placed, _, _| {
            control_bounds.borrow_mut().extend(
                placed
                    .into_iter()
                    .enumerate()
                    .map(|(control, bounds)| ((block, control), bounds)),
            );
        }
    }

    /// A block's controls side by side, at the end of the row (`is_end`) or of the width. The row
    /// has an element id of its block's index, so the controls of two rows of one surface (the
    /// footer's, say) never share an id path, which would give them one accessible node.
    pub(super) fn controls(
        &self,
        block: usize,
        controls: &[Control],
        ground: Ground,
        name: &str,
        is_end: bool,
    ) -> AnyElement {
        div()
            .on_children_prepainted(self.note_controls(block))
            .id(("controls", block))
            .flex()
            .flex_wrap()
            .items_center()
            .when(is_end || !self.is_buttons_at_start, |row| row.justify_end())
            .gap(size(self.metrics.space_s))
            .when(is_end, |row| row.ml_auto())
            .children(controls.iter().enumerate().map(|(index, control)| {
                let place = Place {
                    block,
                    control: index,
                    option: 0,
                };
                self.control(place, control, ground, name)
            }))
            .into_any_element()
    }

    /// The pairing code, large in the mono face and spoken character by character, what it is for
    /// under it, and the invitation's QR code beside them. The code is a told live region (it
    /// appears only after the Show Code press), so it is heard once as it appears and once more for
    /// each new code, once the keyboard has settled (the sheet's title takes it as the sheet
    /// opens); until then it is drawn with no value and not live. The note under it, whose
    /// countdown changes every second, is not live.
    fn code(&self, index: usize, code: &str, note: &str) -> AnyElement {
        let shown = SharedString::from(code.to_owned());
        let region = div().id("code").role(Role::Label);
        let region = if self.is_code_spoken {
            region
                .aria_value(SharedString::from(spelled(code)))
                .a11y_synthetic_children(mark_told)
        } else {
            region
        };
        let value = self
            .typed(region, self.types.page_title)
            .font_family(self.faces.mono)
            .font_weight(FontWeight(CODE_WEIGHT))
            .text_color(self.colour("fg/primary"))
            .child(shown);
        let words = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(CODE_WORDS_BASIS))
            .min_w_0()
            .gap(size(self.metrics.space_s))
            .child(value)
            .child(self.sentence(
                "note",
                note.to_owned().into(),
                self.types.body,
                self.colour("fg/secondary"),
            ));
        div()
            .id(("code", index))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_xl))
            .px(size(self.metrics.space_s))
            .py(size(self.metrics.space_l))
            .border_b(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/subtle"))
            .child(words)
            .children(self.qr.clone().map(|modules| self.qr_panel(modules)))
            .into_any_element()
    }

    /// The QR code, hidden from accessibility (no element of it has a role): dark modules on a
    /// light paper in every theme, since a QR code is read only on a light ground. The paper
    /// and ink are the lighter and the darker of the page's base and ink, framed by a hairline. Modules are whole device pixels, so they stay
    /// crisp, and the quiet zone is part of the paper.
    fn qr_panel(&self, modules: Modules) -> AnyElement {
        let (paper, ink) = if self.resolved.is_ground_dark() {
            (self.colour("fg/primary"), self.colour("bg/base"))
        } else {
            (self.colour("bg/base"), self.colour("fg/primary"))
        };
        let scale = self.window.scale_factor();
        div()
            .flex_none()
            .size(rem(QR_SIDE))
            .border(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/strong"))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        paint_qr(window, bounds, &modules, scale, paper, ink)
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// A guest link's address, in mono, named by itself.
    fn secret(&self, index: usize, text: &str) -> AnyElement {
        div()
            .id(("secret", index))
            .px(size(self.metrics.space_m))
            .py(size(10))
            .rounded(size(RADIUS_PANEL))
            .border(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/strong"))
            .bg(self.colour("bg/sunken"))
            .child(self.sentence(
                "secret-text",
                text.to_owned().into(),
                self.types.label,
                self.colour("fg/primary"),
            ))
            .into_any_element()
    }

    /// A text field under its label, named by it. A field shows its focus however it got it,
    /// as the search field does.
    fn field(&self, index: usize, field: Field, label: &str, cx: &mut App) -> AnyElement {
        let fields = self.surface.fields;
        fields.name(field, label, cx);
        let input = fields.input(field);
        let is_focused = input.focus_handle(cx).is_focused(self.window);
        let ground = if self.is_sheet {
            "bg/raised"
        } else {
            "bg/base"
        };
        div()
            .id(("field", index))
            .flex()
            .flex_col()
            .gap(size(self.metrics.space_xs))
            .py(size(self.metrics.space_xs))
            .child(self.sentence(
                "label",
                label.to_owned().into(),
                self.types.meta,
                self.colour("fg/secondary"),
            ))
            .child(
                div()
                    .w_full()
                    .max_w(rem(FIELD_WIDTH))
                    .child(self.text_input(input, is_focused, ground, None)),
            )
            .into_any_element()
    }

    fn buttons(&self, index: usize, controls: &[Control]) -> AnyElement {
        div()
            .id(("buttons", index))
            .when(!self.is_buttons_at_start, |block| {
                block.pt(size(self.metrics.space_m))
            })
            .child(self.controls(index, controls, self.base_ground(), "", false))
            .into_any_element()
    }

    /// How much of an amount is used: a meter with its value in words, named by its title, and
    /// a bar where there is a cap.
    fn meter(
        &self,
        index: usize,
        title: &str,
        amount: &str,
        per_mille: Option<u16>,
        note: Option<&str>,
    ) -> AnyElement {
        let name = SharedString::from(title.to_owned());
        let amount = SharedString::from(amount.to_owned());
        let head = div()
            .flex()
            .flex_wrap()
            .justify_between()
            .items_baseline()
            .gap_x(size(self.metrics.space_l))
            .gap_y(size(self.metrics.space_s))
            .child(self.sentence(
                "title",
                name.clone(),
                self.types.row_title,
                self.colour("fg/primary"),
            ))
            .child(self.sentence(
                "amount",
                amount.clone(),
                self.types.label,
                self.colour("fg/primary"),
            ));
        let bar = per_mille.map(|used| {
            let used = used.min(1000);
            div()
                .id("bar")
                .role(Role::Meter)
                .aria_label(name)
                .aria_value(amount)
                .aria_numeric_value(f64::from(used))
                .aria_min_numeric_value(0.)
                .aria_max_numeric_value(1000.)
                .w_full()
                .h(rem(METER_HEIGHT))
                .rounded_full()
                .overflow_hidden()
                .border(size(self.metrics.rule_hairline))
                .border_color(self.colour("border/strong"))
                .bg(self.colour("bg/sunken"))
                .child(
                    div()
                        .h_full()
                        .rounded_full()
                        .w(gpui::relative(f32::from(used) / 1000.))
                        .bg(self.colour(if self.is_high_contrast() {
                            "fg/primary"
                        } else {
                            "accent"
                        })),
                )
        });
        self.row(div().id(("meter", index)))
            .flex_col()
            .gap(size(self.metrics.space_s))
            .child(head)
            .children(bar)
            .children(note.map(|note| {
                self.sentence(
                    "note",
                    note.to_owned().into(),
                    self.types.meta,
                    self.colour("fg/secondary"),
                )
            }))
            .into_any_element()
    }

    /// A feature of the plan, read as a read-only checkbox: a filled box and "Included" where
    /// the plan has it; an empty box, quieter words, the plan's word and its hint where not.
    fn feature(&self, index: usize, title: &str, unlocked: bool, hint: &str) -> AnyElement {
        let ink = if unlocked {
            self.colour("fg/primary")
        } else {
            self.colour("fg/muted")
        };
        let hint = (!unlocked).then(|| SharedString::from(hint.to_owned()));
        let tick = div()
            .flex_none()
            .size(rem(GLYPH))
            .p(rem(GLYPH_INSET))
            .rounded(size(3))
            .border(size(self.metrics.rule_hairline))
            .border_color(ink)
            .when(unlocked, |tick| {
                tick.child(div().size_full().rounded(size(1)).bg(ink))
            });
        let words = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(size(self.metrics.space_xs))
            .child(
                self.typed(div(), self.types.row_title)
                    .text_color(ink)
                    .child(title.to_owned()),
            )
            .children(hint.clone().map(|hint| {
                self.typed(div(), self.types.meta)
                    .text_color(ink)
                    .child(hint)
            }));
        let plan = if unlocked {
            app_shell::PLAN_INCLUDED
        } else {
            app_shell::PREMIUM_ONLY
        };
        self.row(div().id(("feature", index)))
            .role(Role::CheckBox)
            .aria_label(SharedString::from(title.to_owned()))
            .aria_toggled(if unlocked {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .when_some(hint, |feature, hint| feature.aria_description(hint))
            .a11y_synthetic_children(|builder| builder.parent_node().set_read_only())
            .items_start()
            .gap(size(self.metrics.space_m))
            .child(tick)
            .child(words)
            .child(
                self.typed(div().flex_none(), self.types.label)
                    .text_color(ink)
                    .child(plan),
            )
            .into_any_element()
    }

    /// Waiting for what the page shows: elevated status banner (inverted under high contrast),
    /// a turning ring (still under reduced motion) and its sentence as an ambient live region.
    fn loading(&self, index: usize, text: &str) -> AnyElement {
        let card = self.status_card_look();
        let rail =
            (!self.is_high_contrast()).then(|| colour(self.resolved.status("progress").mark));
        self.banner_card(div().id(("loading", index)), rail)
            .justify_start()
            .gap(size(self.metrics.space_m))
            .child(self.ring(card.ink))
            .child(
                self.sentence(
                    "loading-text",
                    text.to_owned().into(),
                    self.types.body,
                    card.ink,
                )
                .a11y_synthetic_children(mark_ambient),
            )
            .into_any_element()
    }

    /// Elevated status banner in normal mode (with an optional status accent rail), or the look's
    /// inverted frame under high contrast / forced colours.
    fn banner_card(
        &self,
        block: gpui::Stateful<gpui::Div>,
        rail: Option<Hsla>,
    ) -> gpui::Stateful<gpui::Div> {
        let is_hc = self.is_high_contrast();
        let look = self.status_card_look();
        let card = self.typed(
            self.apply_card_frame(
                block
                    .when(!is_hc, Styled::overflow_hidden)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .px(size(self.metrics.space_l))
                    .py(size(self.metrics.space_m)),
                &look,
            ),
            self.types.body,
        );
        match rail.filter(|_| !is_hc) {
            Some(accent) => card.pl(size(18)).child(
                div()
                    .absolute()
                    .top(size(10))
                    .bottom(size(10))
                    .left_0()
                    .w(size(self.metrics.rule_tab))
                    .rounded_tr(size(3))
                    .rounded_br(size(3))
                    .bg(accent),
            ),
            None => card,
        }
    }

    /// A ring of four sides, one of them open, the opening going round. Under reduced motion
    /// GPUI draws the first moment, so the ring stands still with its top open.
    fn ring(&self, ink: Hsla) -> AnyElement {
        let side = size(self.metrics.rule_heavy);
        div()
            .relative()
            .flex_none()
            .size(rem(GLYPH))
            .with_animation(
                "ring-turn",
                Animation::new(RING_TURN).repeat(),
                move |ring, delta| {
                    let open = (delta * 4.) as usize % 4;
                    let side_bar = |index: usize| {
                        let bar = div().absolute().bg(ink);
                        match index {
                            0 => bar.top_0().left_0().right_0().h(side),
                            1 => bar.top_0().right_0().bottom_0().w(side),
                            2 => bar.bottom_0().left_0().right_0().h(side),
                            _ => bar.top_0().left_0().bottom_0().w(side),
                        }
                    };
                    ring.children((0..4).filter(|&i| i != open).map(side_bar))
                },
            )
            .into_any_element()
    }

    /// A hosting change. Working and done are the page's one inverted block (a ring, then the
    /// live mark); a failure is a row barred and marked in the failure's colour, with why and
    /// its controls. The title and note are a told live region.
    fn progress(
        &self,
        index: usize,
        title: &str,
        note: Option<&str>,
        state: Progress,
        controls: &[Control],
    ) -> AnyElement {
        let is_failed = state == Progress::Failed;
        let is_hc = self.is_high_contrast();
        let (mark, title_ink, note_ink, ground, rail) = match state {
            Progress::Working | Progress::Done => {
                let card = self.status_card_look();
                let is_working = state == Progress::Working;
                let status = if is_working { "progress" } else { "live" };
                let mark_colour = self.status_mark_on_card(status);
                let mark = if is_working {
                    self.ring(if is_hc { card.ink } else { mark_colour })
                } else {
                    self.mark(mark_colour).into_any_element()
                };
                let ground = if is_hc {
                    Ground::Inverse
                } else {
                    Ground::Elevated
                };
                let rail = (!is_hc).then_some(mark_colour);
                (mark, card.ink, card.muted, ground, rail)
            }
            Progress::Failed => {
                let failure = self.resolved.status("failure");
                (
                    self.mark(colour(failure.mark)).into_any_element(),
                    colour(failure.words),
                    self.colour("fg/secondary"),
                    Ground::Page,
                    None,
                )
            }
        };
        let spoken = match note {
            Some(note) => format!("{title} {note}"),
            None => title.to_owned(),
        };
        let words = div()
            .id("progress-words")
            .role(Role::Label)
            .aria_value(SharedString::from(spoken))
            .a11y_synthetic_children(mark_told)
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(WORDS_BASIS))
            .min_w_0()
            .gap(size(self.metrics.space_xs))
            .child(
                self.typed(div(), self.types.row_title)
                    .text_color(title_ink)
                    .child(title.to_owned()),
            )
            .children(note.map(|note| {
                self.typed(div(), self.types.meta)
                    .text_color(note_ink)
                    .child(note.to_owned())
            }));
        let block = div().id(("progress", index));
        let block = if is_failed {
            self.typed(
                block
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .px(size(self.metrics.space_l))
                    .py(size(self.metrics.space_m))
                    .rounded(size(RADIUS_PANEL))
                    .border_l(size(self.metrics.rule_tab))
                    .border_color(colour(self.resolved.status("failure").mark)),
                self.types.body,
            )
        } else {
            self.banner_card(block, rail).relative()
        };
        block
            .gap(size(self.metrics.space_m))
            .child(mark)
            .child(words)
            .when(!controls.is_empty(), |block| {
                block.child(self.controls(index, controls, ground, title, true))
            })
            .into_any_element()
    }
}

/// Paints the QR code into `bounds`: the paper, then each run of dark modules, in whole device
/// pixels per module, centred.
fn paint_qr(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    modules: &(u16, Vec<bool>),
    scale: f32,
    paper: Hsla,
    ink: Hsla,
) {
    let (side, dark) = modules;
    let side = usize::from(*side);
    let quiet = usize::from(QUIET_MODULES);
    let across = (side + 2 * quiet) as f32;
    let width = f32::from(bounds.size.width.min(bounds.size.height));
    let module = ((width * scale / across).floor().max(1.)) / scale;
    let inset = (width - module * across) / 2.;
    let origin = point(
        bounds.origin.x + Pixels::from(inset),
        bounds.origin.y + Pixels::from(inset),
    );
    window.paint_quad(fill(bounds, paper));
    for y in 0..side {
        let mut x = 0;
        while x < side {
            if !dark[y * side + x] {
                x += 1;
                continue;
            }
            let start = x;
            while x < side && dark[y * side + x] {
                x += 1;
            }
            let run = Bounds {
                origin: point(
                    origin.x + Pixels::from((start + quiet) as f32 * module),
                    origin.y + Pixels::from((y + quiet) as f32 * module),
                ),
                size: gpui::size(
                    Pixels::from((x - start) as f32 * module),
                    Pixels::from(module),
                ),
            };
            window.paint_quad(fill(run, ink));
        }
    }
}
