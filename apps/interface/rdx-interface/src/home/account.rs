//! The home window's Account page: its title, who is signed in as a status line, and the hub's
//! Account blocks drawn by the shared renderer ([`crate::blocks`]) with the window's one set of
//! fields; on Windows and Linux, Show Welcome at its end (macOS has it in the Help menu). The
//! router shows it ([`Home::show_page`]), which tells the runner, and the runner reads the
//! status and the plan as it opens. Everything here runs on the main thread and returns at
//! once; Sign Out All Others is asked by the runner in its own prompt.

use super::Home;
use crate::blocks::{Blocks, Focused, Surface};
use crate::kit::{Kit, Voice, size};
use crate::pages::account_aside;
use gpui::{
    AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};
#[cfg(not(target_os = "macos"))]
use gpui::{Bounds, Pixels};
use rdx_app_chrome::hub::{Field, Page};
use rdx_words::app_shell;
#[cfg(not(target_os = "macos"))]
use std::cell::RefCell;
#[cfg(not(target_os = "macos"))]
use std::rc::Rc;

/// The Account page and what it keeps while the window lives.
pub(super) struct AccountPage {
    blocks: Blocks,
    scroll: ScrollHandle,
    /// Show Welcome, at the page's end where the Help menu does not hold it, and where it was
    /// last prepainted.
    #[cfg(not(target_os = "macos"))]
    show_welcome: FocusHandle,
    #[cfg(not(target_os = "macos"))]
    show_welcome_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
}

impl AccountPage {
    pub(super) fn new(cx: &mut Context<Home>) -> Self {
        Self {
            blocks: Blocks::new(cx),
            scroll: ScrollHandle::new(),
            #[cfg(not(target_os = "macos"))]
            show_welcome: cx.focus_handle().tab_stop(true),
            #[cfg(not(target_os = "macos"))]
            show_welcome_bounds: Rc::default(),
        }
    }

    /// The page's title, which takes the keyboard from code only: the renderer's own heading.
    fn heading(&self) -> &FocusHandle {
        self.blocks.heading()
    }

    /// Where the control that holds the keyboard was last prepainted.
    fn focused_places(&self, window: &Window) -> Option<Focused> {
        #[cfg(not(target_os = "macos"))]
        if self.show_welcome.is_focused(window) {
            return (*self.show_welcome_bounds.borrow()).map(Focused::in_block);
        }
        self.blocks.focused_places(window)
    }
}

impl Home {
    /// The Account page as it draws now. A control that went with the blocks' change hands the
    /// keyboard on, else the page's title takes it.
    pub(super) fn account_element(
        &mut self,
        kit: &Kit,
        is_narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (blocks, signed_in) = {
            let runner = self.hub.read(cx);
            (runner.blocks(Page::Account), runner.hub_now().signed_in())
        };
        let surface = Surface {
            page: Page::Account,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        let drawn = self.account.blocks.render(surface, kit, window, cx);
        let heading = self.account.heading().clone();
        self.account.blocks.keep_keyboard(&heading, window, cx);
        let status = account_aside(&signed_in).map(|aside| {
            kit.status_line(
                "account-status",
                aside.mark,
                aside.words.into(),
                Voice::Plain,
            )
        });
        kit.pane(is_narrow)
            .child(kit.focusable_heading("account-title", 1, app_shell::ACCOUNT.into(), &heading))
            .children(status)
            .child(
                div()
                    .id("account-scroll")
                    .track_scroll(&self.account.scroll)
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .pb(size(kit.metrics.space_l))
                    .child(drawn)
                    .children(self.show_welcome_button(kit, cx)),
            )
            .into_any_element()
    }

    /// Show Welcome, a quiet button at the page's end: on Windows and Linux only, since macOS
    /// has it in the Help menu.
    #[cfg(not(target_os = "macos"))]
    fn show_welcome_button(&self, kit: &Kit, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bounds = self.account.show_welcome_bounds.clone();
        let on_press = crate::kit::press(cx, |home: &mut Home, window, cx| {
            home.open_welcome(window, cx)
        });
        Some(
            div()
                .on_children_prepainted(move |placed, _, _| {
                    *bounds.borrow_mut() = placed.first().copied();
                })
                .flex()
                .mt(size(kit.metrics.section_gap))
                .child(kit.tracked_button(
                    "show-welcome",
                    app_shell::SHOW_WELCOME.into(),
                    kit.page_button_look(),
                    &self.account.show_welcome,
                    Some(on_press),
                ))
                .into_any_element(),
        )
    }

    #[cfg(target_os = "macos")]
    fn show_welcome_button(&self, _kit: &Kit, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }

    /// What held the keyboard on the page went with its block: the renderer puts it on the
    /// block now at that place, or on the page's title. False: it was not the renderer's.
    pub(super) fn recover_in_account(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let held = self.account.blocks.held_focus();
        if self.account.blocks.recover_focus(window, cx) {
            return true;
        }
        if held {
            window.focus(self.account.heading(), cx);
            return true;
        }
        false
    }

    /// Enter in one of the hub's fields on the Account page: its accent button is pressed (Send
    /// Code, Sign In), with the fields read now.
    pub(super) fn enter_in_account(
        &mut self,
        field: Field,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let blocks = self.hub.read(cx).blocks(Page::Account);
        let surface = Surface {
            page: Page::Account,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        self.account.blocks.enter(field, surface, window, cx);
    }

    /// Scrolls the page so the control that holds the keyboard shows whole, by the places its
    /// blocks had when last prepainted.
    pub(super) fn reveal_in_account(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(place) = self.account.focused_places(window) else {
            return;
        };
        let Some(shift) = place.shift_in(self.account.scroll.bounds()) else {
            return;
        };
        let offset = self.account.scroll.offset();
        self.account
            .scroll
            .set_offset(point(offset.x, offset.y + px(shift)));
        cx.notify();
    }
}
