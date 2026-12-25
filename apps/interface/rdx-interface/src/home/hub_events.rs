//! What the home window does with the hub runner's events ([`HubEvent`]).

use super::Home;
use crate::hub::{HubEvent, HubRunner};
use crate::pages;
use crate::told::{self, Route};
use gpui::{Context, Entity, Window};
use rdx_app_chrome::hub::Toast;

impl Home {
    /// One event of the runner. Nothing here logs what an event carries: a toast may quote a
    /// host's words, and fields may hold a secret.
    pub(super) fn on_hub_event(
        &mut self,
        _runner: &Entity<HubRunner>,
        event: &HubEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            HubEvent::ClearFields(_) => self.fields.apply(event, window, cx),
            // A page the hub asks for closes the Welcome, then shows,
            // so its tab takes the keyboard after the cover has gone. A page this window cannot
            // show yet leaves the Welcome open.
            HubEvent::ShowPage(page) => {
                if pages::is_reachable(*page) && self.welcome.close(cx) {
                    self.told.clear();
                }
                self.show_page(*page, window, cx);
            }
            HubEvent::Toast(toast) => self.on_toast(toast, cx),
            HubEvent::Pressed => {
                self.told.clear();
                self.device_sheet.told.clear();
                cx.notify();
            }
            HubEvent::WelcomeSeen => self.close_welcome(window, cx),
        }
    }

    /// What the hub told goes to the line of the place on screen: the code sheet's while it is
    /// open, Guest Links' and This PC's on those pages, the device sheet's for an arm that ran
    /// out while it is open, else the window's own, so a failed press on Account, Settings,
    /// Computers or the Welcome is seen. Each line says it in the toast's mark and live class.
    fn on_toast(&mut self, toast: &Toast, cx: &mut Context<Self>) {
        match told::route(self.screen(), toast.class) {
            Route::CodeSheet => {
                self.code_cover
                    .state
                    .told(toast.text.clone(), !toast.is_failure());
                cx.notify();
            }
            Route::DeviceSheet => {
                self.device_sheet.told.tell(toast);
                cx.notify();
            }
            Route::GuestLinks => self
                .guest_links
                .update(cx, |guest_links, cx| guest_links.told(toast, cx)),
            Route::ThisPc => {
                self.this_pc.told(toast);
                cx.notify();
            }
            Route::Window => {
                self.told.tell_toast(toast);
                cx.notify();
            }
        }
    }

    /// What is on screen, for where a sentence goes ([`told::route`]).
    pub(super) fn screen(&self) -> told::Screen {
        told::Screen {
            page: self.page,
            is_covered: self.is_covered(),
            is_code_sheet_open: self.code_cover.state.is_open(),
            is_device_sheet_open: self.device_sheet.is_open(),
        }
    }
}
