//! What the home window does with the updater ([`crate::updates`]): its card at the foot of the
//! page's pane, the runner's events on the told line, and Check for Updates.
//!
//! A card press that takes the card's buttons away (Later, Dismiss, Retry, the update) gives
//! the keyboard to the page's own resting place first ([`Home::page_focus`]: the search field
//! on Computers, the selected tab on any other page), where the window puts it whenever what
//! held it goes. A card that goes by itself (a timed check starts, the update ended) is the
//! window's lost focus, which comes back to the same place (`Home::recover_focus`).
//!
//! An update that fails in the window brings the card back as the offer with its failure and
//! its buttons, and the keyboard goes to the update button, where the remedy is. A press that
//! ends a surface sends the keyboard to the page's resting place; a failure resurrects the
//! surface with a remedy pending. The button is focused after the drawing that has it, and only
//! while the keyboard is still on that resting place (the person has not moved it meanwhile)
//! and no sheet or the Welcome covers the window; otherwise focus is left alone. A check that
//! failed, and an update that went through (told, no card), never move it.

use super::Home;
use crate::commands;
use crate::kit::{Kit, press};
use crate::live;
use crate::updates::paint::{self, CardFocus, CardPresses};
use crate::updates::runner::{UpdateEvent, UpdateRunner};
use crate::updates::{Card, Face};
use gpui::{AnyElement, Context, Entity, Window};
use rdx_words::app_shell;

impl Home {
    /// One event of the updater: a sentence told on the line of the place on screen, or the
    /// end of a check whose "Checking for updates…" no sentence replaces.
    pub(super) fn on_update_event(
        &mut self,
        _runner: &Entity<UpdateRunner>,
        event: &UpdateEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            UpdateEvent::Tell { words, mark } => self.tell_line(words, *mark, cx),
            UpdateEvent::InstallFailed => {
                self.should_focus_failed_card = true;
                cx.notify();
            }
            UpdateEvent::EndProgress => {
                self.told.clear_if(app_shell::CHECKING_FOR_UPDATES);
                self.guest_links.update(cx, |guest_links, cx| {
                    guest_links.end_progress_if(app_shell::CHECKING_FOR_UPDATES, cx)
                });
                cx.notify();
            }
        }
    }

    /// Whether Check for Updates can start now (the macOS app menu's item).
    pub(super) fn can_check_for_updates(&self, cx: &gpui::App) -> bool {
        commands::can_check_for_updates(self.is_covered(), self.updates.read(cx).is_busy())
    }

    /// Check for Updates, from the menu: a check on request.
    pub(super) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if !self.can_check_for_updates(cx) {
            return;
        }
        self.updates
            .update(cx, |updates, cx| updates.check(true, cx));
    }

    /// The card, where the updater has one and nothing covers the window (under a sheet or the
    /// Welcome it waits, and its news is said once it shows).
    pub(super) fn update_card_element(
        &mut self,
        kit: &Kit,
        is_narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.is_covered() {
            self.should_focus_failed_card = false;
            return None;
        }
        let card = self.updates.read(cx).card();
        let has_failed_offer = matches!(
            &card,
            Some(Card {
                face: Face::Offer {
                    failure: Some(_),
                    ..
                },
                ..
            })
        );
        if has_failed_offer && std::mem::take(&mut self.should_focus_failed_card) {
            // After this drawing, which has the button.
            cx.on_next_frame(window, |home, window, cx| {
                home.focus_failed_card(window, cx)
            });
        }
        let at = live::Keyboard::moment(window, cx);
        let (voice, wake) = self.card_voice.voice(card.as_ref(), at);
        if let Some(left) = wake {
            live::wake(&live::Speak::Later(left), at, window, cx);
        }
        // A new card, or one that went, moves the page's foot: what holds the keyboard is
        // scrolled back into view next frame, where news held its first drawing is judged
        // against the keyboard's moves.
        let is_first_held = voice == crate::kit::Voice::Held && wake.is_none();
        if card.is_some() != self.had_card || is_first_held {
            cx.on_next_frame(window, |home, window, cx| {
                home.reveal_focused_on_page(window, cx);
                cx.notify();
            });
        }
        self.had_card = card.is_some();
        let card = card?;
        let presses = self.card_presses(cx);
        Some(paint::card(
            kit,
            &card,
            voice,
            &self.update_focus,
            presses,
            is_narrow,
        ))
    }

    /// Gives the failed update's button the keyboard, where it still rests on the page's own
    /// place and nothing covers the window.
    fn focus_failed_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() || !self.page_focus(cx).is_focused(window) {
            return;
        }
        window.focus(&self.update_focus.update, cx);
        self.reveal_focused_on_page(window, cx);
        cx.notify();
    }

    fn card_presses(&self, cx: &Context<Self>) -> CardPresses {
        CardPresses {
            update: press(cx, |home: &mut Home, window, cx| {
                home.card_pressed(window, cx, |updates, cx| updates.install(cx))
            }),
            later: press(cx, |home: &mut Home, window, cx| {
                home.card_pressed(window, cx, |updates, cx| updates.later(cx))
            }),
            retry: press(cx, |home: &mut Home, window, cx| {
                home.card_pressed(window, cx, |updates, cx| updates.check(true, cx))
            }),
            dismiss: press(cx, |home: &mut Home, window, cx| {
                home.card_pressed(window, cx, |updates, cx| updates.dismiss(cx))
            }),
        }
    }

    /// A press on the card: what the window told before goes, the keyboard goes to the page's
    /// resting place before the card's buttons go, and the updater acts.
    fn card_pressed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        act: impl FnOnce(&mut UpdateRunner, &mut Context<UpdateRunner>),
    ) {
        self.told.clear();
        let to = self.page_focus(cx);
        window.focus(&to, cx);
        self.updates.update(cx, act);
        cx.notify();
    }
}

/// The card's buttons' focus handles, made with the window.
pub(super) fn card_focus(cx: &mut Context<Home>) -> CardFocus {
    CardFocus {
        update: cx.focus_handle().tab_stop(true),
        later: cx.focus_handle().tab_stop(true),
        retry: cx.focus_handle().tab_stop(true),
        dismiss: cx.focus_handle().tab_stop(true),
    }
}
