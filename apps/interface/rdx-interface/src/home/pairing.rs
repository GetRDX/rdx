//! The home window's side of the pairing sheet ([`crate::pairing`]): a row's Pair, the core's
//! states as the directory hands them on, the person's keys, and where the keyboard goes as a
//! sheet closes. Everything here runs on the main thread and returns at once: the entry's calls
//! go to its own thread, and nothing here calls into the core but the directory's reads.

use super::Home;
use crate::kit::press;
use crate::pairing::entry::{Command, EntryThread};
use crate::pairing::paint::{Handlers, OnKey};
use crate::pairing::paired::{PairedFocus, Place, Settle};
use crate::pairing::state::{Ended, Told, Typing};
use crate::pairing::to_pair;
use gpui::{Context, Focusable, KeyDownEvent, Window};
use rdx_app_chrome::home::action_for;
use rdx_words::interface;
use std::rc::Rc;
use std::time::Duration;
use zeroize::Zeroizing;

impl Home {
    /// Pair on a row: the row is read from the directory at the press, not from what the list
    /// last drew, and only a row that still offers Pair opens the sheet; any other says why on
    /// its line, as a refused Connect does. No join hold is taken: a pairing waits for the
    /// pairing store as the core has it (binding design D-2).
    pub(super) fn pair(&mut self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        // A cover takes every click today; this holds if one ever lets one through.
        if self.is_covered() {
            return;
        }
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let rows = directory.rows(String::new());
        let row = rows.iter().find(|row| row.id == row_id);
        // A press of a row's button: the list follows the keyboard again (issue 642).
        self.is_following_keyboard = true;
        match to_pair(row.map(action_for).as_ref()) {
            Ok(()) => {
                let name = row.map(|row| row.name.as_str()).unwrap_or_default();
                self.pairing_from = PairedFocus::at_press(row_id, &rows)
                    .map(|waiting| (row_id.to_owned(), waiting));
                self.paired_focus = None;
                let can_begin = !self.faults.is_pairing_not_started();
                if let Some(generation) = self.pairings.open(row_id, name, can_begin) {
                    self.begin_entry(generation, row_id.to_owned());
                }
                // The field takes the keyboard on the frame after the one that first draws the
                // sheet, so that a screen reader sees the dialog appear and then focus land in
                // it: with both in one update Orca read the dialog's name and not the field's.
                cx.on_next_frame(window, |home, window, cx| {
                    if home.pairings.is_open() {
                        window.focus(&home.code_focus, cx);
                    }
                });
            }
            Err(failed) => {
                self.connects.refuse(row_id, failed, None);
                self.focus_row(row_id, window, cx);
                // Once the refusal's line has its place, as a refused Connect is.
                self.should_reveal_focus = true;
            }
        }
        cx.notify();
    }

    /// Starts the thread of the entry numbered `generation`. A thread that cannot start is a
    /// pairing that could not begin.
    fn begin_entry(&mut self, generation: u64, row_id: String) {
        let Some(directory) = self.directory.clone() else {
            self.pairings.refused(generation);
            return;
        };
        let refusals = self.pairing_refusals.clone();
        match EntryThread::start(generation, directory, row_id, refusals) {
            Ok(entry) => self.pairing_entry = Some(entry),
            Err(_) => self.pairings.refused(generation),
        }
    }

    /// The entry's thread says the core did not begin it.
    pub(super) fn pairing_refused(&mut self, generation: u64, cx: &mut Context<Self>) {
        self.let_go_of_entry(generation);
        self.pairings.refused(generation);
        cx.notify();
    }

    /// Lets go of the entry's thread, where it is the entry numbered `generation`: the thread
    /// sees its channel close and lets the entry go there.
    fn let_go_of_entry(&mut self, generation: u64) {
        if self
            .pairing_entry
            .as_ref()
            .is_some_and(|entry| entry.generation() == generation)
        {
            self.pairing_entry = None;
        }
    }

    /// The core told `state`; the `pairing-hold` fault may keep it a while.
    pub(super) fn pairing_told(
        &mut self,
        state: rdx_viewer_core::facade::PairingState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = self.now();
        for state in self.pairing_hold.arrive(state, now) {
            self.take_pairing(state, window, cx);
        }
        self.schedule_hold_release(window, cx);
        cx.notify();
    }

    fn take_pairing(
        &mut self,
        state: rdx_viewer_core::facade::PairingState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Told::Ended(ended) = self.pairings.told(state) {
            self.pairing_ended(ended, window, cx);
        }
    }

    /// The core ended a sheet. After a pairing the list is read again, so its row shows the
    /// saved pairing, and the window's live region says so; a sheet that was on screen gives
    /// the keyboard back to its row.
    fn pairing_ended(&mut self, ended: Ended, window: &mut Window, cx: &mut Context<Self>) {
        self.let_go_of_entry(ended.generation);
        if ended.is_paired {
            if let Some(directory) = &self.directory {
                directory.refresh();
            }
            self.announced.give(interface::paired_with(&ended.name));
        }
        let from = self
            .pairing_from
            .take_if(|(row_id, _)| *row_id == ended.row_id);
        if !ended.was_shown {
            return;
        }
        match from.filter(|_| ended.is_paired) {
            Some((_, waiting)) => self.await_paired_row(waiting, window, cx),
            None => self.return_focus(&ended.row_id, window, cx),
        }
    }

    /// The pairing comes as a saved pairing's row of its own, which the list shows after the
    /// directory's next pass: that row takes the keyboard where it is listed now, else the
    /// search field takes it at once, and the row takes it from there when a pass brings it.
    fn await_paired_row(
        &mut self,
        waiting: PairedFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let listed = self.list.shown().iter().flat_map(|section| &section.rows);
        match waiting.landing(listed) {
            Place::Row(row_id) => self.return_focus(&row_id, window, cx),
            Place::Search => {
                self.paired_focus = Some(waiting);
                window.focus(&self.search.focus_handle(cx), cx);
            }
        }
    }

    /// A pass of the list came: where the paired row is awaited, what it settles is kept for
    /// the frame that gives the rows their places.
    pub(super) fn paired_pass(&mut self) {
        let Some(waiting) = self.paired_focus.as_mut() else {
            return;
        };
        let listed = self.list.shown().iter().flat_map(|section| &section.rows);
        let settled = waiting.pass(listed);
        if settled != Settle::Wait {
            self.paired_focus = None;
            self.paired_settle = Some(settled);
        }
    }

    /// Gives the saved row a pass brought the keyboard, only while the search field still holds
    /// it as the pairing's end left it: a person who moved it meanwhile keeps it where they put
    /// it, and a row that never came leaves it on the search field.
    pub(super) fn settle_paired_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settled) = self.paired_settle.take() else {
            return;
        };
        let is_search_focused = self.search.focus_handle(cx).is_focused(window);
        if let Some(row_id) = settled.row_taking(is_search_focused) {
            self.return_focus(&row_id, window, cx);
        }
    }

    /// What the `pairing-hold` fault kept is taken at its time.
    fn schedule_hold_release(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.pairing_hold.wakes_at() else {
            self.pairing_release = None;
            return;
        };
        let in_ms = at.saturating_sub(self.now());
        self.pairing_release = Some(cx.spawn_in(window, async move |home, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(in_ms))
                .await;
            let _ = home.update_in(cx, |home, window, cx| {
                let now = home.now();
                for state in home.pairing_hold.release(now) {
                    home.take_pairing(state, window, cx);
                }
                home.schedule_hold_release(window, cx);
                cx.notify();
            });
        }));
    }

    /// Cancel or Escape: the sheet closes at once and the keyboard goes back to its row; the
    /// entry is cancelled, and the sheet is kept, hidden, until the core says it ended.
    fn dismiss_pairing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dismissed) = self.pairings.dismiss() else {
            return;
        };
        if let Some(entry) = &self.pairing_entry
            && Some(entry.generation()) == dismissed.cancel
        {
            entry.send(Command::Cancel);
        }
        self.return_focus(&dismissed.row_id, window, cx);
        cx.notify();
    }

    /// The Retry of a sheet that could not begin.
    fn retry_pairing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let can_begin = !self.faults.is_pairing_not_started();
        if let (Some(generation), Some(row_id)) =
            (self.pairings.retry(can_begin), self.pairings.shown_row())
        {
            let row_id = row_id.to_owned();
            self.begin_entry(generation, row_id);
        }
        window.focus(&self.code_focus, cx);
        cx.notify();
    }

    /// Passes `typing` to the entry where the sheet takes it now; anything else is dropped, and
    /// what it held is wiped.
    fn type_code(&mut self, typing: Typing) {
        if !self.pairings.allows(&typing) {
            return;
        }
        if let Some(entry) = &self.pairing_entry {
            entry.send(Command::from(typing));
        }
    }

    /// A paste the clipboard answered for the entry numbered `pressed`: it goes to that entry
    /// only, while its sheet still takes it; anything else is dropped, and what it held is
    /// wiped.
    fn paste_into(&mut self, pressed: u64, typing: Typing) {
        if !self.pairings.allows_paste_from(pressed, &typing) {
            return;
        }
        if let Some(entry) = self
            .pairing_entry
            .as_ref()
            .filter(|entry| entry.generation() == pressed)
        {
            entry.send(Command::from(typing));
        }
    }

    /// A key in the code field: a printable character goes to the core, which keeps its
    /// alphabet and drops the rest. A key with Cmd, Ctrl or Fn is a shortcut, not a character.
    fn code_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if modifiers.control || modifiers.platform || modifiers.function {
            return;
        }
        let Some(text) = keystroke.key_char.as_ref() else {
            return;
        };
        if text.is_empty() || text.chars().any(char::is_control) {
            return;
        }
        self.type_code(Typing::Key(Zeroizing::new(text.clone())));
        cx.stop_propagation();
    }

    /// Paste in the code field: the clipboard is read off the main thread's way, and its text
    /// goes to the core as one paste, where the sheet still takes it then.
    fn paste_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The entry the paste is for: by the time the clipboard answers, that sheet may be
        // closed and another open, which the paste must not reach.
        let Some(pressed) = self.pairings.shown_generation() else {
            return;
        };
        let read = cx.read_from_clipboard_async();
        cx.spawn_in(window, async move |home, cx| {
            let Ok(Some(item)) = read.await else {
                return;
            };
            let Some(text) = item.text() else {
                return;
            };
            let text = Zeroizing::new(text);
            let _ = home.update(cx, |home, _| home.paste_into(pressed, Typing::Paste(text)));
        })
        .detach();
    }

    /// Pair, or Enter in the field, where the core calls the code complete. The Pair button is
    /// disabled once the code is sent, so the keyboard stays in the sheet, on the field.
    fn submit_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.type_code(Typing::Submit);
        window.focus(&self.code_focus, cx);
    }

    /// The keyboard goes to the row a sheet was opened from, or to the search field where the
    /// list no longer holds that row.
    fn return_focus(&mut self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.row_focus.get(row_id) {
            Some(row) => window.focus(&row.lead, cx),
            None => window.focus(&self.search.focus_handle(cx), cx),
        }
        self.reveal_focused_row(window, cx);
    }

    /// The directory the sheets belong to is replaced: the entry's thread is let go of, and a
    /// sheet on screen closes as if cancelled.
    pub(super) fn forget_pairings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pairing_entry = None;
        self.pairing_from = None;
        // A saved row awaited in a directory that went: the search field keeps the keyboard.
        self.paired_focus = None;
        self.paired_settle = None;
        self.pairing_hold = crate::pairing::hold::Hold::new(self.faults.pairing_hold_ms());
        self.pairing_release = None;
        if let Some(row_id) = self.pairings.clear() {
            self.return_focus(&row_id, window, cx);
        }
    }

    /// What the sheet's controls do, as presses on this window.
    pub(super) fn pairing_handlers(&self, cx: &mut Context<Self>) -> Handlers {
        let key = cx.listener(|home, event: &KeyDownEvent, _, cx| home.code_key(event, cx));
        let on_key: OnKey = Rc::new(move |event, window, cx| key(event, window, cx));
        Handlers {
            on_key,
            on_backspace: press(cx, |home, _, _| home.type_code(Typing::Backspace)),
            on_paste: press(cx, |home, window, cx| home.paste_code(window, cx)),
            on_submit: press(cx, |home, window, cx| home.submit_code(window, cx)),
            on_retry: press(cx, |home, window, cx| home.retry_pairing(window, cx)),
            on_cancel: press(cx, |home, window, cx| home.dismiss_pairing(window, cx)),
        }
    }
}
