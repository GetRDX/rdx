//! The home window's side of the Welcome ([`crate::welcome`]): when it opens (at launch, from
//! Show Welcome), the page the runner is told is on screen while it is open, where the keyboard
//! goes as its step changes and as it closes, and the cover it is drawn in. Everything here
//! runs on the main thread and returns at once.

use super::Home;
use crate::appearance::Appearance;
use crate::blocks::{self, Blocks, Surface};
use crate::kit::{Kit, Voice, press, size};
use crate::live::{self, Keyboard, Speak};
use crate::sheet::{self, CoverParts, Modal};
use crate::told::Drawing;
use crate::told::paint::{self, Place};
use crate::welcome::{self, AtLaunch, StepDrawn, StepFocus};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, Styled, Window, div, point, px,
};
use rdx_app_chrome::hub::{Field, Page};

/// The Welcome's footer with the told line above the step's buttons, or the line alone where
/// the step has no buttons.
fn with_told(kit: &Kit, told: Option<&Drawing>, footer: Option<AnyElement>) -> Option<AnyElement> {
    let Some(drawing) = told else {
        return footer;
    };
    let line = paint::line(kit, drawing, Place::Cover, None);
    let Some(footer) = footer else {
        return Some(line);
    };
    Some(
        div()
            .flex()
            .flex_col()
            .gap(size(kit.metrics.space_m))
            .child(line)
            .child(footer)
            .into_any_element(),
    )
}

/// The Welcome's column with the step's told region under its blocks, where a change of step
/// tells something.
fn with_step_told(kit: &Kit, body: AnyElement, told: Option<(String, Speak)>) -> AnyElement {
    let region = told.map(|(words, speak)| {
        let voice = match speak {
            Speak::Now => Voice::Told,
            Speak::Later(_) => Voice::Held,
        };
        kit.sr_live_region("welcome-step-told", SharedString::from(words), voice)
    });
    div()
        .relative()
        .child(body)
        .children(region)
        .into_any_element()
}

/// The Welcome and what it keeps while the window lives.
pub(super) struct WelcomeCover {
    pub(super) is_open: bool,
    was_reopened: bool,
    at_launch: AtLaunch,
    step_focus: StepFocus,
    modal: Modal,
    blocks: Blocks,
    /// The cover's scrolling column, scrolled to keep what takes the keyboard in view.
    scroll: ScrollHandle,
}

impl WelcomeCover {
    pub(super) fn new(cx: &mut Context<Home>) -> Self {
        Self {
            is_open: false,
            was_reopened: false,
            at_launch: AtLaunch::default(),
            step_focus: StepFocus::default(),
            modal: Modal::new(cx),
            blocks: Blocks::new(cx),
            scroll: ScrollHandle::new(),
        }
    }

    /// Closes the Welcome, if it is open, and says whether it was: its renderer goes with it,
    /// so the next opening starts afresh. The runner and the keyboard are the caller's to move.
    pub(super) fn close(&mut self, cx: &mut Context<Home>) -> bool {
        if !self.is_open {
            return false;
        }
        self.is_open = false;
        self.was_reopened = false;
        self.blocks = Blocks::new(cx);
        self.scroll = ScrollHandle::new();
        true
    }
}

impl Home {
    /// Show Welcome (the Help menu on macOS, Account elsewhere): the Welcome covers the window,
    /// with the Welcome on screen for the runner. Nothing opens over a sheet that is open.
    pub fn open_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() {
            return;
        }
        self.welcome.is_open = true;
        self.welcome.was_reopened = true;
        self.told.clear();
        self.welcome.step_focus.reset();
        self.hub
            .update(cx, |hub, cx| hub.show(Some(Page::Welcome), cx));
        // Its heading takes the keyboard as its first drawing is painted.
        window.focus(self.welcome.blocks.heading(), cx);
        cx.notify();
    }

    /// The preferences may just have been read: the Welcome opens by itself until it was
    /// finished once.
    pub(super) fn welcome_at_launch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let welcome_shown = cx.global::<Appearance>().welcome_shown();
        let is_covered = self.is_covered();
        if self.welcome.at_launch.decide(welcome_shown, is_covered) {
            self.open_welcome(window, cx);
            self.welcome.was_reopened = false;
        }
    }

    /// The runner says the Welcome was finished (Done, in the same turn): it closes onto the
    /// window's page before the hub draws again, with that page on screen for the runner and
    /// the keyboard where the page keeps it (the search field on Computers, the selected tab
    /// on any other page), never on the cover that went.
    pub(super) fn close_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.welcome.close(cx) {
            return;
        }
        self.told.clear();
        self.show_on_screen(cx);
        window.focus(&self.page_focus(cx), cx);
        cx.notify();
    }

    /// The look changed while the Welcome is open: the Cancel of the arm that stands on its
    /// step (the Host step's Stop Hosting) is sent; nothing is sent where none stands.
    pub(super) fn disarm_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cancel = blocks::cancel_of(&self.hub.read(cx).blocks(Page::Welcome));
        if let Some(cancel) = cancel {
            self.hub.update(cx, |hub, cx| {
                hub.act(Page::Welcome, cancel, "", "", window, cx)
            });
        }
    }

    /// Enter in one of the hub's fields: on the Welcome, or else on the Account or This PC page
    /// where it is on screen and nothing covers it, the accent button of what holds the field
    /// is pressed (Send Code, Sign In; Set Password…, Done), as `blocks::rules::enter_presses`
    /// names it.
    pub(super) fn field_entered(
        &mut self,
        field: Field,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.welcome.is_open {
            match self.page {
                _ if self.is_covered() => {}
                Page::Account => self.enter_in_account(field, window, cx),
                Page::ThisPc => self.enter_in_this_pc(field, window, cx),
                _ => {}
            }
            return;
        }
        let blocks = self.hub.read(cx).blocks(Page::Welcome);
        let surface = Surface {
            page: Page::Welcome,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        self.welcome.blocks.enter(field, surface, window, cx);
    }

    /// The Welcome's Tab: only among its own controls and fields, wrapping, then the column
    /// scrolls so the control that took the keyboard shows whole.
    pub(super) fn advance_in_welcome(
        &mut self,
        is_forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let welcome = &self.welcome;
        welcome
            .modal
            .advance(is_forward, welcome.blocks.heading(), window, cx);
        self.reveal_in_welcome(window, cx);
    }

    /// What held the keyboard in the Welcome went with its block: the renderer puts it on the
    /// block now at that place, else on the step's heading. That block's place is known once
    /// the next frame is laid out, and the column then scrolls it into view.
    pub(super) fn recover_in_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.welcome.blocks.recover_focus(window, cx) {
            window.focus(self.welcome.blocks.heading(), cx);
        }
        cx.on_next_frame(window, |home, window, cx| {
            home.reveal_in_welcome(window, cx)
        });
    }

    /// Scrolls the Welcome's column so the control that holds the keyboard shows whole, by the
    /// places its blocks had when last prepainted. The step's heading and the footer's buttons
    /// are no body block, so they move nothing.
    fn reveal_in_welcome(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.welcome.is_open {
            return;
        }
        let Some(place) = self.welcome.blocks.focused_places(window) else {
            return;
        };
        let scroll = &self.welcome.scroll;
        let Some(shift) = place.shift_in(scroll.bounds()) else {
            return;
        };
        let offset = scroll.offset();
        scroll.set_offset(point(offset.x, offset.y + px(shift)));
        cx.notify();
    }

    /// Where the keyboard goes in a drawing of the Welcome, right after its blocks are drawn, and
    /// whether it moved. As it opens and as its step changes, the column goes to its top and the
    /// step's heading takes the keyboard in this drawing, and nothing else does: no control is
    /// handed it for standing where the pressed one stood, which a screen reader would name
    /// before the heading (issue #687). Within a step, a control that went hands the keyboard on,
    /// else the heading takes it, and the column then scrolls to what took it.
    fn place_keyboard_in_welcome(
        &mut self,
        drawn: StepDrawn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let blocks = &self.welcome.blocks;
        if drawn != StepDrawn::Same {
            self.welcome.scroll.set_offset(point(px(0.), px(0.)));
            window.focus(blocks.heading(), cx);
            return true;
        }
        let is_refocused = blocks.keep_keyboard(blocks.heading(), window, cx);
        if is_refocused {
            cx.on_next_frame(window, |home, window, cx| {
                home.reveal_in_welcome(window, cx)
            });
        }
        is_refocused
    }

    /// The Welcome as it draws now, while it is open: the step's blocks, its Hero the one
    /// level-1 heading, which takes the keyboard each time the step changes, and, after a
    /// change of step, the step's words told under them once the keyboard has settled
    /// ([`welcome::StepFocus::told`]). The step's actions (Back, Next, Continue, Done, Check
    /// Again) are drawn apart in a footer that stays in view while the rest scrolls
    /// ([`welcome::arrange`]).
    pub(super) fn welcome_element(
        &mut self,
        kit: &Kit,
        told: Option<&Drawing>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.welcome.is_open {
            return None;
        }
        let (blocks, step) = {
            let runner = self.hub.read(cx);
            (runner.blocks(Page::Welcome), runner.hub().step())
        };
        let welcome::Arranged { blocks, footer_at } = welcome::arrange(blocks);
        let title = welcome::title(&blocks);
        let drawn = self.welcome.step_focus.moves_to(step, &blocks);
        match drawn {
            // The step's words tell its failure paragraphs before its first heading: their own
            // regions must not tell them again.
            StepDrawn::Changed => self
                .welcome
                .blocks
                .say_failures(welcome::said_failures(&blocks)),
            StepDrawn::Opened => self.welcome.blocks.say_failures(Vec::new()),
            StepDrawn::Same => {}
        }
        if drawn != StepDrawn::Same {
            // The heading takes the keyboard in this drawing, after its blocks are drawn: the
            // move is counted first, so a failure paragraph new in it waits until the keyboard
            // has settled, where it would be lost behind the heading.
            Keyboard::moving(cx);
        }
        let surface = Surface {
            page: Page::Welcome,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        let (body, footer) = self
            .welcome
            .blocks
            .render_split(surface, footer_at, kit, window, cx);
        // The step in the id makes each step's buttons new nodes, so the button that held the
        // keyboard is not renamed to the next step's button at its place, which a screen reader
        // would speak before the heading (#687).
        let footer = footer.map(|footer| {
            div()
                .id(("welcome-actions", step as usize))
                .w_full()
                .child(footer)
                .into_any_element()
        });
        let footer = with_told(kit, told, footer);
        if self.place_keyboard_in_welcome(drawn, window, cx) {
            Keyboard::moving(cx);
        }
        let at = Keyboard::moment(window, cx);
        let step_told = self.welcome.step_focus.told(at);
        if let Some((_, spoken)) = &step_told {
            live::wake(spoken, at, window, cx);
        }
        let is_reopened = self.welcome.was_reopened;
        let on_cancel = is_reopened.then(|| {
            press(cx, |home: &mut Home, window, cx| {
                home.close_welcome(window, cx)
            })
        });
        Some(sheet::cover(
            kit,
            &self.welcome.modal,
            CoverParts {
                id: "welcome",
                title: title.into(),
                body: with_step_told(kit, body, step_told),
                footer,
                first: self.welcome.blocks.heading().clone(),
                // Escape closes a manually reopened Welcome; initial onboarding finishes via Done.
                on_cancel,
                scroll: self.welcome.scroll.clone(),
                on_moved: Some(press(cx, |home: &mut Home, window, cx| {
                    home.reveal_in_welcome(window, cx)
                })),
            },
        ))
    }
}
