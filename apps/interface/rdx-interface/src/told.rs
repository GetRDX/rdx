//! What the hub tells that no page draws for itself, and what Paste Guest Link tells of its
//! hand-off: a refused sign-in, a failed sign-out, a failed revoke on Account, and the same on
//! Settings, Computers and the Welcome. Guest Links and This PC draw what is told on them in a
//! line of their own, so it goes there and never here too ([`route`]). It is one
//! status line at the foot of the page, drawn as the code sheet's and Guest Links' lines are,
//! never a stack and never on a timer: the sentence stays until the next press in this window,
//! or until another page or the Welcome takes the screen.
//!
//! Every sentence that reaches this line is the outcome of a press in this window but one: the
//! hub tells what an act asked for, Paste Guest Link tells only what its own menu item or button
//! asked for, and the updater tells only of a check the person asked for or the update they pressed
//! (a timed check never reaches it). Those words are a told live region (assertive on AT-SPI and
//! UIA; macOS says every live region at high priority, `vendor/PATCHES.md`, accesskit_macos D8), as
//! the code sheet's and Guest Links' lines are. The one ambient sentence is the hub's word that an
//! armed act's window ran out ("Hosting was not stopped.", issue 710): the clock made it, no
//! press, so the line says it in the ambient class (`Voice::Ambient`, polite), with the idle mark,
//! by the toast's own class (`LiveClass`). The same holds on Guest Links' and This PC's lines, and
//! on the device sheet's ([`PageLine`]), which takes a run-out while the sheet is open, since this
//! line waits under a sheet.
//!
//! The first drawing of a new sentence is held (`crate::live`): it may also move the keyboard
//! (the Account page's blocks hand it on when a control goes, a Settings control goes away),
//! and Settings draws as an entity of its own after the window, so the window cannot know. From
//! the next drawing the sentence waits, as every live region does, until the keyboard has
//! settled after its last move, so a screen reader says the move first and the sentence after.

pub mod paint;
#[cfg(test)]
mod tests;

use crate::kit::Voice;
use crate::live::{HeldWords, Moment, Speak};
use rdx_app_chrome::hub::{LiveClass, Mark, Page, Toast};
use std::time::Duration;

/// Where a toast of the hub, or a line of Paste Guest Link, goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The code sheet is open: the sentence is its line.
    CodeSheet,
    /// The device sheet is open and an arm ran out: the sentence is the sheet's line.
    DeviceSheet,
    /// Guest Links is on screen with nothing over it: the sentence is the page's line.
    GuestLinks,
    /// This PC is on screen with nothing over it: the sentence is the page's line.
    ThisPc,
    /// Any other page, or the Welcome: the sentence is the window's [`Told`] line.
    Window,
}

/// What is on screen as a sentence is told.
#[derive(Clone, Copy, Debug)]
pub struct Screen {
    /// The window's page.
    pub page: Page,
    /// A sheet or the Welcome covers the window.
    pub is_covered: bool,
    pub is_code_sheet_open: bool,
    pub is_device_sheet_open: bool,
}

/// Where a sentence of `class` goes with `screen` on screen. An arm that ran out while the device
/// sheet is open goes into the sheet's own line, since the window's waits under the sheet; it
/// never goes into the code sheet's, which no arm stands under (opening it is Show Pairing
/// Code's press, which takes every arm away), so there it waits on the window's line.
pub fn route(screen: Screen, class: LiveClass) -> Route {
    let is_ambient = class == LiveClass::Ambient;
    if screen.is_code_sheet_open && !is_ambient {
        Route::CodeSheet
    } else if screen.is_device_sheet_open && is_ambient {
        Route::DeviceSheet
    } else if screen.page == Page::GuestLinks && !screen.is_covered {
        Route::GuestLinks
    } else if screen.page == Page::ThisPc && !screen.is_covered {
        Route::ThisPc
    } else {
        Route::Window
    }
}

/// The live class a toast's line takes: told for a press's outcome, ambient for a change no
/// press asked for (`crate::a11y`).
pub fn voice_of(class: LiveClass) -> Voice {
    match class {
        LiveClass::Told => Voice::Told,
        LiveClass::Ambient => Voice::Ambient,
    }
}

/// The window's told line: the last sentence the hub told that no other line took.
#[derive(Default)]
pub struct Told {
    /// HOST-SUPPLIED: may quote a host's or `rdx`'s words; never logged. With its mark and the
    /// live class its words are said in.
    said: Option<(String, Mark, Voice)>,
    words: HeldWords,
    /// Told, and not yet drawn where it can be seen.
    is_fresh: bool,
}

/// What one drawing of the told line draws.
#[derive(Debug, PartialEq, Eq)]
pub struct Drawing {
    pub words: String,
    pub mark: Mark,
    pub voice: Voice,
    /// The sentence is drawn for the first time: the owner asks for the next frame, where its
    /// words are judged against the keyboard's moves.
    pub is_new: bool,
    /// The words wait for the keyboard to settle: the owner wakes the window this much later
    /// ([`crate::live::wake`]).
    pub wake: Option<Duration>,
}

impl Told {
    /// The hub told `text` (`ok`: it went well). It replaces what was shown, and is said again
    /// even where its words are the same.
    pub fn tell(&mut self, text: String, ok: bool) {
        self.tell_marked(text, if ok { Mark::Ok } else { Mark::Failure });
    }

    /// `text` with the mark of what it says: a line of progress ([`Mark::Progress`]) is told this
    /// way, where a press's toasts are only ever ok or a failure.
    pub fn tell_marked(&mut self, text: String, mark: Mark) {
        self.tell_in(text, mark, Voice::Told);
    }

    /// The hub's toast, in its mark and its live class: an arm that ran out is ambient.
    pub fn tell_toast(&mut self, toast: &Toast) {
        self.tell_in(toast.text.clone(), toast.mark, voice_of(toast.class));
    }

    fn tell_in(&mut self, text: String, mark: Mark, voice: Voice) {
        self.said = Some((text, mark, voice));
        self.words = HeldWords::default();
        self.is_fresh = true;
    }

    pub fn clear(&mut self) {
        self.said = None;
        self.words = HeldWords::default();
        self.is_fresh = false;
    }

    /// Clears the line where it says `words` still: a line of progress whose end is shown
    /// elsewhere (a check for updates that ends on its card) goes, and a later sentence stays.
    pub fn clear_if(&mut self, words: &str) {
        if self.said.as_ref().is_some_and(|(said, ..)| said == words) {
            self.clear();
        }
    }

    /// What this drawing draws at `at`, or nothing while nothing is told. `is_covered`: a sheet
    /// is over the place the line is drawn, so its words wait and no frame is asked for.
    pub fn draw(&mut self, is_covered: bool, at: Moment) -> Option<Drawing> {
        let (words, mark, class) = self.said.as_ref()?;
        let is_held = self.is_fresh || is_covered;
        let at = if is_held { Moment::moving(at.now) } else { at };
        let (voice, wake) = match self.words.speak(Some(words), at) {
            Speak::Later(left) => (Voice::Held, (!is_held).then_some(left)),
            Speak::Now => (*class, None),
        };
        let is_new = self.is_fresh && !is_covered;
        let drawing = Drawing {
            words: words.clone(),
            mark: *mark,
            voice,
            is_new,
            wake,
        };
        if is_new {
            self.is_fresh = false;
        }
        Some(drawing)
    }
}

/// A line of a page's or a sheet's own (This PC's, the device sheet's): the last sentence the hub
/// told there, in its mark and live class, and what its live region last gave a screen reader.
/// Its owner draws it after the keyboard moves of its own drawing, so unlike the window's line
/// its first drawing is not held; new words wait until the keyboard has settled
/// ([`crate::live`]).
#[derive(Default)]
pub struct PageLine {
    /// HOST-SUPPLIED: may quote a host's or `rdx`'s words; never logged.
    said: Option<(String, Mark, Voice)>,
    words: HeldWords,
    /// The sentence last drawn live to AccessKit. When the exact same text is told again with
    /// no silent frame in between, one frame of `Voice::Held` + next-frame redraw ensures the
    /// screen reader re-announces it.
    last_live: Option<String>,
    reannounce: bool,
}

/// What one drawing of a [`PageLine`] draws.
#[derive(Debug, PartialEq, Eq)]
pub struct LineDrawing {
    pub words: String,
    pub mark: Mark,
    pub voice: Voice,
    /// When its words reach a screen reader: the owner wakes the window for one that waits
    /// ([`crate::live::wake`]).
    pub spoken: Speak,
    /// True for the single silent frame inserted before re-announcing identical words: the
    /// owner requests the next frame so the live voice follows immediately.
    pub is_reannouncing: bool,
}

impl PageLine {
    /// The hub told `toast` while the line is on screen. It replaces what was there, and is
    /// announced again even when its words match the last sentence shown.
    pub fn tell(&mut self, toast: &Toast) {
        self.reannounce = self.last_live.as_deref() == Some(toast.text.as_str());
        self.said = Some((toast.text.clone(), toast.mark, voice_of(toast.class)));
        self.words = HeldWords::default();
    }

    pub fn clear(&mut self) {
        self.said = None;
        self.words = HeldWords::default();
        self.reannounce = false;
    }

    /// What this drawing draws at `at`, or nothing while nothing is told.
    pub fn draw(&mut self, at: Moment) -> Option<LineDrawing> {
        let Some((words, mark, class)) = self.said.clone() else {
            self.words.speak(None, at);
            self.last_live = None;
            self.reannounce = false;
            return None;
        };
        if self.reannounce {
            self.reannounce = false;
            self.last_live = None;
            let _ = self.words.speak(Some(&words), Moment::moving(at.now));
            return Some(LineDrawing {
                words,
                mark,
                voice: Voice::Held,
                spoken: Speak::Now,
                is_reannouncing: true,
            });
        }
        let spoken = self.words.speak(Some(&words), at);
        let voice = match spoken {
            Speak::Now => {
                self.last_live = Some(words.clone());
                class
            }
            Speak::Later(_) => {
                self.last_live = None;
                Voice::Held
            }
        };
        Some(LineDrawing {
            words,
            mark,
            voice,
            spoken,
            is_reannouncing: false,
        })
    }
}
