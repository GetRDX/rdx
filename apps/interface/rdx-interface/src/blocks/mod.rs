//! The renderer of the hub's blocks (`rdx_app_chrome::hub::Block`) in the Grid look, shared by
//! every surface that draws a hub page: the Welcome, the code sheet, the Account and This PC
//! pages and the Computers page's host block. A
//! surface keeps one [`Blocks`] for its life, the window one [`Fields`], and draws with
//! [`Blocks::render`].
//!
//! Each control keeps its focus handle while it stays itself ([`rules::ControlKey`]: its place
//! and its act, with the state a switch or a menu carries taken out). When the focused control
//! goes away with its block, the owning view's `on_focus_lost` calls
//! [`Blocks::recover_focus`], which puts focus on the block now standing at that place (its
//! first control Tab reaches at or after the lost one's place, else its first), else on the
//! surface's heading. The owner of a sheet or cover also calls [`Blocks::keep_keyboard`] after
//! each drawing, which moves focus by the same rule as soon as a drawing no longer draws the
//! focused control, with the owner's own last resort (a sheet's Close). A disabled control is
//! out of the Tab order and takes no click, but keeps focus it already holds, so turning a
//! switch (disabled while its change runs) does not throw the keyboard to the heading. A menu is a radio group: Tab reaches only its choice, and the
//! arrow keys move to the neighbouring choice and choose it.
//!
//! A press reads the fields it needs at that moment, into `Zeroizing` strings, and hands them
//! to the [`HubRunner`]; nothing is read or kept while drawing. A pairing code is told drawn
//! once, on the frame after the one that painted it. A press the surface answers with fields it
//! did not draw (Change Password, Rename) puts the keyboard in the first of them, and the drawing
//! in which they go gives it back to that press ([`rules::form_refocus`]).
//!
//! An armed block (`Block::Armed`, a hub that asks twice) is drawn as an inverted block of its
//! question, its effect and its countdown over Cancel and the second press. The drawing it
//! appears in puts the keyboard on its Cancel, from any control or field of the surface; the
//! drawing it goes in, while the keyboard is in it, gives the keyboard back to its first press,
//! else to the surface's last resort. The keyboard leaving it while it stands, by Tab, a click
//! or anything else, sends its Cancel once, on the next frame and only if that same arm still
//! stands then with a Cancel as its first control; a press of its own first press where that
//! stays drawn beside it re-arms it instead, and takes the keyboard to its Cancel as a new arm
//! does. Its announcement is said once as it begins, once the keyboard has settled after its
//! move ([`crate::live`]), as a new pairing code is. A surface with a now mark ([`NowMark`])
//! draws its first Hero, with the row
//! of buttons or the armed block right after it, as its one inverted now block.
//!
//! A surface that asks for it ([`Blocks::with_arm_footer`], This PC) draws its arm's Cancel and
//! second press in a footer its owner pins under the scrolling column, while the block keeps its
//! words where it stands; every rule above holds as it does for a Cancel in the block, since the
//! controls keep their places. The scroll that follows one of them shows the armed words.

mod controls;
mod failures;
mod fields;
mod paint;
mod rules;

/// The arrow keys' rule of a radio group, which the Settings page's viewer rows share.
pub(crate) use rules::arrow_choice;

pub use fields::Fields;

use crate::hub::HubRunner;
use crate::kit::Kit;
use crate::live::{self, HeldWords, Keyboard, Moment, Speak};
use crate::reveal::{Span, shift_to_show, shift_to_show_both};
use gpui::{AnyElement, App, Bounds, Entity, FocusHandle, Focusable, Pixels, SharedString, Window};
use rdx_app_chrome::hub::{Act, Block, Field, Page};
use rules::{ArmShown, CodeTelling, ControlKey, Held, Place, Refocus, Stop};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use zeroize::Zeroizing;

/// A QR code's side and its modules, row by row (`rdx_app_chrome::qr::modules`).
type Modules = Rc<(u16, Vec<bool>)>;

/// Each body block's bounds as last prepainted, by its index among the surface's blocks.
type Placed = Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>;

/// Each control's bounds as last prepainted, by its block and its place among that block's
/// controls (a menu's choices share their menu's). Controls drawn outside a button row (a
/// field, a row's switch) have none.
type ControlsPlaced = Rc<RefCell<HashMap<(usize, usize), Bounds<Pixels>>>>;

/// What a surface's owner is told of an act pressed on it, just before the hub hears of it.
pub type OnAct = Rc<dyn Fn(&Act, &mut Window, &mut App)>;

/// The blocks a surface draws now, read again on the frame after the keyboard left its arm
/// to judge whether that arm still stands ([`Blocks::with_blocks_now`]).
pub type BlocksNow = Rc<dyn Fn(&App) -> Vec<Block>>;

/// What a surface draws.
pub struct Surface<'a> {
    pub page: Page,
    /// The surface's own title (the sheet's, the page's), drawn as its level-1 heading, which
    /// takes [`Blocks::heading`]. None: the first Hero leads as level 1 and takes it (the
    /// Welcome); every other Hero is a level-2 line under it.
    pub title: Option<SharedString>,
    pub blocks: &'a [Block],
    pub runner: &'a Entity<HubRunner>,
    pub fields: &'a Fields,
    /// This computer's host, for a surface whose first Hero says what it does now (This PC,
    /// Computers' host block); None: the Hero is drawn as it is.
    pub now: Option<NowMark>,
}

/// What this computer's host does now, over the lead of the now block: its mark and its
/// label, from the host's own last good reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NowMark {
    pub is_live: bool,
    pub label: String,
}

/// The Cancel of the armed block that stands in `blocks`: what a look change or the page's tab
/// pressed again sends. None: no arm stands.
pub fn cancel_of(blocks: &[Block]) -> Option<Act> {
    rules::cancel_of(blocks)
}

/// Where the control that holds the keyboard stands: its block, and itself where known.
#[derive(Clone, Copy, Debug)]
pub struct Focused {
    block: Bounds<Pixels>,
    control: Option<Bounds<Pixels>>,
}

impl Focused {
    /// A control known by its block alone.
    pub fn in_block(block: Bounds<Pixels>) -> Self {
        Self {
            block,
            control: None,
        }
    }

    /// How far to move a scrolling column whose viewport is `viewport` so that the control
    /// shows: the block whole where it fits, else the control alone, which a block taller than
    /// the viewport (an armed block at large text) would otherwise leave below the view.
    pub fn shift_in(&self, viewport: Bounds<Pixels>) -> Option<f32> {
        let span = |bounds: Bounds<Pixels>| Span {
            top: f32::from(bounds.top()),
            bottom: f32::from(bounds.bottom()),
        };
        match self.control {
            Some(control) => shift_to_show_both(span(self.block), span(control), span(viewport)),
            None => shift_to_show(span(self.block), span(viewport)),
        }
    }
}

/// The state one surface keeps between its drawings.
pub struct Blocks {
    /// Each control's focus handle, kept while the control stays itself.
    handles: HashMap<ControlKey, FocusHandle>,
    /// This drawing's stops in screen order, and their handles by place.
    stops: Vec<Stop>,
    placed: HashMap<Place, FocusHandle>,
    heading: FocusHandle,
    is_heading_drawn: bool,
    /// Where the keyboard was among the controls as the last drawing began: what a lost focus
    /// is recovered from. A press focuses its control, so this is also what was pressed last.
    focused: Option<Place>,
    /// What the last drawing did to the keyboard that one of its controls held as it began.
    refocus: Option<Refocus>,
    telling: CodeTelling,
    /// SECRET: the last invitation's QR modules, kept so a redraw does not encode it again.
    qr: Option<(Zeroizing<String>, Modules)>,
    on_act: Option<OnAct>,
    /// What the surface draws now, where that is not its page's blocks as the runner has them.
    blocks_now: Option<BlocksNow>,
    /// Whether the `Buttons` blocks draw at the start of the width, closer together
    /// ([`Self::with_buttons_at_start`]).
    is_buttons_at_start: bool,
    /// Whether this surface sits inside a modal sheet (`bg/raised`) instead of on the page base.
    is_sheet: bool,
    block_bounds: Placed,
    control_bounds: ControlsPlaced,
    /// The armed block the last drawing showed, and whether that drawing left the keyboard in
    /// it: what the keyboard leaving it is judged by.
    arm: Option<ArmShown>,
    is_in_arm: bool,
    /// The arm that stands, by its second press, and its announcement as it began: kept, so the
    /// countdown in its words does not make it new every second.
    announcement: Option<(Act, String)>,
    announcement_words: HeldWords,
    /// What the pairing code's live region last gave the reader (SECRET).
    code_words: HeldWords,
    /// What each failure paragraph last gave the reader, and those the owner said itself.
    failure_words: failures::FailureWords,
    /// The act of the last press on the surface since the last drawing began ([`rules::pressed_act`]):
    /// what tells a first press pressed again beside its arm, which re-arms it, from the keyboard
    /// merely moving onto it.
    pressed: Pressed,
    /// The form a press opened that still stands ([`rules::form_refocus`]), the fields the
    /// last drawing drew, and the field this drawing gives the keyboard to.
    form: Option<rules::Form>,
    fields_drawn: Vec<Field>,
    field_target: Option<FocusHandle>,
}

/// The act of the last press on a surface, set by the press and taken by the next drawing.
pub(super) type Pressed = Rc<Cell<Option<Act>>>;

impl Blocks {
    pub fn new(cx: &mut App) -> Self {
        Self {
            handles: HashMap::new(),
            stops: Vec::new(),
            placed: HashMap::new(),
            heading: cx.focus_handle(),
            is_heading_drawn: false,
            focused: None,
            refocus: None,
            telling: CodeTelling::default(),
            qr: None,
            on_act: None,
            blocks_now: None,
            is_buttons_at_start: false,
            is_sheet: false,
            block_bounds: Rc::default(),
            control_bounds: Rc::default(),
            arm: None,
            is_in_arm: false,
            announcement: None,
            announcement_words: HeldWords::default(),
            code_words: HeldWords::default(),
            failure_words: failures::FailureWords::default(),
            pressed: Rc::default(),
            form: None,
            fields_drawn: Vec::new(),
            field_target: None,
        }
    }

    /// The surface's owner hears of each act pressed on it ([`OnAct`]).
    pub fn with_on_act(mut self, on_act: OnAct) -> Self {
        self.on_act = Some(on_act);
        self
    }

    /// The surface draws `blocks_now` and not its page's blocks as the runner has them (a
    /// Computers row's device sheet draws the hub's blocks for its row): what the frame after
    /// the keyboard left the surface's arm reads to judge whether that arm still stands, so its
    /// Cancel is sent. Without it, the runner's blocks for the surface's page are read.
    pub fn with_blocks_now(mut self, blocks_now: BlocksNow) -> Self {
        self.blocks_now = Some(blocks_now);
        self
    }

    /// The surface's `Buttons` blocks draw at the start of the width, a column's gap apart and
    /// with no space above, as the other actions of a list of actions do (a sheet's), instead
    /// of at the end of a page's width. An armed block stays a whole width.
    pub fn with_buttons_at_start(mut self) -> Self {
        self.is_buttons_at_start = true;
        self
    }

    /// The surface renders inside a raised modal sheet (`bg/raised`), so plain controls and text
    /// fields take the sheet ground instead of the page base.
    pub fn with_sheet_ground(mut self) -> Self {
        self.is_sheet = true;
        self
    }

    /// The owner told the words of the failure paragraphs at these places itself (the Welcome's
    /// step words, as its step changes): each is drawn plain, not as a live region, while its
    /// words stand at its place, so it is not told twice; new words there are told as any
    /// failure's. These replace the ones said before; none clears them.
    pub fn say_failures(&mut self, said: Vec<(usize, String)>) {
        self.failure_words.say(said);
    }

    /// The surface's heading: not in the Tab order, focused when nothing else can take focus.
    pub fn heading(&self) -> &FocusHandle {
        &self.heading
    }

    /// Draws `surface`'s blocks, top to bottom.
    pub fn render(
        &mut self,
        surface: Surface<'_>,
        kit: &Kit,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let footer_at = surface.blocks.len();
        self.render_split(surface, footer_at, kit, window, cx).0
    }

    /// Draws `surface`'s blocks in two parts: `blocks[..footer_at]` as [`Self::render`] draws
    /// them, and `blocks[footer_at..]` as a footer in one row (None where that is empty), for
    /// the owner to keep in view under what scrolls. Focus, Tab stops, [`Self::enter`] and
    /// [`Self::recover_focus`] see one list of blocks, so a place is an index into all of
    /// `surface.blocks` whichever part draws it. On a surface [`Self::with_arm_footer`] with
    /// no footer blocks, the footer is the standing arm's Cancel and second press, in the
    /// kit's arm footer ([`Kit::arm_footer`]), and None while no arm stands.
    pub fn render_split(
        &mut self,
        surface: Surface<'_>,
        footer_at: usize,
        kit: &Kit,
        window: &mut Window,
        cx: &mut App,
    ) -> (AnyElement, Option<AnyElement>) {
        self.focused = self.focused_place(window);
        // Cleared here and not in a prepaint callback: a button row's callback runs before the
        // callback of the `hub-blocks` column around it.
        self.control_bounds.borrow_mut().clear();
        let held_key = self.focused_key(window);
        let arm = rules::arm_shown(surface.blocks);
        let pressed = self.pressed.take();
        let is_still_in = rules::is_still_in(
            held_key.as_ref(),
            self.arm.as_ref(),
            arm.as_ref(),
            pressed.as_ref(),
        );
        let was_in = self.arm.as_ref().filter(|_| self.is_in_arm);
        let is_focused_anywhere = window.focused(cx).is_some();
        if rules::left_arm(was_in, is_still_in, arm.as_ref(), is_focused_anywhere).is_some()
            && let Some(arm) = &arm
        {
            let blocks_now = self.blocks_now.clone();
            cancel_if_standing(surface.page, surface.runner, blocks_now, arm, window);
        }
        let held = held_key
            .map(Held::Control)
            .or_else(|| surface_has_focused_field(&surface, window, cx).then_some(Held::Field));
        self.keep_handles(surface.blocks, cx);
        let arm_refocus = rules::drawing_refocus(
            held.as_ref(),
            self.arm.as_ref(),
            arm.as_ref(),
            &self.stops,
            pressed.as_ref(),
        );
        let fields = rules::fields_of(surface.blocks);
        let (form, form_refocus) = rules::form_refocus(
            self.form.as_ref(),
            held.as_ref(),
            pressed.as_ref(),
            &self.fields_drawn,
            &fields,
            &self.stops,
        );
        self.form = form;
        self.fields_drawn = fields;
        // An arm that appears takes the keyboard before anything; a form's rules come next.
        self.refocus =
            if rules::arm_takes_keyboard(self.arm.as_ref(), arm.as_ref(), pressed.as_ref()) {
                arm_refocus
            } else {
                form_refocus.or(arm_refocus)
            };
        self.field_target = match self.refocus {
            Some(Refocus::Field(field)) => Some(surface.fields.input(field).focus_handle(cx)),
            _ => None,
        };
        self.is_in_arm = rules::ends_in_arm(self.refocus.as_ref(), self.focused, arm.as_ref());
        let at = self.moment(window, cx);
        let announcement = self.announce(surface.blocks, arm.as_ref(), at, window, cx);
        let is_code_spoken = self.speak_code(surface.blocks, at, window, cx);
        let (failure_voices, failures_wake) = self.failure_words.judge(surface.blocks, at);
        live::wake(&failures_wake, at, window, cx);
        self.arm = arm;
        if let Some(code) = self.telling.code_to_tell(surface.blocks) {
            let runner = surface.runner.clone();
            // Told once the frame that paints it is on screen, never before.
            window.on_next_frame(move |_, cx| {
                runner.update(cx, |runner, cx| runner.code_drawn(&code, cx));
            });
        }
        let qr = self.qr_for(surface.blocks);
        self.is_heading_drawn = surface.title.is_some()
            || surface
                .blocks
                .iter()
                .any(|block| matches!(block, Block::Hero { .. }));
        let painter = paint::Painter {
            kit,
            surface: &surface,
            footer_at,
            placed: &self.placed,
            heading: &self.heading,
            qr,
            on_act: self.on_act.as_ref(),
            is_buttons_at_start: self.is_buttons_at_start,
            is_sheet: self.is_sheet,
            pressed: &self.pressed,
            block_bounds: &self.block_bounds,
            control_bounds: &self.control_bounds,
            announcement,
            is_code_spoken,
            failure_voices,
            window,
        };
        (painter.surface(cx), painter.footer(cx))
    }

    /// The moment this drawing's live words are judged at. A drawing that moves the keyboard
    /// does so once it is drawn ([`Self::keep_keyboard`]), after they are judged: that move is
    /// now.
    fn moment(&self, window: &Window, cx: &mut App) -> Moment {
        if matches!(
            self.refocus,
            Some(Refocus::To(_) | Refocus::LastResort | Refocus::Field(_))
        ) {
            Keyboard::moving(cx);
        }
        Keyboard::moment(window, cx)
    }

    /// The announcement of the arm that stands, and whether it reaches the reader in this
    /// drawing: kept from the arm's first drawing, and given to the reader once the keyboard
    /// has settled after its move to the arm's Cancel, when the window is woken.
    fn announce(
        &mut self,
        blocks: &[Block],
        arm: Option<&ArmShown>,
        at: Moment,
        window: &Window,
        cx: &mut App,
    ) -> Option<(String, bool)> {
        self.announcement = match (self.announcement.take(), arm) {
            (Some((second, words)), Some(arm)) if second == arm.second => Some((second, words)),
            (_, Some(arm)) => match &blocks[arm.block] {
                Block::Armed(armed) => Some((arm.second.clone(), armed.announcement.clone())),
                _ => None,
            },
            (_, None) => None,
        };
        let words = self.announcement.as_ref().map(|(_, words)| words.as_str());
        let spoken = self.announcement_words.speak(words, at);
        live::wake(&spoken, at, window, cx);
        self.announcement
            .as_ref()
            .map(|(_, words)| (words.clone(), spoken == Speak::Now))
    }

    /// Whether the pairing code of `blocks` reaches the reader in this drawing: a new code once
    /// the keyboard has settled (the code sheet's title takes it as the sheet opens, and the
    /// code arrives a drawing or two later), when the window is woken.
    fn speak_code(&mut self, blocks: &[Block], at: Moment, window: &Window, cx: &mut App) -> bool {
        let code = blocks.iter().find_map(|block| match block {
            Block::Code { code, .. } if !code.is_empty() => Some(code.as_str()),
            _ => None,
        });
        let spoken = self.code_words.speak(code, at);
        live::wake(&spoken, at, window, cx);
        spoken == Speak::Now
    }

    /// Nothing in the window holds the keyboard any more. If one of this surface's controls
    /// held it as the last drawing began, focus goes where [`rules::focus_after`] says in the
    /// block now at its place, else to the surface's heading, and this answers true. False: focus
    /// was not here (or the surface draws no heading), and the owner recovers it its own way.
    pub fn recover_focus(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let Some(lost) = self.focused.take() else {
            return false;
        };
        let target = rules::focus_after(lost, &self.stops)
            .and_then(|place| self.placed.get(&place))
            .or(self.is_heading_drawn.then_some(&self.heading));
        match target {
            Some(target) => {
                window.focus(target, cx);
                true
            }
            None => false,
        }
    }

    /// Whether one of this surface's controls held the keyboard as the last drawing began: what
    /// [`Self::recover_focus`] recovers from, asked before it.
    pub fn held_focus(&self) -> bool {
        self.focused.is_some()
    }

    /// Enter in `field` on `surface`: what [`rules::enter_presses`] names is pressed as a press
    /// of it would be, with the fields read now, while the keyboard stays in the field. False:
    /// Enter presses nothing there.
    pub fn enter(
        &self,
        field: Field,
        surface: Surface<'_>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some((control, sent)) = rules::enter_presses(surface.blocks, field)
            .and_then(|control| Some((control, rules::dispatch(control, 0)?)))
        else {
            return false;
        };
        let act = rules::pressed_act(control, &sent);
        self.pressed.set(Some(act.clone()));
        if let Some(on_act) = &self.on_act {
            on_act(act, window, cx);
        }
        let inputs = surface.fields.inputs();
        controls::send(surface.page, &sent, surface.runner, &inputs, window, cx);
        true
    }

    /// Called by a surface's owner right after [`Self::render`]: where that drawing let go of
    /// the control that held the keyboard as it began (Done, as the code it put away expires),
    /// or opened a form with a press ([`rules::form_refocus`]: its first field takes it), focus
    /// goes where the rules say, else to the surface's heading where it draws
    /// one, else to `last_resort`. This does not wait for the window's focus-lost event: on the
    /// macOS hardware run, with only that, Done's going at the code's expiry left the keyboard
    /// on nothing. Focus moved here, while the window draws, is painted in this same frame.
    /// True: it moved the keyboard, which the window's record of the last move holds from now
    /// ([`crate::live`]), so a live sentence new now waits until the keyboard has settled.
    pub fn keep_keyboard(
        &self,
        last_resort: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let target = match &self.refocus {
            None | Some(Refocus::Stays) => return false,
            Some(Refocus::To(place)) => self.placed.get(place),
            Some(Refocus::LastResort) => None,
            Some(Refocus::Field(_)) => self.field_target.as_ref(),
        };
        let target = target
            .or(self.is_heading_drawn.then_some(&self.heading))
            .unwrap_or(last_resort);
        window.focus(target, cx);
        Keyboard::observe(window, cx);
        true
    }

    /// Where the body block that holds the focused control was last prepainted, and where the
    /// control itself was where that is known, so its owner can scroll to it; None where no
    /// control of the surface holds the keyboard. For a control of the arm drawn in the
    /// footer, which is always in view, what is shown is the armed block's words in place of
    /// the control ([`rules::follows`]): the block whole where it fits, else the words.
    pub fn focused_places(&self, window: &Window) -> Option<Focused> {
        let place = self.focused_place(window)?;
        let block = self.block_bounds.borrow().get(&place.block).copied()?;
        let control = self
            .control_bounds
            .borrow()
            .get(&(place.block, place.control))
            .copied();
        Some(Focused { block, control })
    }

    /// The control that holds the keyboard as a drawing begins, among the last drawing's.
    fn focused_key(&self, window: &Window) -> Option<ControlKey> {
        self.handles
            .iter()
            .find_map(|(key, handle)| handle.is_focused(window).then(|| key.clone()))
    }

    fn focused_place(&self, window: &Window) -> Option<Place> {
        self.placed
            .iter()
            .find_map(|(place, handle)| handle.is_focused(window).then_some(*place))
    }

    /// Keeps the handle of every control that stays itself, makes one for each new control and
    /// lets go of the rest. Only an enabled control is a Tab stop, and of a menu only its choice.
    fn keep_handles(&mut self, blocks: &[Block], cx: &mut App) {
        self.stops = rules::stops(blocks);
        let mut kept = HashMap::with_capacity(self.stops.len());
        self.placed.clear();
        for stop in &self.stops {
            let handle = self
                .handles
                .remove(&stop.key)
                .unwrap_or_else(|| cx.focus_handle())
                .tab_stop(stop.is_tab_stop);
            self.placed.insert(stop.key.place, handle.clone());
            kept.insert(stop.key.clone(), handle);
        }
        self.handles = kept;
    }

    fn qr_for(&mut self, blocks: &[Block]) -> Option<Modules> {
        let invitation = blocks.iter().find_map(|block| match block {
            Block::Code {
                invitation: Some(invitation),
                ..
            } => Some(invitation),
            _ => None,
        });
        let Some(invitation) = invitation else {
            self.qr = None;
            return None;
        };
        if let Some((known, modules)) = &self.qr
            && known.as_str() == invitation.as_str()
        {
            return Some(modules.clone());
        }
        let modules = Rc::new(rdx_app_chrome::qr::modules(invitation)?);
        self.qr = Some((invitation.clone(), modules.clone()));
        Some(modules)
    }
}

/// Whether one of the hub's fields that `surface` draws holds the keyboard.
fn surface_has_focused_field(surface: &Surface<'_>, window: &Window, cx: &App) -> bool {
    surface.blocks.iter().any(|block| match block {
        Block::Field { field, .. } => surface
            .fields
            .input(*field)
            .focus_handle(cx)
            .is_focused(window),
        _ => false,
    })
}

/// The keyboard left `arm` while it stood: its Cancel is sent on the next frame, if that same
/// arm still stands then in what the surface draws (`blocks_now`, else its page's blocks as the
/// runner has them), so that a Cancel queued as the keyboard left never takes away an arm
/// pressed meanwhile.
fn cancel_if_standing(
    page: Page,
    runner: &Entity<HubRunner>,
    blocks_now: Option<BlocksNow>,
    arm: &ArmShown,
    window: &mut Window,
) {
    let runner = runner.clone();
    let second = arm.second.clone();
    window.on_next_frame(move |window, cx| {
        let blocks = match &blocks_now {
            Some(blocks_now) => blocks_now(cx),
            None => runner.read(cx).surface_blocks(page),
        };
        if let Some(cancel) = rules::standing_cancel(&blocks, &second) {
            runner.update(cx, |runner, cx| {
                runner.act(page, cancel, "", "", window, cx)
            });
        }
    });
}

#[cfg(test)]
mod arm_tests;
#[cfg(test)]
mod sweep_tests;
#[cfg(test)]
mod tests;
