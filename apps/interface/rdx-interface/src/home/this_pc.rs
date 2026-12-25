//! The home window's This PC page (This Mac on a Mac): its title with Show Pairing Code beside
//! it while this computer hosts, the line of what the hub told of a press on it (or, ambient,
//! that an arm on it ran out), and This PC's
//! blocks drawn by the shared renderer ([`crate::blocks`]) with the window's one set of fields,
//! the lead as the page's one inverted now block. The pairing section is left to the code sheet
//! ([`crate::code_sheet`]), which Show Pairing Code opens. The router shows the page
//! ([`Home::show_page`]), which tells the runner, and the runner reads the status and the
//! pairings as it opens. Everything here runs on the main thread and returns at once.
//!
//! The hub asks twice before the page's destructive acts (`Hub::with_host_arming`): the
//! renderer draws their armed block and keeps the keyboard by its rules; this page also takes an
//! arm away as its tab is pressed again and as a password field is edited while Set Password
//! is armed, and the window as the look changes. While an arm stands, its Cancel and second
//! press are pinned in a footer under the page's scrolling column, so at a large text size the
//! decision's way out and on never scroll out of view with the armed words (issue #658).

use super::Home;
use crate::blocks::{self, Blocks, OnAct, Surface};
use crate::code_sheet::without_pairing_section;
use crate::kit::{Kit, PLATFORM, press, size};
use crate::live::{self, Keyboard};
use crate::pages::now_mark;
use crate::told::PageLine;
use gpui::{
    AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};
use rdx_app_chrome::hub::{Act, Block, Field, Page, Toast};
use rdx_words::app_shell;
use std::rc::Rc;

/// The This PC page and what it keeps while the window lives.
pub(super) struct ThisPcPage {
    blocks: Blocks,
    scroll: ScrollHandle,
    /// The page's title, which takes the keyboard from code only: the page's last resort, and
    /// where the code sheet closes to while Show Pairing Code is not shown.
    pub(super) title: FocusHandle,
    /// What the hub told while the page showed: of the last press on it, or that an arm on it
    /// ran out. It goes with the next press and as the page is shown again.
    told: PageLine,
}

impl ThisPcPage {
    pub(super) fn new(cx: &mut Context<Home>) -> Self {
        let on_act: OnAct = Rc::new(cx.listener(|home: &mut Home, _: &Act, _, _| {
            home.this_pc.told.clear();
        }));
        Self {
            blocks: Blocks::new(cx).with_on_act(on_act),
            scroll: ScrollHandle::new(),
            title: cx.focus_handle(),
            told: PageLine::default(),
        }
    }

    /// The hub told `toast` while the page is on screen.
    pub(super) fn told(&mut self, toast: &Toast) {
        self.told.tell(toast);
    }

    /// The page was shown anew: what was told on its last showing goes.
    pub(super) fn shown(&mut self) {
        self.told.clear();
    }
}

impl Home {
    /// This PC's blocks as its page draws them now: omits the pairing section only while Show
    /// Pairing Code is shown at the top of the page, so Reset Pairing Attempts remains reachable
    /// when hosting is stopped.
    fn this_pc_blocks(&self, cx: &Context<Self>) -> Vec<Block> {
        let blocks = self.hub.read(cx).blocks(Page::ThisPc);
        if self.show_code_button(cx).is_some() {
            without_pairing_section(blocks)
        } else {
            blocks
        }
    }

    /// The This PC page as it draws now. A control that went with the blocks' change hands the
    /// keyboard on, else the now block's lead heading takes it where a Hero is drawn, else the
    /// page's title; the page then scrolls to the control that took it, or, for the arm's
    /// Cancel in the footer pinned under the column, to the armed words. It is drawn under a
    /// sheet or the Welcome too, as the window's hidden content, and moves the keyboard only
    /// while nothing covers the window.
    pub(super) fn this_pc_element(
        &mut self,
        kit: &Kit,
        is_narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let blocks = self.this_pc_blocks(cx);
        let now = now_mark(self.hub.read(cx).hub_now().host_block());
        let surface = Surface {
            page: Page::ThisPc,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now,
        };
        let drawn = self.this_pc.blocks.render(surface, kit, window, cx);
        let title = self.this_pc.title.clone();
        // A sheet or the Welcome holds the keyboard while it covers the window.
        let is_moving_keyboard =
            !self.is_covered() && self.this_pc.blocks.keep_keyboard(&title, window, cx);
        if is_moving_keyboard {
            cx.on_next_frame(window, |home, window, cx| {
                if home.page == Page::ThisPc && !home.is_covered() {
                    home.reveal_in_this_pc(window, cx);
                }
            });
        }
        let told = self.told_line(kit, window, cx);
        kit.pane(is_narrow)
            .child(self.this_pc_head(kit, cx))
            .children(told)
            .child(
                div()
                    .id("this-pc-scroll")
                    .track_scroll(&self.this_pc.scroll)
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .pb(size(kit.metrics.space_l))
                    .child(drawn),
            )
            .into_any_element()
    }

    /// The page's title, and at its end Show Pairing Code while this computer hosts, which
    /// opens the code sheet.
    fn this_pc_head(&self, kit: &Kit, cx: &mut Context<Self>) -> AnyElement {
        let show_code = self.show_code_button(cx).map(|is_enabled| {
            let on_press =
                is_enabled.then(|| press(cx, |home, window, cx| home.open_code_sheet(window, cx)));
            div()
                .ml_auto()
                .child(kit.tracked_button(
                    "this-pc-show-code",
                    app_shell::SHOW_PAIRING_CODE.into(),
                    kit.page_button_look(),
                    &self.code_cover.opener,
                    on_press,
                ))
                .into_any_element()
        });
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(kit.metrics.space_l))
            .child(kit.focusable_heading(
                "this-pc-title",
                1,
                app_shell::this_computer(PLATFORM).into(),
                &self.this_pc.title,
            ))
            .children(show_code)
            .into_any_element()
    }

    /// What the hub told on the page, as a live line with its mark, in the told class for a
    /// press's outcome and the ambient one for an arm that ran out; new words are said once the
    /// keyboard has settled after its last move (`crate::live`).
    fn told_line(
        &mut self,
        kit: &Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let at = Keyboard::moment(window, cx);
        let drawing = self.this_pc.told.draw(at)?;
        if drawing.is_reannouncing {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        live::wake(&drawing.spoken, at, window, cx);
        Some(
            div()
                .mt(size(kit.metrics.space_m))
                .child(kit.status_line(
                    "this-pc-told",
                    drawing.mark,
                    drawing.words.into(),
                    drawing.voice,
                ))
                .into_any_element(),
        )
    }

    /// What held the keyboard on the page went with its block: the renderer puts it on the
    /// block now at that place, else on the now block's lead heading where a Hero is drawn,
    /// else on the page's title. False: it was not the renderer's.
    pub(super) fn recover_in_this_pc(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let held = self.this_pc.blocks.held_focus();
        if self.this_pc.blocks.recover_focus(window, cx) {
            return true;
        }
        if held {
            window.focus(&self.this_pc.title, cx);
            return true;
        }
        false
    }

    /// Enter in one of the hub's fields on the page: the accent button of the first row after
    /// it is pressed (Set Password…'s first press, Done of a rename), with the fields read now.
    pub(super) fn enter_in_this_pc(
        &mut self,
        field: Field,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let blocks = self.this_pc_blocks(cx);
        let surface = Surface {
            page: Page::ThisPc,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        self.this_pc.blocks.enter(field, surface, window, cx);
    }

    /// The Cancel of the arm that stands on the page, sent: the look changed, or This PC's tab
    /// was pressed while it shows. Nothing is sent where none stands.
    pub(super) fn disarm_this_pc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cancel) = blocks::cancel_of(&self.this_pc_blocks(cx)) {
            self.hub.update(cx, |hub, cx| {
                hub.act(Page::ThisPc, cancel, "", "", window, cx)
            });
        }
    }

    /// Scrolls the page so the control that holds the keyboard shows.
    pub(super) fn reveal_in_this_pc(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(place) = self.this_pc.blocks.focused_places(window) else {
            return;
        };
        let Some(shift) = place.shift_in(self.this_pc.scroll.bounds()) else {
            return;
        };
        let offset = self.this_pc.scroll.offset();
        self.this_pc
            .scroll
            .set_offset(point(offset.x, offset.y + px(shift)));
        cx.notify();
    }
}
