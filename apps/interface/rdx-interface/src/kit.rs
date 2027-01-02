//! The drawing kit every surface of the interface shares. Every colour comes from the resolved
//! look, every size from `look::metrics()` and `look::type_scale()`; text sizes and the heights
//! that hold text are in rem, so the text size reaches them.

use crate::a11y::{mark_ambient, mark_busy, mark_disabled, mark_told, push_text_run};
use crate::appearance::{colour, rem};
use crate::blocks::arrow_choice;
use crate::fonts::Faces;
use crate::text_input::{Input, InputState};
use gpui::{
    AccessibleAction, Animation, AnimationExt, AnyElement, App, Context, ElementId, Entity,
    FocusHandle, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels, Role,
    SharedString, StatefulInteractiveElement, Styled, Window, div, ease_in_out,
    prelude::FluentBuilder, px, relative, transparent_black,
};
use rdx_app::look::resolve::{Block as Framed, Mode, Resolved};
use rdx_app::look::{self, Face, Metrics, TypeRole, TypeScale};
use rdx_app_chrome::hub::Mark;
use rdx_words::app_shell;
use std::rc::Rc;
use std::time::Duration;

/// What a button does when pressed, by mouse, keyboard or a screen reader.
pub type Press = Rc<dyn Fn(&mut Window, &mut App)>;

/// A [`Press`] that runs `action` on the view `cx` belongs to.
pub fn press<V: 'static>(
    cx: &Context<V>,
    action: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Press {
    let listener = cx.listener(move |view, _: &(), window, cx| action(view, window, cx));
    Rc::new(move |window, cx| listener(&(), window, cx))
}

#[cfg(target_os = "macos")]
pub const PLATFORM: app_shell::Platform = app_shell::Platform::Mac;
#[cfg(target_os = "windows")]
pub const PLATFORM: app_shell::Platform = app_shell::Platform::Windows;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const PLATFORM: app_shell::Platform = app_shell::Platform::Linux;

/// Layout constants that sit beside `look::metrics()`.
pub const RADIUS_CONTROL: u16 = 6;
pub const RADIUS_PANEL: u16 = 8;
pub const RADIUS_RING: u16 = 8;
pub const CONTROL_HEIGHT: u16 = 32;
pub const PANE_MARGIN: u16 = 24;
pub const PANE_GAP: u16 = 12;
pub const SECTION_GAP: u16 = 20;
pub const ROW_PADDING: u16 = 8;
pub const CONTENT_MAX_WIDTH: u16 = 760;

const PANE_TOP: u16 = 20;
const BUTTON_TEXT_SIZE: u16 = 13;
const PROGRESS_FILL: f32 = 0.4;
const PROGRESS_SLIDE: Duration = Duration::from_millis(2_400);

/// A switch's track and its knob, in points.
const TRACK_WIDTH: u16 = 38;
const TRACK_HEIGHT: u16 = 22;
const KNOB: u16 = 16;
const KNOB_INSET: u16 = 2;
/// A choice mark and its inner indicator's inset.
const CHOICE_MARK: u16 = 15;
const CHOICE_INSET: u16 = 3;

/// How one choice of a menu looks: whether it is the one chosen and can be used, its plain ink
/// and the ring it takes on keyboard focus where it sits.
pub struct ChoiceLook {
    pub is_chosen: bool,
    pub is_enabled: bool,
    pub ink: Hsla,
    pub ring: Hsla,
}

/// Surface colours for an elevated status card (raised panel in normal mode, inverted block
/// under high contrast / forced colours).
pub struct CardLook {
    pub fill: Hsla,
    pub ink: Hsla,
    pub muted: Hsla,
    pub border: Hsla,
    pub border_width: u16,
}

/// How a button looks where it sits: the ring it takes on keyboard focus, optional surface and
/// hover fills, and its ink and border.
pub struct ButtonLook {
    pub ring: Hsla,
    pub fill: Option<Hsla>,
    pub hover: Option<Hsla>,
    pub ink: Hsla,
    pub border: Hsla,
}

pub fn size(points: u16) -> Pixels {
    px(f32::from(points))
}

/// Makes `element` take a press by mouse, by Enter or Space on keyboard focus, and by the
/// accessibility Click request itself: GPUI's fallback clicks at the centre of the node's
/// bounds, which misses an element scrolled out of view. The element is a tab stop; it keeps
/// `focus` where its owner keeps the focus handle (which must be made a tab stop).
pub fn pressable<E: StatefulInteractiveElement + Styled>(
    element: E,
    focus: Option<&FocusHandle>,
    on_press: Press,
) -> E {
    let on_click = on_press.clone();
    let element = match focus {
        Some(focus) => element.track_focus(focus),
        None => element.focusable().tab_stop(true),
    };
    element
        .cursor_pointer()
        .on_click(move |_, window, cx| on_click(window, cx))
        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
            on_press(window, cx)
        })
}

/// Slightly darkens light/mid fills and brightens very dark fills for hover feedback on filled buttons.
pub fn hover_fill(fill: Hsla) -> Hsla {
    let l = if fill.l < 0.25 {
        (fill.l + 0.08).min(1.0)
    } else {
        (fill.l - 0.06).max(0.0)
    };
    Hsla { l, ..fill }
}

/// Makes `element`, option `at` of a radio group of `count`, take the arrow keys as a radio
/// group's do: an unmodified arrow moves the keyboard to the neighbouring option and chooses
/// it, wrapping ([`arrow_choice`], the one key rule), and the key goes no further. `choose`
/// gives the press that chooses option `to`, or None where it cannot be chosen (disabled),
/// which no arrow then reaches. Only the group's chosen option is a Tab stop, which its owner
/// decides in each drawing.
pub fn arrowed<E: InteractiveElement>(
    element: E,
    at: usize,
    count: usize,
    choose: impl Fn(usize) -> Option<Press>,
) -> E {
    let targets: Vec<(usize, Press)> = ["down", "up"]
        .into_iter()
        .filter_map(|key| arrow_choice(key, at, count))
        .filter(|to| *to != at)
        .filter_map(|to| Some((to, choose(to)?)))
        .collect();
    if targets.is_empty() {
        return element;
    }
    element.on_key_down(move |event, window, cx| {
        let keystroke = &event.keystroke;
        if keystroke.modifiers.modified() {
            return;
        }
        let Some(to) = arrow_choice(&keystroke.key, at, count) else {
            return;
        };
        if let Some((_, choose)) = targets.iter().find(|(target, _)| *target == to) {
            cx.stop_propagation();
            choose(window, cx);
        }
    })
}

/// The look's status binding a hub status line's mark is drawn in: the state of the world, never
/// the accent.
pub fn status_of(mark: Mark) -> &'static str {
    match mark {
        Mark::Ok => "live",
        Mark::Idle => "idle",
        Mark::Progress => "progress",
        Mark::Warning => "warning",
        Mark::Failure => "failure",
    }
}

/// How a line's words reach a screen reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Voice {
    /// Read where the reader comes to them.
    Plain,
    /// A told live region: the outcome of a press or of typing in this window, said at once as
    /// it appears and as it changes (assertive on AT-SPI and UIA).
    Told,
    /// An ambient live region: a change the world made, not one a press in this window asked
    /// for, said as it appears and as it changes but after what is being said (polite on AT-SPI
    /// and UIA). macOS says both classes at high priority.
    Ambient,
    /// A live region whose new words wait until the keyboard has settled after its last move
    /// (`crate::live`): drawn, with no value and not live yet.
    Held,
}

pub struct Kit {
    pub resolved: Resolved,
    pub metrics: Metrics,
    pub types: TypeScale,
    pub faces: Faces,
    /// What held the keyboard as this drawing began, so a button that is drawn disabled keeps a
    /// focus it already holds ([`Kit::button_with`]).
    held: Option<FocusHandle>,
    /// Whether the last input was the keyboard, as this drawing began: a focus ring is drawn only
    /// then ([`Kit::ringed_for`]), as GPUI draws a `focus_visible` style.
    is_keyboard: bool,
}

impl Kit {
    pub fn new(resolved: Resolved, faces: Faces, held: Option<FocusHandle>) -> Self {
        Self {
            resolved,
            metrics: look::metrics(),
            types: look::type_scale(),
            faces,
            held,
            is_keyboard: false,
        }
    }

    /// This kit for a drawing whose last input was, or was not, the keyboard.
    pub fn with_keyboard(mut self, is_keyboard: bool) -> Self {
        self.is_keyboard = is_keyboard;
        self
    }

    /// Whether `focus` held the keyboard as this drawing began.
    fn holds(&self, focus: &FocusHandle) -> bool {
        self.held.as_ref() == Some(focus)
    }

    pub fn colour(&self, token: &str) -> Hsla {
        colour(self.resolved.colour(token))
    }

    pub fn is_high_contrast(&self) -> bool {
        self.resolved.mode() != Mode::Normal
    }

    pub fn typed<E: Styled>(&self, element: E, role: TypeRole) -> E {
        let element = element
            .text_size(rem(role.size))
            .font_weight(FontWeight(f32::from(role.weight)));
        match role.face {
            Face::Mono => element.font_family(self.faces.mono),
            // Set on the window's root, which every element and the search field inherit.
            Face::Sans => element,
        }
    }

    pub fn button_label<E: Styled>(&self, element: E) -> E {
        element
            .text_size(rem(BUTTON_TEXT_SIZE))
            .font_weight(FontWeight(500.))
    }

    /// A rule across the pane: a hairline between rows, or a stronger rule under high contrast.
    pub fn rule(&self, height: u16, token: &str) -> impl IntoElement {
        div()
            .w_full()
            .h(size(height))
            .flex_none()
            .bg(self.colour(token))
    }

    /// The divider under a section heading: subtle hairline in normal mode, heavy ink rule in
    /// high contrast.
    pub fn section_rule(&self) -> impl IntoElement {
        if self.is_high_contrast() {
            self.rule(self.metrics.rule_heavy, "fg/primary")
        } else {
            self.rule(self.metrics.rule_hairline, "border/subtle")
        }
    }

    /// A section heading stacked above its divider rule.
    pub fn section_header(&self, heading: impl IntoElement) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(size(6))
            .child(heading)
            .child(self.section_rule())
    }

    /// Surface colours for an elevated status card (inverted under high contrast / forced colours).
    pub fn status_card_look(&self) -> CardLook {
        if self.is_high_contrast() {
            let frame = self.resolved.frame(Framed::Inverse);
            CardLook {
                fill: colour(frame.fill),
                ink: colour(frame.ink),
                muted: self.colour("fg/on-inverse-muted"),
                border: colour(frame.border),
                border_width: frame.border_width,
            }
        } else {
            CardLook {
                fill: self.colour("bg/raised"),
                ink: self.colour("fg/primary"),
                muted: self.colour("fg/secondary"),
                border: self.colour("border/strong"),
                border_width: self.metrics.rule_hairline,
            }
        }
    }

    /// Applies a [`CardLook`]'s panel corners, border, fill and text ink to `element`.
    pub fn apply_card_frame<E: Styled>(&self, element: E, look: &CardLook) -> E {
        element
            .rounded(size(self.metrics.card_radius))
            .border(size(look.border_width))
            .border_color(look.border)
            .bg(look.fill)
            .text_color(look.ink)
    }

    /// The status mark colour appropriate inside a status card (inverse under high contrast,
    /// standard status mark in normal mode).
    pub fn status_mark_on_card(&self, status: &str) -> Hsla {
        if self.is_high_contrast() {
            colour(self.resolved.status_on_inverse(status))
        } else {
            colour(self.resolved.status(status).mark)
        }
    }

    /// Styles an armed confirmation card and returns its text ink: a raised warning-bordered card
    /// in normal mode, and either the look's inverted frame (`hc_inverse`) or a heavy-bordered
    /// transparent card on the page's base under high contrast / forced colours.
    pub fn style_armed_card<E: Styled>(&self, element: E, hc_inverse: bool) -> (E, Hsla) {
        let (fill, ink, border, border_width) = if !self.is_high_contrast() {
            (
                Some(self.colour("bg/raised")),
                self.colour("fg/primary"),
                colour(self.resolved.status("warning").mark),
                self.metrics.rule_heavy,
            )
        } else if hc_inverse {
            let frame = self.resolved.frame(Framed::Inverse);
            (
                Some(colour(frame.fill)),
                colour(frame.ink),
                colour(frame.border),
                frame.border_width,
            )
        } else {
            let ink = self.colour("fg/primary");
            (None, ink, ink, self.metrics.rule_heavy)
        };
        let styled = element
            .p(size(self.metrics.space_m))
            .rounded(size(RADIUS_PANEL))
            .border(size(border_width))
            .border_color(border)
            .text_color(ink);
        let styled = match fill {
            Some(fill) => styled.bg(fill),
            None => styled,
        };
        (styled, ink)
    }

    /// A status indicator dot.
    pub fn mark(&self, fill: Hsla) -> impl IntoElement {
        div()
            .size(size(self.metrics.status_mark))
            .flex_none()
            .rounded_full()
            .bg(fill)
    }

    /// Every focusable thing keeps a border of the heavy rule's width, which takes the ring's
    /// colour on keyboard focus, so the ring never moves anything. Without focus the border is
    /// clear: what shows through it is the fill under it, the row's hover among them.
    pub fn ringed<E: InteractiveElement + Styled>(&self, element: E, ring: Hsla) -> E {
        element
            .rounded(size(RADIUS_RING))
            .border(size(self.metrics.rule_heavy))
            .border_color(transparent_black())
            .focus_visible(move |style| style.border_color(ring))
    }

    /// [`Kit::ringed`] for an element that is not itself a tab stop but stands for one: a row
    /// whose own Tab stop (`focus`) is a child of it, so that the ring is drawn round the whole
    /// row while that child holds the keyboard. The element must not track `focus` itself: a
    /// focusable ancestor of a row's buttons is a node a screen reader does not follow the
    /// keyboard onto.
    pub fn ringed_for<E: Styled>(&self, element: E, focus: Option<&FocusHandle>, ring: Hsla) -> E {
        let is_ringed = self.is_keyboard && focus.is_some_and(|focus| self.holds(focus));
        element
            .rounded(size(RADIUS_CONTROL))
            .border(size(self.metrics.rule_heavy))
            .border_color(if is_ringed { ring } else { transparent_black() })
    }

    pub fn heading(
        &self,
        id: impl Into<ElementId>,
        level: usize,
        title: SharedString,
    ) -> AnyElement {
        self.heading_with(id, level, title, None)
    }

    /// A switch's face: its track and knob. On, the track takes the accent (the state of a
    /// control) and the knob stands at the end; off, it sits on a quiet sunken track with a
    /// crisp border in normal mode or in `ink` under high contrast; disabled, in disabled colours.
    pub fn switch_face(&self, is_on: bool, is_enabled: bool, ink: Hsla) -> gpui::Div {
        let accent = self.resolved.frame(Framed::AccentButton);
        let (track, edge, knob) = match (is_enabled, is_on) {
            (false, _) => {
                let disabled = self.resolved.disabled();
                (None, colour(disabled.border), colour(disabled.ink))
            }
            (true, true) => (
                Some(colour(accent.fill)),
                colour(accent.border),
                colour(accent.ink),
            ),
            (true, false) if self.is_high_contrast() => (None, ink, ink),
            (true, false) => (
                Some(self.colour("bg/sunken")),
                self.colour("border/strong"),
                self.colour("fg/secondary"),
            ),
        };
        div()
            .flex()
            .items_center()
            .when(is_on, |face| face.justify_end())
            .w(rem(TRACK_WIDTH))
            .h(rem(TRACK_HEIGHT))
            .px(rem(KNOB_INSET))
            .rounded_full()
            .border(size(self.metrics.rule_hairline))
            .border_color(edge)
            .when_some(track, |face, track| face.bg(track))
            .child(div().flex_none().size(rem(KNOB)).rounded_full().bg(knob))
    }

    /// One radio choice drawn on `element`, a stop its caller made: the reserved ring, a compact
    /// pill with a circular radio dot filled with the accent when chosen, and its words.
    pub fn choice_face(
        &self,
        element: gpui::Stateful<gpui::Div>,
        label: SharedString,
        look: ChoiceLook,
    ) -> gpui::Stateful<gpui::Div> {
        self.pick_face(element, label, look, true)
    }

    /// One checkbox choice drawn on `element`: same compact pill styling with a rounded square
    /// check mark.
    pub fn checkbox_face(
        &self,
        element: gpui::Stateful<gpui::Div>,
        label: SharedString,
        look: ChoiceLook,
    ) -> gpui::Stateful<gpui::Div> {
        self.pick_face(element, label, look, false)
    }

    fn pick_face(
        &self,
        element: gpui::Stateful<gpui::Div>,
        label: SharedString,
        look: ChoiceLook,
        is_radio: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let is_hc = self.is_high_contrast();
        let (ink, fill, mark_border, pill_bg, pill_border) = if !look.is_enabled {
            let disabled = self.resolved.disabled();
            let ink = colour(disabled.ink);
            let border = colour(disabled.border);
            (ink, ink, border, None, border)
        } else {
            let ink = look.ink;
            let fill = colour(self.resolved.frame(Framed::AccentButton).fill);
            let (mark_border, pill_bg, pill_border) = if is_hc {
                (
                    ink,
                    None,
                    if look.is_chosen {
                        ink
                    } else {
                        transparent_black()
                    },
                )
            } else if look.is_chosen {
                (
                    fill,
                    Some(self.colour("bg/raised")),
                    self.colour("border/strong"),
                )
            } else {
                (
                    self.colour("border/strong"),
                    None,
                    self.colour("border/subtle"),
                )
            };
            (ink, fill, mark_border, pill_bg, pill_border)
        };
        let mark = div()
            .flex_none()
            .size(rem(CHOICE_MARK))
            .p(rem(CHOICE_INSET))
            .map(|mark| {
                if is_radio {
                    mark.rounded_full()
                } else {
                    mark.rounded(size(3))
                }
            })
            .border(size(self.metrics.rule_hairline))
            .border_color(mark_border)
            .when(look.is_chosen, |mark| {
                mark.child(
                    div()
                        .size_full()
                        .map(|dot| {
                            if is_radio {
                                dot.rounded_full()
                            } else {
                                dot.rounded(size(1))
                            }
                        })
                        .bg(fill),
                )
            });
        let hover = look.is_enabled.then(|| self.colour("bg/hover"));
        self.ringed(element, look.ring).child(
            div()
                .flex()
                .items_center()
                .gap(size(self.metrics.space_s))
                .min_h(rem(CONTROL_HEIGHT))
                .px(size(10))
                .rounded(size(RADIUS_CONTROL))
                .border(size(self.metrics.rule_hairline))
                .border_color(pill_border)
                .when_some(pill_bg, Styled::bg)
                .when_some(hover, |pill, hover| {
                    pill.hover(move |style| style.bg(hover))
                })
                .text_color(ink)
                .child(mark)
                .child(self.button_label(div()).child(label)),
        )
    }

    /// A heading that takes the keyboard from code only, as `focus`, a handle its owner keeps
    /// that is no Tab stop: where nothing else on its section can hold the keyboard.
    pub fn focusable_heading(
        &self,
        id: impl Into<ElementId>,
        level: usize,
        title: SharedString,
        focus: &FocusHandle,
    ) -> AnyElement {
        self.heading_with(id, level, title, Some(focus))
    }

    /// A heading element with its accessible level and text run, returned as a `Stateful<Div>`
    /// so callers (such as a hero banner lead) can override its text size.
    pub fn heading_element(
        &self,
        id: impl Into<ElementId>,
        level: usize,
        title: SharedString,
        focus: Option<&FocusHandle>,
    ) -> gpui::Stateful<gpui::Div> {
        let words = title.clone();
        let text_size = match level {
            1 => self.types.page_title.size,
            2 => self.types.section.size,
            _ => self.types.row_title.size,
        };
        div()
            .id(id)
            .role(Role::Heading)
            // One-based: the vendored AT-SPI patch exports the level unchanged
            // (`vendor/PATCHES.md`).
            .aria_level(level)
            .aria_label(title.clone())
            .a11y_synthetic_children(move |builder| push_text_run(builder, &words))
            .when_some(focus, |heading, focus| heading.track_focus(focus))
            .text_size(rem(text_size))
            .font_weight(FontWeight(600.))
            .child(title)
    }

    fn heading_with(
        &self,
        id: impl Into<ElementId>,
        level: usize,
        title: SharedString,
        focus: Option<&FocusHandle>,
    ) -> AnyElement {
        self.heading_element(id, level, title, focus)
            .into_any_element()
    }

    /// Words that are read as they are, named from their value.
    pub fn sentence(
        &self,
        id: impl Into<ElementId>,
        words: SharedString,
        role: TypeRole,
        ink: Hsla,
    ) -> gpui::Stateful<gpui::Div> {
        self.typed(
            div()
                .id(id)
                .role(Role::Label)
                // A `Role::Label` is named from its value, not its label.
                .aria_value(words.clone())
                .text_color(ink),
            role,
        )
        .child(words)
    }

    /// Words drawn as [`Self::sentence`] draws them, read as `voice` says: a held line is drawn
    /// the same, with no value and not live yet.
    pub fn voiced_sentence(
        &self,
        id: impl Into<ElementId>,
        words: SharedString,
        role: TypeRole,
        ink: Hsla,
        voice: Voice,
    ) -> gpui::Stateful<gpui::Div> {
        match voice {
            Voice::Plain => self.sentence(id, words, role, ink),
            Voice::Told => self
                .sentence(id, words, role, ink)
                .a11y_synthetic_children(mark_told),
            Voice::Ambient => self
                .sentence(id, words, role, ink)
                .a11y_synthetic_children(mark_ambient),
            Voice::Held => self
                .typed(div().id(id).role(Role::Label).text_color(ink), role)
                .child(words),
        }
    }

    /// A status line on the page: its square mark and its words, both in the status's colours,
    /// read as `voice` says.
    pub fn status_line(
        &self,
        id: impl Into<ElementId>,
        mark: Mark,
        words: SharedString,
        voice: Voice,
    ) -> AnyElement {
        let status = self.resolved.status(status_of(mark));
        let ink = colour(status.words);
        let words = self.voiced_sentence(id, words, self.types.body, ink, voice);
        div()
            .flex()
            .items_center()
            .gap(size(self.metrics.space_s))
            .child(self.mark(colour(status.mark)))
            .child(words.flex_1().min_w_0())
            .into_any_element()
    }

    /// A plain outline button. One with no action is disabled: dimmed, out of the Tab order,
    /// and said to be unavailable. An enabled one also takes the accessibility Click request
    /// itself: GPUI's fallback clicks at the centre of the node's bounds, which misses a button
    /// scrolled out of view.
    pub fn button(
        &self,
        id: impl Into<ElementId>,
        label: SharedString,
        spoken: SharedString,
        look: ButtonLook,
        on_press: Option<Press>,
    ) -> AnyElement {
        self.button_with(id, label, spoken, look, None, on_press)
    }

    /// A plain outline button whose keyboard focus is `focus`, a handle (a Tab stop) its owner
    /// keeps so it can put the keyboard back on it. Disabled, it tracks no focus unless it
    /// already holds it ([`Kit::button_with`]).
    pub fn tracked_button(
        &self,
        id: impl Into<ElementId>,
        label: SharedString,
        look: ButtonLook,
        focus: &FocusHandle,
        on_press: Option<Press>,
    ) -> AnyElement {
        self.button_with(id, label.clone(), label, look, Some(focus), on_press)
    }

    /// A plain outline button with a name of its own to say (`spoken`), and the keyboard focus
    /// handle its owner keeps where it has one. Disabled (no `on_press`), it is out of the Tab
    /// order and takes no press, but keeps a focus it already holds, as a disabled control of
    /// the hub's blocks does, so the keyboard stays where it was while the button waits; it is
    /// marked disabled for a screen reader.
    pub fn button_with(
        &self,
        id: impl Into<ElementId>,
        label: SharedString,
        spoken: SharedString,
        look: ButtonLook,
        focus: Option<&FocusHandle>,
        on_press: Option<Press>,
    ) -> AnyElement {
        let is_enabled = on_press.is_some();
        let base = div().id(id).role(Role::Button).aria_label(spoken);
        let base = match on_press {
            Some(on_press) => pressable(base, focus, on_press),
            None => match focus {
                Some(focus) if self.holds(focus) => base.track_focus(focus),
                _ => base,
            }
            .a11y_synthetic_children(mark_disabled),
        };
        let look = if is_enabled {
            look
        } else {
            self.disabled_button_look(look.ring)
        };
        self.button_element(base, label, look)
    }

    /// A plain outline button that is busy: its action is under way (a row's Connect while the
    /// row connects). It keeps its place, its Tab stop and the keyboard, is said to be busy
    /// where [`Self::button`] says unavailable, and does nothing when pressed, by mouse,
    /// keyboard or the accessibility Click request. It is drawn in its enabled `look`, ink,
    /// border and the focus ring where it holds the keyboard: disabled ink is only for a
    /// control that is disabled, and this one holds the keyboard (Design, PR #729). Its owner's
    /// `focus` handle, where it keeps one, stays its Tab stop.
    pub fn busy_button(
        &self,
        id: impl Into<ElementId>,
        label: SharedString,
        spoken: SharedString,
        look: ButtonLook,
        focus: Option<&FocusHandle>,
    ) -> AnyElement {
        let base = div().id(id).role(Role::Button).aria_label(spoken);
        let inert: Press = Rc::new(|_, _| {});
        let base = pressable(base, focus, inert).a11y_synthetic_children(mark_busy);
        self.button_element(
            base,
            label,
            ButtonLook {
                hover: None,
                ..look
            },
        )
    }

    /// Draws a button's focus ring and visual face around `label` on `base`.
    pub fn button_element<E: InteractiveElement + Styled + ParentElement + IntoElement>(
        &self,
        base: E,
        label: SharedString,
        look: ButtonLook,
    ) -> AnyElement {
        self.ringed(base, look.ring)
            .flex_none()
            .child(
                self.button_label(
                    div()
                        .h(rem(self.metrics.control_height))
                        .px(size(self.metrics.space_m))
                        .rounded(size(self.metrics.control_radius))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border(size(self.metrics.rule_hairline))
                        .border_color(look.border)
                        .when_some(look.fill, Styled::bg)
                        .when_some(look.hover, |face, hover| {
                            face.hover(move |style| style.bg(hover))
                        })
                        .text_color(look.ink),
                )
                .child(label),
            )
            .into_any_element()
    }

    /// A shared text input wrapper with reserved focus ring, border, and surface fill matching
    /// `ground_token` (`"bg/base"` on a page, `"bg/raised"` inside a modal sheet).
    pub fn text_input(
        &self,
        input: &Entity<InputState>,
        is_focused: bool,
        ground_token: &str,
        trailing: Option<AnyElement>,
    ) -> AnyElement {
        let ground = self.colour(ground_token);
        let fill = if ground_token == "bg/raised" {
            self.colour("bg/base")
        } else {
            self.colour("bg/raised")
        };
        let ring = colour(self.resolved.focus_ring_on(ground_token));
        div()
            .w_full()
            .rounded(size(RADIUS_RING))
            .border(size(self.metrics.rule_heavy))
            .border_color(if is_focused { ring } else { ground })
            .child(
                self.typed(
                    div()
                        .h(rem(self.metrics.control_height))
                        .px(size(self.metrics.space_m))
                        .rounded(size(self.metrics.control_radius))
                        .flex()
                        .items_center()
                        .gap(size(self.metrics.space_xs))
                        .border(size(self.metrics.rule_hairline))
                        .border_color(self.colour("border/strong"))
                        .bg(fill),
                    self.types.body,
                )
                .child(div().flex_1().min_w_0().child(Input::new(input)))
                .children(trailing),
            )
            .into_any_element()
    }

    /// An indeterminate sliding progress bar shared by connecting rows and the pairing sheet.
    pub fn progress_bar(
        &self,
        id: impl Into<ElementId>,
        anim_id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        width_pt: u16,
    ) -> AnyElement {
        let bar = div()
            .absolute()
            .top_0()
            .bottom_0()
            .w(relative(PROGRESS_FILL))
            .rounded_full()
            .bg(self.colour("fg/primary"))
            .with_animation(
                anim_id,
                Animation::new(PROGRESS_SLIDE)
                    .repeat()
                    .with_easing(gpui::bounce(ease_in_out)),
                |bar, delta| bar.left(relative(delta * (1. - PROGRESS_FILL))),
            );
        div()
            .id(id)
            .role(Role::ProgressIndicator)
            .aria_label(label.into())
            .relative()
            .overflow_hidden()
            .w(rem(width_pt))
            .h(size(self.metrics.space_xs))
            .flex_none()
            .rounded_full()
            .bg(self.colour("bg/sunken"))
            .border(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/strong"))
            .child(bar)
            .into_any_element()
    }

    /// A 1x1 visually hidden live region for screen reader announcements.
    pub fn sr_live_region(
        &self,
        id: impl Into<ElementId>,
        words: SharedString,
        voice: Voice,
    ) -> AnyElement {
        let region = div()
            .id(id)
            .role(Role::Label)
            .absolute()
            .bottom_0()
            .left_0()
            .w(px(1.))
            .h(px(1.))
            .overflow_hidden()
            .text_color(transparent_black())
            .child(words.clone());
        match voice {
            Voice::Told => region
                .aria_value(words)
                .a11y_synthetic_children(mark_told)
                .into_any_element(),
            Voice::Ambient => region
                .aria_value(words)
                .a11y_synthetic_children(mark_ambient)
                .into_any_element(),
            Voice::Plain => region.aria_value(words).into_any_element(),
            Voice::Held => region.into_any_element(),
        }
    }

    /// Horizontal pane margin for a full pane, toast line, or update card.
    pub fn pane_padding_x(&self, is_narrow: bool) -> Pixels {
        size(if is_narrow {
            self.metrics.space_l
        } else {
            self.metrics.page_margin
        })
    }

    /// The pane a page fills beside the sidebar (or under its strip, `is_narrow`): its margins
    /// and the gap between the page's parts.
    pub fn pane(&self, is_narrow: bool) -> gpui::Div {
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            // In the narrow layout the root is a column under the sidebar's strip, and a flex
            // item's automatic minimum height would be this full height: the column would
            // reach past the window by the strip's height, and so would the list's viewport.
            .min_h_0()
            .px(self.pane_padding_x(is_narrow))
            .pt(size(if is_narrow {
                self.metrics.space_l
            } else {
                PANE_TOP
            }))
            .gap(size(PANE_GAP))
    }

    fn surface_button_look(&self, ground: &str, fill: &str) -> ButtonLook {
        let is_hc = self.is_high_contrast();
        ButtonLook {
            ring: colour(self.resolved.focus_ring_on(ground)),
            fill: (!is_hc).then(|| self.colour(fill)),
            hover: Some(self.colour("bg/hover")),
            ink: self.colour("fg/primary"),
            border: self.colour(if is_hc { "fg/primary" } else { "border/strong" }),
        }
    }

    /// A button on the page's base.
    pub fn page_button_look(&self) -> ButtonLook {
        self.surface_button_look("bg/base", "bg/raised")
    }

    /// A button on a raised panel (a modal sheet or elevated status card).
    pub fn sheet_button_look(&self) -> ButtonLook {
        self.surface_button_look("bg/raised", "bg/base")
    }

    /// A disabled button carrying `ring` for focus when it keeps a focus handle.
    pub fn disabled_button_look(&self, ring: Hsla) -> ButtonLook {
        let disabled = self.resolved.disabled();
        ButtonLook {
            ring,
            fill: None,
            hover: None,
            ink: colour(disabled.ink),
            border: colour(disabled.border),
        }
    }

    /// An accent-filled button on any ground carrying `ring`.
    pub fn accent_button_look(&self, ring: Hsla) -> ButtonLook {
        let frame = self.resolved.frame(Framed::AccentButton);
        let fill = colour(frame.fill);
        ButtonLook {
            ring,
            fill: Some(fill),
            hover: Some(hover_fill(fill)),
            ink: colour(frame.ink),
            border: colour(frame.border),
        }
    }

    /// A primary accent button on `ground_token` (`"bg/base"` or `"bg/raised"`).
    pub fn primary_button_look(&self, ground_token: &str) -> ButtonLook {
        self.accent_button_look(colour(self.resolved.focus_ring_on(ground_token)))
    }

    /// An outlined button inside a framed block (such as an inverted high-contrast card).
    pub fn framed_button_look(&self, block: Framed) -> ButtonLook {
        let frame = self.resolved.frame(block);
        let ink = colour(frame.ink);
        ButtonLook {
            ring: colour(self.resolved.focus_ring_in(block)),
            fill: None,
            hover: Some(hover_fill(colour(frame.fill))),
            ink,
            border: ink,
        }
    }
}
