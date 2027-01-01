//! What the home window's menu commands and keys do: Paste Guest Link, Find, the Go pages and
//! Escape on the Settings page. When each is available is [`crate::commands`]; `paint` registers
//! a command's listener only while it is, which is also what enables its menu item.
//!
//! Paste Guest Link reads the clipboard's text once, has the viewer core check it
//! ([`guest_paste::check`]), and tells a refusal with the core's own sentence. An accepted link
//! is told as progress, activation is yielded to the RDX app (macOS brings its window forward
//! only then), and the link is handed to that app on a thread of its own. The app reads the link
//! and asks the person where it goes, so the interface asks nothing. The answer is told when it
//! comes, on whichever line the window shows then (`crate::told::route`), replacing what was
//! there. A paste is not counted into the slot: quitting waits for nothing.

use super::Home;
use crate::guest_paste::{self, Checked};
use crate::told::{self, Route};
use crate::{commands, host_focus};
use gpui::{App, Context, Focusable, Window};
use rdx_app_chrome::hub::{LiveClass, Mark, Page};
use rdx_control::app_bridge::{Answer, Fault};
use rdx_words::interface;
use zeroize::Zeroizing;

impl Home {
    /// Whether Paste Guest Link can start now (its menu item, its key and the Windows button).
    pub(super) fn can_paste_link(&self) -> bool {
        commands::can_paste_link(self.is_covered(), self.is_pasting)
    }

    /// Paste Guest Link: the clipboard's text is checked, and only a guest link is handed on.
    pub(super) fn paste_guest_link(&mut self, cx: &mut Context<Self>) {
        if !self.can_paste_link() {
            return;
        }
        match guest_paste::check(clipboard_text(cx)) {
            Checked::Refused(sentence) => self.tell_line(&sentence, Mark::Failure, cx),
            Checked::Accepted(link) => self.hand_over_link(link, cx),
        }
    }

    /// Tells that the link is being handed over, yields activation to the app, and hands it over
    /// on a thread of its own, whose answer comes back to [`Self::pasted`].
    fn hand_over_link(&mut self, link: Zeroizing<String>, cx: &mut Context<Self>) {
        self.tell_line(interface::GUEST_LINK_OPENING, Mark::Progress, cx);
        // Before the hand-off: the app's window or question comes forward only if the yield
        // came first (and finding the `rdx` takes far longer than this turn).
        host_focus::yield_to(&guest_paste::app_bundle());
        let (told, answered) = async_channel::bounded(1);
        #[cfg(feature = "development")]
        let is_started = guest_paste::start(link, self.faults, told);
        #[cfg(not(feature = "development"))]
        let is_started = guest_paste::start(link, told);
        if !is_started {
            self.tell_line(interface::GUEST_LINK_NOT_HANDED, Mark::Failure, cx);
            return;
        }
        self.is_pasting = true;
        self.guest_links
            .update(cx, |guest_links, cx| guest_links.set_pasting(true, cx));
        cx.spawn(async move |home, cx| {
            let answer = answered.recv().await.unwrap_or(Err(Fault::Failed));
            // The window may be gone by now; nothing is left to tell then.
            let _ = home.update(cx, |home, cx| home.pasted(&answer, cx));
        })
        .detach();
        cx.notify();
    }

    /// The hand-off ended: another paste may start, and its end is told where the window shows
    /// a line now.
    fn pasted(&mut self, answer: &Result<Answer, Fault>, cx: &mut Context<Self>) {
        self.is_pasting = false;
        // A progress line told on Guest Links must not stay there if the person went elsewhere.
        self.guest_links.update(cx, |guest_links, cx| {
            guest_links.set_pasting(false, cx);
            guest_links.end_progress(cx);
        });
        let (words, mark) = guest_paste::answer_line(answer);
        self.tell_line(words, mark, cx);
    }

    /// Tells a line of Paste Guest Link or of the updater on the line of the place on screen:
    /// Guest Links' on that page, else the window's own, which waits held under a sheet. The
    /// code sheet's line is the code's own (its asking face would be dropped by a line told into
    /// it), so under that sheet the window's line is told and shows once the sheet has gone. This
    /// PC's own line holds only what the hub told of a press on that page, so on This PC the
    /// window's line is told.
    pub(super) fn tell_line(&mut self, text: &str, mark: Mark, cx: &mut Context<Self>) {
        // A press asked for it: the told class.
        match told::route(self.screen(), LiveClass::Told) {
            Route::GuestLinks => self.guest_links.update(cx, |guest_links, cx| {
                guest_links.told_marked(text, mark, cx)
            }),
            Route::CodeSheet | Route::DeviceSheet | Route::ThisPc | Route::Window => {
                self.told.tell_marked(text.to_owned(), mark);
                cx.notify();
            }
        }
    }

    /// Find: the Computers page, with the keyboard in its search field, from any page.
    pub(super) fn find_computer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !commands::can_find(self.is_covered()) {
            return;
        }
        self.show_page(Page::Devices, window, cx);
        window.focus(&self.search.focus_handle(cx), cx);
    }

    /// Escape on Settings: first closes an open dropdown or inline confirmation; otherwise returns
    /// to the Computers page.
    pub(super) fn leave_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if commands::leaves_settings(self.page, self.is_covered()) {
            let dismissed = self.settings.update(cx, |settings, cx| {
                settings.cancel_open_interaction(window, cx)
            });
            #[cfg(not(target_os = "macos"))]
            if !dismissed {
                self.show_page(Page::Devices, window, cx);
            }
            #[cfg(target_os = "macos")]
            let _ = dismissed;
        }
    }
}

/// The clipboard's text, or the empty text where it holds none (an image, nothing): the core
/// refuses that as it refuses any other text that is not a guest link.
fn clipboard_text(cx: &App) -> Zeroizing<String> {
    Zeroizing::new(
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default(),
    )
}
