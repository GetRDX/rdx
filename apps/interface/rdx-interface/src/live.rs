//! A live region's words, held until the keyboard has settled. A screen reader that hears a
//! focus move cuts off what it was saying, and starts saying the move only after a delay of its
//! own: on macOS VoiceOver, an armed block's question posted a drawing after the keyboard went to
//! its Cancel was lost behind "Cancel, button" in 3 of 13 arms (issue 710), the pairing code that
//! drew a drawing or two after the code sheet's title took the keyboard was never heard (issue
//! 712), and a viewer setting's "could not be saved", which came a few drawings after the radio
//! press moved the keyboard, was never heard either (issue 709), while the Appearance line, with
//! no move before it, was. So new words of a region that keeps a [`HeldWords`] are drawn at
//! once but given to the accessibility tree (as the region's value and its live flag) only once
//! [`KEYBOARD_SETTLE`] has passed since the keyboard last moved in the window, by the app or by
//! the person; until then the region is drawn silent, and the window draws again as the settle
//! ends. Every told line waits so, the ones a surface draws several of too: a block's failure
//! paragraphs (`blocks/failures.rs`, by their place), the home rows' failure, connecting and
//! opened lines (`home/told_lines.rs`, by row) and the pairing sheet's working and failure line
//! (issue 731: the host block's failure paragraph, posted just before the search field took the
//! keyboard at launch, and the Welcome's, posted as its heading took it, were never heard).
//!
//! The window keeps one record of when the keyboard last moved ([`Keyboard`]), which every live
//! region reads; one [`HeldWords`] per held region decides from it, or one [`HeldLines`] per
//! surface that holds several lines by key.

#[cfg(test)]
mod tests;

use gpui::{App, Global, Task, WeakFocusHandle, Window};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// How long the keyboard must have been still before new words of a live region reach the
/// accessibility tree. Set by a VoiceOver measurement: VoiceOver starts saying a focus move
/// after a delay that varies, and the move flushes an announcement posted before it began,
/// while one posted after it began is heard (the vendored adapter posts at high priority,
/// `vendor/PATCHES.md`, accesskit_macos D8). One drawing was not enough (issue 710).
pub const KEYBOARD_SETTLE: Duration = Duration::from_millis(800);

/// When a live region's words reach the accessibility tree.
#[derive(Debug, PartialEq, Eq)]
pub enum Speak {
    /// In this drawing (or there are none to say).
    Now,
    /// Not yet: they are drawn silent, and given once this much more time has passed.
    Later(Duration),
}

/// When a drawing decides: now, and when the keyboard last moved in the window.
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    pub moved: Option<Instant>,
    pub now: Instant,
}

impl Moment {
    /// A drawing that moves the keyboard itself, or may, after it decides.
    pub fn moving(now: Instant) -> Self {
        Self {
            moved: Some(now),
            now,
        }
    }

    /// How long until the keyboard has settled; None where it has.
    fn unsettled(self) -> Option<Duration> {
        let settled_at = self.moved? + KEYBOARD_SETTLE;
        settled_at
            .checked_duration_since(self.now)
            .filter(|left| !left.is_zero())
    }
}

/// What one live region last gave the accessibility tree.
#[derive(Default)]
pub struct HeldWords {
    /// HOST-SUPPLIED or the shell's words, or SECRET (the pairing code); never logged.
    spoken: Option<Zeroizing<String>>,
}

impl HeldWords {
    /// The drawing now draws `words` in the region (None: no region) at `at`. Words already
    /// given stay given; new words wait until the keyboard has settled.
    pub fn speak(&mut self, words: Option<&str>, at: Moment) -> Speak {
        let Some(words) = words else {
            self.spoken = None;
            return Speak::Now;
        };
        if self.spoken.as_deref().map(String::as_str) == Some(words) {
            return Speak::Now;
        }
        if let Some(left) = at.unsettled() {
            return Speak::Later(left);
        }
        self.spoken = Some(Zeroizing::new(words.to_owned()));
        Speak::Now
    }
}

/// What several lines of one surface last gave the accessibility tree, each by its key (a
/// block's place, a row's id), each decided as one [`HeldWords`] decides.
pub struct HeldLines<K> {
    lines: HashMap<K, HeldWords>,
}

impl<K> Default for HeldLines<K> {
    fn default() -> Self {
        Self {
            lines: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash + Clone> HeldLines<K> {
    /// The drawing now draws `lines`, each a key and its words, at `at`: when each reaches the
    /// accessibility tree. A key it does not draw is forgotten, so its line is new again when
    /// it comes back.
    pub fn speak<'a>(
        &mut self,
        lines: impl IntoIterator<Item = (K, &'a str)>,
        at: Moment,
    ) -> Judged<K> {
        let mut kept = HashMap::with_capacity(self.lines.len());
        let mut speaks = HashMap::new();
        for (key, words) in lines {
            let mut held = self.lines.remove(&key).unwrap_or_default();
            speaks.insert(key.clone(), held.speak(Some(words), at));
            kept.insert(key, held);
        }
        self.lines = kept;
        Judged { speaks }
    }
}

/// When each line of one drawing reaches the accessibility tree ([`HeldLines::speak`]).
pub struct Judged<K> {
    speaks: HashMap<K, Speak>,
}

impl<K: Eq + Hash> Judged<K> {
    /// When the line at `key` is given; None where the drawing draws none there.
    pub fn of(&self, key: &K) -> Option<&Speak> {
        self.speaks.get(key)
    }

    /// What the window is woken for: the soonest of the lines that wait, else nothing.
    pub fn wake(&self) -> Speak {
        self.speaks
            .values()
            .filter_map(|speak| match speak {
                Speak::Later(left) => Some(*left),
                Speak::Now => None,
            })
            .min()
            .map_or(Speak::Now, Speak::Later)
    }
}

/// The window's record of when the keyboard last moved: one for the app, which has one window.
/// A move is any change of what holds the keyboard, the app's (a press that focuses, a sheet
/// opening, a control that went handing it on) or the person's (Tab, an arrow, a click).
#[derive(Default)]
pub struct Keyboard {
    /// What held the keyboard when last looked at.
    on: RefCell<Option<WeakFocusHandle>>,
    moved: Cell<Option<Instant>>,
    /// When the window is to draw again for words that wait, and the timer that does it.
    wake_at: Cell<Option<Instant>>,
    wake: RefCell<Option<Task<()>>>,
}

impl Global for Keyboard {}

impl Keyboard {
    fn of(cx: &mut App) -> &Self {
        if !cx.has_global::<Self>() {
            cx.set_global(Self::default());
        }
        cx.global::<Self>()
    }

    /// Looks at what holds the keyboard now: a change since the last look is a move, now. The
    /// window looks as each drawing begins (a focus change always draws the window again), and
    /// each live region as it decides, after the moves its drawing made.
    pub fn observe(window: &Window, cx: &mut App) {
        let focused = window.focused(cx);
        let record = Self::of(cx);
        let is_same = match (&*record.on.borrow(), &focused) {
            (Some(on), Some(focused)) => on == focused,
            (None, None) => true,
            _ => false,
        };
        if !is_same {
            *record.on.borrow_mut() = focused.as_ref().map(|handle| handle.downgrade());
            record.moved.set(Some(Instant::now()));
        }
    }

    /// The moment a live region decides at, once it has looked at the keyboard.
    pub fn moment(window: &Window, cx: &mut App) -> Moment {
        Self::observe(window, cx);
        Moment {
            moved: Self::of(cx).moved.get(),
            now: Instant::now(),
        }
    }

    /// This drawing moves the keyboard after a live region of it decided (an armed block's
    /// Cancel takes it as the block appears): the move is now.
    pub fn moving(cx: &mut App) {
        Self::of(cx).moved.set(Some(Instant::now()));
    }
}

/// Where `spoken` waits, the window draws again once the keyboard has settled, by one timer for
/// the window that asks for one drawing; nothing where it is said now. A later move puts the
/// settle later, and the timer with it.
pub fn wake(spoken: &Speak, at: Moment, window: &Window, cx: &mut App) {
    let Speak::Later(left) = spoken else {
        return;
    };
    let due = at.now + *left;
    let record = Keyboard::of(cx);
    if record.wake_at.get() == Some(due) {
        return;
    }
    record.wake_at.set(Some(due));
    let left = *left;
    let task = window.spawn(cx, async move |cx| {
        cx.background_executor().timer(left).await;
        let _ = cx.update(|window, cx| {
            let record = Keyboard::of(cx);
            if record.wake_at.get() == Some(due) {
                record.wake_at.set(None);
            }
            window.refresh();
        });
    });
    *Keyboard::of(cx).wake.borrow_mut() = Some(task);
}
