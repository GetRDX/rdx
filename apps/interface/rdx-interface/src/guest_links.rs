//! The Guest Links page of the home window: while no link is up, the section that creates one
//! (its duration and two switches, and "Create Link…", asked twice); while one is up, coming up
//! or being turned off, the page's one inverted block, with the address, Copy Link and "Turn
//! Off Link…", asked twice; and under either, the account's links, each live one with
//! "Revoke…", asked twice.
//!
//! What the page shows is [`model::Shown`], from the hub's [`GuestView`]; the drawing is in
//! `paint`. The page sends the hub only what a press of one of its buttons names (the model
//! never names `Act::CreateLink`, `Act::Revoke` or `Act::TurnOffLink`), and nothing as it is
//! shown, drawn, hovered or focused. Which page is on screen is the router's
//! ([`crate::home::Home::show_page`]), and the hub takes an arm away as any other page is shown.
//!
//! The link's address is its bearer secret: it is drawn as text, its accessible name is
//! `GUEST_LINK_ADDRESS` and never the address, and nothing here logs or keeps it.
//!
//! A standing arm's Cancel and second press are drawn in a footer pinned under the page's
//! scrolling column, apart from its armed block's words, so at a large text size the
//! decision's way out and on never scroll out of view (issue #658).
//!
//! A control that takes focus is scrolled into view, by the places the page's controls had
//! when last prepainted; for the arm's Cancel and second press, always in view in the footer,
//! the armed block is scrolled into view in their place. So is the create section's outcome
//! line when a drawing shows it new or in other words, together with the control that holds
//! the keyboard where both fit (the control alone where they do not, so the keyboard's place
//! is never the one left out): a failed create takes the armed block away and leaves the page
//! scrolled past the line that says why. The live regions (the page's and the list's failures, the inverted
//! block's state, the armed block's announcement, how the last link ended, and what a press
//! told, or, ambient, that an arm ran out) are given to a screen reader once the keyboard has
//! settled after its last move ([`crate::live`]).

pub mod model;
mod paint;

use crate::appearance::Appearance;
use crate::frame;
use crate::hub::HubRunner;
use crate::kit::Voice;
use crate::layout;
use crate::live::{self, HeldWords, Keyboard, Moment, Speak};
use crate::reveal::{Span, shift_to_show, shift_to_show_both};
use gpui::{
    Bounds, Context, Entity, EventEmitter, FocusHandle, IntoElement, Pixels, Render, ScrollHandle,
    Subscription, Window, point, px,
};
use model::{Cause, Control, Heading, Shown, Target, ToldLine, focus_after};
use rdx_app_chrome::hub::{Act, GuestView, LinkView, Mark, Page, Toast};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use zeroize::Zeroizing;

/// How each live region of this drawing reaches a screen reader.
struct Voices {
    status: Voice,
    told: Voice,
    now: Voice,
    ended: Voice,
    list: Voice,
    /// The armed block's announcement, and whether it reaches the reader yet.
    announcement: Option<(String, bool)>,
}

/// What a drawing of the page needs beside the model: the address, while a link is live.
struct Drawing {
    shown: Shown,
    /// SECRET: the link's address, drawn and never named.
    address: Option<Zeroizing<String>>,
    voices: Voices,
}

pub enum GuestLinksEvent {
    PasteLink,
}

impl EventEmitter<GuestLinksEvent> for GuestLinksPage {}

pub struct GuestLinksPage {
    hub: Entity<HubRunner>,
    /// Paste Link button inside the Join a Guest Link card.
    paste_focus: FocusHandle,
    is_pasting: bool,
    /// Each control's focus handle (a tab stop), made as it is first drawn and kept for the
    /// page's life so a state change never takes the keyboard's place away.
    focus: HashMap<Control, FocusHandle>,
    /// The headings' handles, which take the keyboard from code only.
    headings: HashMap<Heading, FocusHandle>,
    /// Each listed link's row handle, a tab stop, made as the link is first drawn.
    rows: HashMap<String, FocusHandle>,
    /// Where each focusable thing was last prepainted.
    bounds: Rc<RefCell<HashMap<Target, Bounds<Pixels>>>>,
    /// Where the create section's outcome line was last prepainted, if it is drawn.
    ended_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    /// Where the armed block was last prepainted, while one stands.
    armed_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    scroll: ScrollHandle,
    /// What the page drew last: where the keyboard goes is judged against it.
    shown: Shown,
    /// The keyboard moved by code: what holds it is scrolled into view once it has its place.
    should_reveal: bool,
    /// The outcome line is new in a drawing: it is scrolled into view once it has its place.
    should_reveal_ended: bool,
    status_words: HeldWords,
    told_words: HeldWords,
    /// The told-line sentence last drawn live to AccessKit, and whether an identical repeat
    /// needs one silent frame before going live again so AccessKit re-announces it.
    told_last_live: Option<String>,
    told_reannounce: bool,
    now_words: HeldWords,
    ended_words: HeldWords,
    /// The link was being turned off, in this window, when last drawn: how it ended is told
    /// if so, and ambient if it ended by itself ([`model::was_stopping`]).
    was_stopping: bool,
    list_words: HeldWords,
    announcement_words: HeldWords,
    /// The announcement of the arm that stands, made as it began (by the control it replaced),
    /// so that its countdown does not make it new every second.
    announcement: Option<(Control, String)>,
    /// HOST-SUPPLIED: what the hub told of the last press on this page (a revoke's answer, a
    /// copy), or Paste Guest Link or the updater told while it shows, with the mark of what it
    /// says; it goes with the next press.
    told: ToldLine,
    _subscriptions: Vec<Subscription>,
}

impl GuestLinksPage {
    pub fn new(hub: Entity<HubRunner>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let headings = [Heading::Page, Heading::Create, Heading::Links]
            .into_iter()
            .map(|heading| (heading, cx.focus_handle()))
            .collect();
        let subscriptions = vec![
            // Whatever changed the look may move a second press under a pointer that stayed:
            // the arm goes first.
            cx.observe_global_in::<Appearance>(window, |page, window, cx| {
                page.disarm(window, cx);
                cx.notify();
            }),
            cx.observe(&hub, |_, _, cx| cx.notify()),
        ];
        Self {
            hub,
            paste_focus: cx.focus_handle().tab_stop(true),
            is_pasting: false,
            focus: HashMap::new(),
            headings,
            rows: HashMap::new(),
            bounds: Rc::default(),
            ended_bounds: Rc::default(),
            armed_bounds: Rc::default(),
            scroll: ScrollHandle::new(),
            shown: Shown::default(),
            should_reveal: false,
            should_reveal_ended: false,
            status_words: HeldWords::default(),
            told_words: HeldWords::default(),
            told_last_live: None,
            told_reannounce: false,
            now_words: HeldWords::default(),
            ended_words: HeldWords::default(),
            was_stopping: false,
            list_words: HeldWords::default(),
            announcement_words: HeldWords::default(),
            announcement: None,
            told: ToldLine::default(),
            _subscriptions: subscriptions,
        }
    }

    pub fn set_pasting(&mut self, is_pasting: bool, cx: &mut Context<Self>) {
        if self.is_pasting != is_pasting {
            self.is_pasting = is_pasting;
            cx.notify();
        }
    }

    pub(super) fn request_paste_link(&mut self, cx: &mut Context<Self>) {
        if !self.is_pasting {
            cx.emit(GuestLinksEvent::PasteLink);
        }
    }

    /// The hub told `toast` while the page is on screen: what a press on it did, or that an arm
    /// on it ran out. It replaces what was there, and re-announces even identical words.
    pub fn told(&mut self, toast: &Toast, cx: &mut Context<Self>) {
        self.told_reannounce = self.told_last_live.as_deref() == Some(toast.text.as_str());
        self.told.tell_toast(toast);
        self.told_words = HeldWords::default();
        cx.notify();
    }

    /// Paste Guest Link told `text` with the mark of what it says (progress, then its end), while
    /// the page is on screen. It replaces what was there, and re-announces even identical words.
    pub fn told_marked(&mut self, text: &str, mark: Mark, cx: &mut Context<Self>) {
        self.told_reannounce = self.told_last_live.as_deref() == Some(text);
        self.told.tell(text, mark);
        self.told_words = HeldWords::default();
        cx.notify();
    }

    /// Paste Guest Link ended: a line of progress it told here goes, since the page may not be
    /// on screen when the end is told. Any other line stays until the next press.
    pub fn end_progress(&mut self, cx: &mut Context<Self>) {
        if self.told.end_progress() {
            self.told_words = HeldWords::default();
            self.told_reannounce = false;
            cx.notify();
        }
    }

    /// A check for updates ended without a sentence: its "Checking for updates…" (`words`) goes
    /// where the line still says it, and a line told since (a paste's progress) stays.
    pub fn end_progress_if(&mut self, words: &str, cx: &mut Context<Self>) {
        if self.told.end_progress_if(words) {
            self.told_words = HeldWords::default();
            self.told_reannounce = false;
            cx.notify();
        }
    }

    /// An arm that stands is cancelled (the look changed, or the page's tab was pressed while
    /// it shows); nothing is sent where none stands.
    pub fn disarm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view(cx).arm.is_some() {
            self.hub.update(cx, |hub, cx| {
                hub.act(Page::GuestLinks, Act::CancelGuestArm, "", "", window, cx)
            });
        }
    }

    /// Scrolls the page so the control that holds the keyboard shows whole, by the places the
    /// controls had when last prepainted, and, when the outcome line is new, the line with it
    /// if both fit (else the control alone; the line alone where nothing holds the keyboard).
    /// For the arm's Cancel and second press, in the footer, what shows is the armed block:
    /// whole where it fits, else from its question. Nothing moves when everything to show shows.
    pub fn reveal_focused(&mut self, window: &Window, cx: &mut Context<Self>) {
        let ended = if std::mem::take(&mut self.should_reveal_ended) {
            *self.ended_bounds.borrow()
        } else {
            None
        };
        let held = self.focused(window).and_then(|target| match target {
            Target::Control(Control::Cancel | Control::Confirm) => *self.armed_bounds.borrow(),
            target => self.bounds.borrow().get(&target).copied(),
        });
        let viewport = span(self.scroll.bounds());
        let shift = match (ended, held) {
            (Some(ended), Some(held)) => shift_to_show_both(span(ended), span(held), viewport),
            (Some(place), None) | (None, Some(place)) => shift_to_show(span(place), viewport),
            (None, None) => None,
        };
        let Some(shift) = shift else {
            return;
        };
        let offset = self.scroll.offset();
        self.scroll
            .set_offset(point(offset.x, offset.y + px(shift)));
        cx.notify();
    }

    fn view(&self, cx: &Context<Self>) -> GuestView {
        self.hub.read(cx).hub_now().guest_view()
    }

    /// What of the page holds the keyboard, if anything does.
    fn focused(&self, window: &Window) -> Option<Target> {
        if self.paste_focus.is_focused(window) {
            return Some(Target::Paste);
        }
        let control = self
            .focus
            .iter()
            .find_map(|(control, handle)| handle.is_focused(window).then(|| control.clone()));
        let heading = || {
            self.headings
                .iter()
                .find_map(|(heading, handle)| handle.is_focused(window).then_some(*heading))
        };
        let row = || {
            self.rows
                .iter()
                .find_map(|(id, handle)| handle.is_focused(window).then(|| id.clone()))
        };
        control
            .map(Target::Control)
            .or_else(|| heading().map(Target::Heading))
            .or_else(|| row().map(Target::Row))
    }

    /// Makes the focus handles of whatever `shown` draws that has none yet, and sets which
    /// duration Tab reaches: only the one chosen ([`Create::tab_stop`]).
    fn keep_handles(&mut self, shown: &Shown, cx: &mut Context<Self>) {
        for button in shown.every_button() {
            self.focus
                .entry(button.control.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true));
        }
        if let Some(create) = &shown.create {
            let stop = create.tab_stop();
            for (index, choice) in create.durations.iter().enumerate() {
                if let Some(handle) = self.focus.get_mut(&choice.button.control) {
                    *handle = handle.clone().tab_stop(Some(index) == stop);
                }
            }
        }
        for row in &shown.links.rows {
            self.rows
                .entry(row.id.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true));
        }
    }

    fn prune_handles(&mut self, shown: &Shown) {
        let live: HashSet<&str> = shown.links.rows.iter().map(|row| row.id.as_str()).collect();
        self.rows.retain(|id, _| live.contains(id.as_str()));
        self.focus.retain(|control, _| match control {
            Control::Revoke(id) => live.contains(id.as_str()),
            _ => true,
        });
        self.bounds.borrow_mut().retain(|target, _| match target {
            Target::Row(id) | Target::Control(Control::Revoke(id)) => live.contains(id.as_str()),
            _ => true,
        });
    }

    fn handle(&self, target: &Target) -> Option<&FocusHandle> {
        match target {
            Target::Control(control) => self.focus.get(control),
            Target::Heading(heading) => self.headings.get(heading),
            Target::Row(id) => self.rows.get(id),
            Target::Paste => Some(&self.paste_focus),
        }
    }

    fn focus_target(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(handle) = self.handle(target) {
            window.focus(handle, cx);
            self.should_reveal = true;
        }
    }

    /// A press of `control`, whose button names `act`: the hub hears the act, and the keyboard
    /// goes where [`focus_after`] says for that press.
    fn press(&mut self, control: Control, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        self.told.clear();
        self.told_words = HeldWords::default();
        self.told_reannounce = false;
        let at = self.focused(window);
        self.hub.update(cx, |hub, cx| {
            hub.act(Page::GuestLinks, act, "", "", window, cx)
        });
        let now = Shown::of(&self.view(cx));
        self.keep_handles(&now, cx);
        let cause = Cause::Pressed(control);
        if let Some(target) = focus_after(&cause, at.as_ref(), &self.shown, &now) {
            self.focus_target(&target, window, cx);
        }
        self.prune_handles(&now);
        self.shown = now;
        cx.notify();
    }

    /// A duration was chosen, by a click, Enter, Space, a screen reader's Click or an arrow key:
    /// the hub hears the act, and the keyboard is put on the duration (a screen reader's Click
    /// and an arrow key do not move it there by themselves) and shown.
    fn press_duration(
        &mut self,
        control: Control,
        act: Act,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.press(control.clone(), act, window, cx);
        if let Some(handle) = self.focus.get(&control).cloned()
            && !handle.is_focused(window)
        {
            window.focus(&handle, cx);
            self.should_reveal = true;
        }
    }

    /// The page for this drawing. A change the hub made by itself (an arm ran out, a read
    /// landed, the link moved on) moves the keyboard as [`focus_after`] says, in this drawing,
    /// before the control that held it is gone; a new live sentence is said once the keyboard
    /// has settled after its last move, by a press, by this drawing or by the person.
    fn drawing(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Drawing {
        let view = self.view(cx);
        let shown = Shown::of(&view);
        self.keep_handles(&shown, cx);
        if shown.armed().is_none() {
            *self.armed_bounds.borrow_mut() = None;
        }
        let at = self.focused(window);
        if let Some(target) = focus_after(&Cause::Redrawn, at.as_ref(), &self.shown, &shown) {
            self.focus_target(&target, window, cx);
        }
        self.prune_handles(&shown);
        let ended_words = |shown: &Shown| {
            shown
                .create
                .as_ref()
                .and_then(|create| create.ended.as_ref())
                .map(|line| line.words.clone())
        };
        let ended = ended_words(&shown);
        if ended.is_some() && ended != ended_words(&self.shown) {
            self.should_reveal_ended = true;
        }
        if std::mem::take(&mut self.should_reveal) || self.should_reveal_ended {
            cx.on_next_frame(window, |page, window, cx| page.reveal_focused(window, cx));
        }
        self.shown = shown.clone();
        self.was_stopping = model::was_stopping(self.was_stopping, &view.link);
        // After this drawing's own move.
        let moment = Keyboard::moment(window, cx);
        let voices = self.voices(&shown, moment);
        if voices.reannounce_told {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        live::wake(&voices.held, moment, window, cx);
        let address = match view.link {
            LinkView::Live { url, .. } => Some(url),
            _ => None,
        };
        Drawing {
            shown,
            address,
            voices: voices.voices,
        }
    }

    fn voices(&mut self, shown: &Shown, at: Moment) -> HeldVoices {
        let armed_by = shown.armed_by();
        self.announcement = match (self.announcement.take(), shown.armed(), armed_by) {
            (Some((by, words)), Some(_), Some(now_by)) if by == now_by => Some((by, words)),
            (_, Some(armed), Some(now_by)) => Some((now_by, armed.announcement.clone())),
            _ => None,
        };
        let mut held = Speak::Now;
        // A live line is told, the outcome of a press in this window, unless its class says
        // that the world made its words.
        let mut voice = |words: &mut HeldWords, line: Option<&model::Line>, class: Voice| {
            let live = line.filter(|line| line.is_live);
            match words.speak(live.map(|line| line.words.as_str()), at) {
                Speak::Later(left) => {
                    held = Speak::Later(left);
                    Voice::Held
                }
                Speak::Now if live.is_some() => class,
                Speak::Now => Voice::Plain,
            }
        };
        let status = voice(
            &mut self.status_words,
            shown.status.as_ref().map(|said| &said.line),
            Voice::Told,
        );
        let now = voice(
            &mut self.now_words,
            shown.now.as_ref().map(|now| &now.line),
            Voice::Told,
        );
        // How the link ended is told only where the Turn Off Now press ended it (#666).
        let ended_class = if self.was_stopping {
            Voice::Told
        } else {
            Voice::Ambient
        };
        let ended = voice(
            &mut self.ended_words,
            shown
                .create
                .as_ref()
                .and_then(|create| create.ended.as_ref()),
            ended_class,
        );
        let list = voice(
            &mut self.list_words,
            shown.links.said.as_ref().map(|said| &said.line),
            Voice::Told,
        );
        let told_line = self.told.line();
        let mut reannounce_told = false;
        let told = match told_line.as_ref().filter(|line| line.is_live) {
            None => {
                self.told_words.speak(None, at);
                self.told_last_live = None;
                self.told_reannounce = false;
                Voice::Plain
            }
            Some(line) if self.told_reannounce => {
                self.told_reannounce = false;
                self.told_last_live = None;
                reannounce_told = true;
                let _ = self
                    .told_words
                    .speak(Some(line.words.as_str()), Moment::moving(at.now));
                Voice::Held
            }
            Some(line) => match self.told_words.speak(Some(line.words.as_str()), at) {
                Speak::Later(left) => {
                    held = Speak::Later(left);
                    self.told_last_live = None;
                    Voice::Held
                }
                Speak::Now => {
                    self.told_last_live = Some(line.words.clone());
                    self.told.class()
                }
            },
        };
        let words = self.announcement.as_ref().map(|(_, words)| words.as_str());
        let announced = self.announcement_words.speak(words, at);
        let is_announced = announced == Speak::Now;
        if !is_announced {
            held = announced;
        }
        HeldVoices {
            held,
            reannounce_told,
            voices: Voices {
                status,
                told,
                now,
                ended,
                list,
                announcement: self
                    .announcement
                    .as_ref()
                    .map(|(_, words)| (words.clone(), is_announced)),
            },
        }
    }
}

/// The voices of a drawing, and whether one of them waits for the keyboard to settle.
struct HeldVoices {
    held: Speak,
    reannounce_told: bool,
    voices: Voices,
}

/// The vertical stretch `bounds` covers.
fn span(bounds: Bounds<Pixels>) -> Span {
    Span {
        top: f32::from(bounds.top()),
        bottom: f32::from(bounds.bottom()),
    }
}

impl Render for GuestLinksPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let drawing = self.drawing(window, cx);
        let appearance = cx.global::<Appearance>();
        let resolved = appearance.resolved(window);
        let faces = appearance.faces();
        let is_narrow =
            layout::is_narrow(frame::content_width(window), f32::from(window.rem_size()));
        let told = self.told.line();
        paint::Paint::new(
            resolved,
            faces,
            is_narrow,
            window.focused(cx),
            window.last_input_was_keyboard(),
        )
        .page(self, &drawing, told.as_ref(), cx)
    }
}
