//! The home window's side of the code sheet ([`crate::code_sheet`]): the Show Pairing Code at the
//! head of the Computers and This PC pages, which opens it while this computer hosts, the page
//! the runner is told is on
//! screen while it is open, its presses and what the hub told meanwhile, and where the keyboard
//! goes as it opens and closes. Everything here runs on the main thread and returns at once:
//! the code is asked for and put away by the runner, on threads of its own.

use super::Home;
use crate::blocks::{Blocks, OnAct, Surface};
use crate::code_sheet::{CodeSheet, paint, pairing_section};
use crate::kit::{Kit, press};
use crate::live::{self, HeldWords, Keyboard, Speak};
use crate::sheet::Modal;
use gpui::{AnyElement, Context, FocusHandle, Focusable, Window};
use rdx_app_chrome::hub::{Act, Block, Control, Page, Reading};
use std::rc::Rc;

/// The sheet and what it keeps while the window lives.
pub(super) struct CodeCover {
    pub(super) state: CodeSheet,
    modal: Modal,
    blocks: Blocks,
    /// The renderer's hook that tells the sheet of each act pressed in it, kept to make the
    /// next sheet's renderer with.
    on_act: OnAct,
    /// The sheet's title, which takes the keyboard from code only: as the sheet opens, and where
    /// nothing else in it can hold it. It is no Tab stop.
    heading: FocusHandle,
    /// Close, at the sheet's foot: the sheet's cancel, and what Tab lands on where no other stop
    /// of the sheet can be reached.
    close: FocusHandle,
    /// What the sheet's line last gave its live region.
    line_words: HeldWords,
    /// Show Pairing Code, at the head of whichever of Computers and This PC is the page: the
    /// keyboard goes back to it as the sheet closes.
    pub(super) opener: FocusHandle,
}

impl CodeCover {
    pub(super) fn new(cx: &mut Context<Home>) -> Self {
        let on_act: OnAct = Rc::new(cx.listener(|home: &mut Home, act: &Act, _, cx| {
            let section = home.code_section(cx);
            home.code_cover.state.pressed(act, &section);
        }));
        Self {
            state: CodeSheet::default(),
            modal: Modal::new(cx),
            blocks: Blocks::new(cx)
                .with_on_act(on_act.clone())
                .with_sheet_ground(),
            on_act,
            heading: cx.focus_handle(),
            close: cx.focus_handle().tab_stop(true),
            line_words: HeldWords::default(),
            opener: cx.focus_handle().tab_stop(true),
        }
    }
}

impl Home {
    /// Whether the Computers page shows Show Pairing Code, and whether it can be pressed: shown
    /// while the host this window read is hosting, and usable while no change of it runs.
    pub(super) fn show_code_button(&self, cx: &Context<Self>) -> Option<bool> {
        match self.hub.read(cx).hub().host_block() {
            Reading::Got(block) if block.is_live => Some(matches!(
                block.control,
                Control::Button { enabled: true, .. }
            )),
            _ => None,
        }
    }

    /// This PC's pairing section as the hub gives it now, with why its buttons wait where the
    /// status could not be read again.
    fn code_section(&self, cx: &Context<Self>) -> Vec<Block> {
        let runner = self.hub.read(cx);
        let status_failure = match runner.hub().host_block() {
            Reading::Failed {
                sentence,
                stale: Some(_),
            } => Some(sentence),
            _ => None,
        };
        pairing_section(runner.blocks(Page::ThisPc), status_failure.as_deref())
    }

    /// Show Pairing Code: the sheet opens over the window with This PC on screen for the runner,
    /// and the code is asked for at once. Nothing opens over another sheet or the Welcome.
    pub(super) fn open_code_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() {
            return;
        }
        self.code_cover.state.open();
        self.hub.update(cx, |hub, cx| {
            hub.show(Some(Page::ThisPc), cx);
            hub.set_code_sheet_open(true, cx);
        });
        let section = self.code_section(cx);
        self.code_cover.state.pressed(&Act::ShowCode, &section);
        self.hub.update(cx, |hub, cx| {
            hub.act(Page::ThisPc, Act::ShowCode, "", "", window, cx)
        });
        // The sheet's title takes the keyboard and keeps it as the code draws, which its live
        // region announces: the section's first Tab stop is Reset Pairing Attempts, which gives
        // the host back its daily attempts, and a stray Space or Enter would press it, where a
        // heading presses nothing. Nothing moves the keyboard onto it by itself
        // (`blocks::rules::focus_after`).
        window.focus(&self.code_cover.heading, cx);
        cx.notify();
    }

    /// Close or Escape: a code on screen is put away first (the host is told nothing more; the
    /// runner lets its offer go), the page it was opened from is on screen again, and the
    /// keyboard goes back to Show Pairing Code, or where that is no longer shown or usable, to
    /// This PC's title on This PC and to the search field on Computers.
    pub(super) fn close_code_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.code_cover.state.is_open() {
            return;
        }
        self.hub.update(cx, |hub, cx| {
            hub.set_code_sheet_open(false, cx);
            hub.act(Page::ThisPc, Act::HideCode, "", "", window, cx);
        });
        self.show_on_screen(cx);
        self.code_cover.state.close();
        self.code_cover.line_words = HeldWords::default();
        // A new renderer for the next sheet: what this one kept of the code (the QR code, the
        // code told drawn) goes now, not at its next drawing.
        self.code_cover.blocks = Blocks::new(cx)
            .with_on_act(self.code_cover.on_act.clone())
            .with_sheet_ground();
        let to = if self.show_code_button(cx) == Some(true) {
            self.code_cover.opener.clone()
        } else if self.page == Page::ThisPc {
            self.this_pc.title.clone()
        } else {
            self.search.focus_handle(cx)
        };
        window.focus(&to, cx);
        cx.notify();
    }

    /// The sheet's Tab: only among its own controls, wrapping.
    pub(super) fn advance_in_code_sheet(
        &self,
        is_forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cover = &self.code_cover;
        cover.modal.advance(is_forward, &cover.close, window, cx);
    }

    /// What held the keyboard in the sheet went with its block: the renderer puts it on the
    /// block now at that place, else the sheet's title takes it.
    pub(super) fn recover_in_code_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.code_cover.blocks.recover_focus(window, cx) {
            window.focus(&self.code_cover.heading, cx);
        }
    }

    /// The sheet as it draws now, while it is open.
    pub(super) fn code_sheet_element(
        &mut self,
        kit: &Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.code_cover.state.is_open() {
            return None;
        }
        let section = self.code_section(cx);
        let line = self.code_cover.state.line(&section);
        let surface = Surface {
            page: Page::ThisPc,
            title: None,
            blocks: &section,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        let drawn = self.code_cover.blocks.render(surface, kit, window, cx);
        // A control that went with the section's change (Done, as the code expires) hands the
        // keyboard on, else the sheet's title takes it.
        self.code_cover
            .blocks
            .keep_keyboard(&self.code_cover.heading, window, cx);
        // A new line is heard once the keyboard has settled after its last move, this drawing's
        // included (`crate::live`).
        let at = Keyboard::moment(window, cx);
        let speak = self.code_cover.line_words.speak(line.words(), at);
        live::wake(&speak, at, window, cx);
        let is_line_spoken = speak == Speak::Now;
        let on_close = press(cx, |home, window, cx| home.close_code_sheet(window, cx));
        Some(paint::code_sheet(
            kit,
            &self.code_cover.modal,
            &line,
            paint::Sheet {
                is_line_spoken,
                section: drawn,
                heading: self.code_cover.heading.clone(),
                close: self.code_cover.close.clone(),
                on_close,
            },
        ))
    }
}
