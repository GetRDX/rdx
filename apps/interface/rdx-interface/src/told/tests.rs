//! Where a toast goes and when its words are heard.

use super::{Drawing, PageLine, Route, Screen, Told, route};
use crate::kit::Voice;
use crate::live::{KEYBOARD_SETTLE, Moment, Speak};
use rdx_app_chrome::hub::{LiveClass, Mark, Page, Toast};
use rdx_words::app_shell::HOSTING_NOT_STOPPED;
use std::time::{Duration, Instant};

const REFUSED: &str = "That code didn't work.";

/// `page` on screen, with nothing over it.
fn on(page: Page) -> Screen {
    Screen {
        page,
        is_covered: false,
        is_code_sheet_open: false,
        is_device_sheet_open: false,
    }
}

/// Issue 663: a refused sign-in or a failed revoke on Account, and the same on Settings and
/// Computers, were dropped. Only the code sheet, Guest Links and This PC had a line for them,
/// and a sentence goes to one line only, so it is shown and said once. An arm that ran out goes
/// by the same places (issue 710).
#[test]
fn a_toast_goes_to_the_window_unless_the_code_sheet_or_its_page_has_its_line() {
    for class in [LiveClass::Told, LiveClass::Ambient] {
        for page in [Page::Account, Page::Settings, Page::Devices] {
            assert_eq!(route(on(page), class), Route::Window, "{page:?}");
        }
        for (page, own) in [
            (Page::GuestLinks, Route::GuestLinks),
            (Page::ThisPc, Route::ThisPc),
        ] {
            assert_eq!(route(on(page), class), own);
            let covered = Screen {
                is_covered: true,
                ..on(page)
            };
            assert_eq!(
                route(covered, class),
                Route::Window,
                "{page:?} under the Welcome or a pairing sheet: its line is not on screen"
            );
        }
    }
    for page in [
        Page::Account,
        Page::GuestLinks,
        Page::ThisPc,
        Page::Settings,
    ] {
        let code_sheet = Screen {
            is_covered: true,
            is_code_sheet_open: true,
            ..on(page)
        };
        assert_eq!(
            route(code_sheet, LiveClass::Told),
            Route::CodeSheet,
            "{page:?}"
        );
    }
}

/// Issue 710: a Computers row's arm stands in its device sheet, over the page, and the window's
/// line waits under a sheet, so the run-out of an arm is said in the sheet's own line while it
/// is open. A press's toast is not: the sheet's second press closes it before its answer comes,
/// and one of a press made before the sheet opened waits for it, as it did. No arm stands while
/// the code sheet is open (opening it is the press Show Pairing Code, which takes every arm
/// away), so a run-out never takes the code's own line.
#[test]
fn a_run_out_under_the_device_sheet_is_said_in_the_sheet() {
    let device_sheet = Screen {
        is_covered: true,
        is_device_sheet_open: true,
        ..on(Page::Devices)
    };
    assert_eq!(route(device_sheet, LiveClass::Ambient), Route::DeviceSheet);
    assert_eq!(route(device_sheet, LiveClass::Told), Route::Window);
    let code_sheet = Screen {
        is_covered: true,
        is_code_sheet_open: true,
        ..on(Page::ThisPc)
    };
    assert_eq!(route(code_sheet, LiveClass::Ambient), Route::Window);
}

/// An armed block whose window ran out, as the hub tells it.
fn run_out() -> Toast {
    Toast {
        text: HOSTING_NOT_STOPPED.to_owned(),
        mark: Mark::Idle,
        class: LiveClass::Ambient,
    }
}

/// Issue 710: the window's line says a run-out in the ambient class with its idle mark, held as
/// any told sentence is (the armed block that goes moves the keyboard) until the keyboard has
/// settled; a press's toast stays told.
#[test]
fn a_run_out_on_the_window_line_is_ambient_once_the_keyboard_settles() {
    let mut told = Told::default();
    told.tell_toast(&run_out());
    let first = told.draw(false, settled()).expect("drawn");
    assert_eq!(
        (first.words.as_str(), first.mark, first.voice, first.is_new),
        (HOSTING_NOT_STOPPED, Mark::Idle, Voice::Held, true)
    );
    let moved = Instant::now();
    let soon = Moment {
        moved: Some(moved),
        now: moved + Duration::from_millis(16),
    };
    assert_eq!(
        told.draw(false, soon).map(|drawn| drawn.voice),
        Some(Voice::Held)
    );
    let later = Moment {
        moved: Some(moved),
        now: moved + KEYBOARD_SETTLE,
    };
    assert_eq!(
        told.draw(false, later).map(|drawn| drawn.voice),
        Some(Voice::Ambient)
    );

    told.tell_toast(&Toast::told(REFUSED.to_owned(), false));
    assert_eq!(drawn(&mut told, false), (Voice::Held, true));
    assert_eq!(drawn(&mut told, false), (Voice::Told, false));
}

/// Issue 710: This PC's and the device sheet's own line says a run-out in the ambient class and
/// a press's toast in the told class, each with its mark, once the keyboard has settled after
/// its last move; until then the words are drawn silent and the window is woken as the settle
/// ends. Cleared, it draws nothing.
#[test]
fn a_page_line_says_a_run_out_ambient_and_a_press_told_once_the_keyboard_settles() {
    let mut line = PageLine::default();
    assert!(line.draw(settled()).is_none());
    for (toast, voice) in [
        (run_out(), Voice::Ambient),
        (Toast::told(REFUSED.to_owned(), false), Voice::Told),
    ] {
        line.tell(&toast);
        let moved = Instant::now();
        let frame = Duration::from_millis(16);
        let soon = Moment {
            moved: Some(moved),
            now: moved + frame,
        };
        let held = line.draw(soon).expect("drawn");
        assert_eq!(
            (held.words.as_str(), held.mark, held.voice, held.spoken),
            (
                toast.text.as_str(),
                toast.mark,
                Voice::Held,
                Speak::Later(KEYBOARD_SETTLE - frame)
            )
        );
        let said = line.draw(settled()).expect("drawn");
        assert_eq!((said.voice, said.spoken), (voice, Speak::Now));
    }
    line.clear();
    assert!(line.draw(settled()).is_none());
}

fn told(text: &str) -> Told {
    let mut told = Told::default();
    told.tell(text.to_owned(), false);
    told
}

/// A drawing long after the keyboard last moved.
fn settled() -> Moment {
    Moment {
        moved: None,
        now: Instant::now(),
    }
}

fn drawn(told: &mut Told, is_covered: bool) -> (Voice, bool) {
    let Drawing { voice, is_new, .. } = told
        .draw(is_covered, settled())
        .expect("a sentence is told");
    (voice, is_new)
}

/// A new sentence may move the keyboard in the drawing that shows it, and a screen reader cuts a
/// live sentence off at a focus move, so its first drawing is held and the next one says it
/// where the keyboard has settled.
#[test]
fn a_told_sentence_is_held_its_first_drawing_and_live_from_the_next() {
    let mut told = told(REFUSED);
    let first = told.draw(false, settled()).expect("drawn");
    assert_eq!((first.words.as_str(), first.mark), (REFUSED, Mark::Failure));
    assert_eq!(
        (first.voice, first.is_new, first.wake),
        (Voice::Held, true, None)
    );
    assert_eq!(drawn(&mut told, false), (Voice::Told, false));
    assert_eq!(drawn(&mut told, false), (Voice::Told, false));
}

/// Issue 709's case on the told line: the first drawing showed the sentence, and a page drawn
/// after the window moved the keyboard in it. The next drawing sees that move, so the sentence
/// waits out the settle, and the window is woken as it ends.
#[test]
fn a_told_sentence_waits_for_the_keyboard_to_settle_after_its_first_drawing() {
    let mut told = told(REFUSED);
    told.draw(false, settled()).expect("drawn");
    let moved = Instant::now();
    let frame = Duration::from_millis(16);
    let soon = Moment {
        moved: Some(moved),
        now: moved + frame,
    };
    let held = told.draw(false, soon).expect("drawn");
    assert_eq!(
        (held.voice, held.is_new, held.wake),
        (Voice::Held, false, Some(KEYBOARD_SETTLE - frame))
    );
    let later = Moment {
        moved: Some(moved),
        now: moved + KEYBOARD_SETTLE,
    };
    let said = told.draw(false, later).expect("drawn");
    assert_eq!((said.voice, said.wake), (Voice::Told, None));
}

/// Under a sheet nobody sees the line, and a frame asked for every drawing would redraw the
/// window for as long as the sheet is open: its words wait, with no frame asked for.
#[test]
fn a_sentence_waits_held_under_a_cover_and_is_new_again_when_it_is_uncovered() {
    let mut told = told(REFUSED);
    for _ in 0..2 {
        assert_eq!(drawn(&mut told, true), (Voice::Held, false));
    }
    assert_eq!(drawn(&mut told, false), (Voice::Held, true));
    assert_eq!(drawn(&mut told, false), (Voice::Told, false));
}

/// A person who presses again and is refused the same way must hear it again: the same words
/// told again, after the line was cleared or with no drawing between, are held before they go
/// live, and a newer sentence replaces the one shown.
#[test]
fn a_sentence_told_again_is_said_again_and_a_newer_one_replaces_it() {
    let mut told = told(REFUSED);
    drawn(&mut told, false);
    drawn(&mut told, false);
    told.clear();
    assert_eq!(told.draw(false, settled()), None);
    told.tell(REFUSED.to_owned(), false);
    assert_eq!(drawn(&mut told, false), (Voice::Held, true));
    assert_eq!(drawn(&mut told, false), (Voice::Told, false));
    told.tell(REFUSED.to_owned(), false);
    assert_eq!(drawn(&mut told, false), (Voice::Held, true));
    told.tell("Signed out.".to_owned(), true);
    let newer = told.draw(false, settled()).expect("drawn");
    assert_eq!(
        (newer.words.as_str(), newer.mark, newer.voice, newer.is_new),
        ("Signed out.", Mark::Ok, Voice::Held, true)
    );
}

/// A check for updates that ends on its card takes its "Checking for updates…" away, and only
/// that: a sentence told after it (a failed sign-in) stays.
#[test]
fn a_progress_line_is_cleared_by_its_own_words_only() {
    let mut told = Told::default();
    told.tell_marked("Checking for updates…".to_owned(), Mark::Progress);
    told.clear_if("Checking for updates…");
    assert_eq!(told.draw(false, settled()), None);
    told.tell_marked("Checking for updates…".to_owned(), Mark::Progress);
    told.tell(REFUSED.to_owned(), false);
    told.clear_if("Checking for updates…");
    assert_eq!(
        told.draw(false, settled()).map(|drawing| drawing.words),
        Some(REFUSED.to_owned())
    );
}

/// Paste Guest Link tells "Opening the guest link…" as progress and then its end: the progress
/// line takes the Progress mark, and the end replaces it and is said afresh, never stacked.
#[test]
fn a_progress_line_is_told_with_its_mark_and_the_end_replaces_it() {
    let mut told = Told::default();
    told.tell_marked("Opening the guest link…".to_owned(), Mark::Progress);
    let first = told.draw(false, settled()).expect("drawn");
    assert_eq!(
        (first.mark, first.voice, first.is_new),
        (Mark::Progress, Voice::Held, true)
    );
    assert_eq!(drawn(&mut told, false), (Voice::Told, false));
    told.tell_marked(
        "The RDX app is opening the guest link.".to_owned(),
        Mark::Ok,
    );
    let end = told.draw(false, settled()).expect("drawn");
    assert_eq!(
        (end.words.as_str(), end.mark, end.voice, end.is_new),
        (
            "The RDX app is opening the guest link.",
            Mark::Ok,
            Voice::Held,
            true
        )
    );
}

/// Issue S4#31: repeating the exact same toast on a `PageLine` (with or without a synchronous
/// `clear()` before the next draw) must reset `HeldWords` and emit one silent `Voice::Held`
/// frame so AccessKit re-announces the error rather than dropping identical consecutive text.
#[test]
fn a_page_line_reannounces_identical_repeated_toasts() {
    let mut line = PageLine::default();
    let toast = Toast::told(REFUSED.to_owned(), false);

    line.tell(&toast);
    let first = line.draw(settled()).expect("drawn");
    assert_eq!(
        (first.voice, first.spoken, first.is_reannouncing),
        (Voice::Told, Speak::Now, false)
    );

    // Identical toast told again synchronously with no silent frame drawn in between.
    line.tell(&toast);
    let silent = line.draw(settled()).expect("drawn");
    assert_eq!(
        (silent.voice, silent.spoken, silent.is_reannouncing),
        (Voice::Held, Speak::Now, true)
    );
    let second = line.draw(settled()).expect("drawn");
    assert_eq!(
        (second.voice, second.spoken, second.is_reannouncing),
        (Voice::Told, Speak::Now, false)
    );

    // Synchronous clear() + tell() of the same text without an intervening draw still holds
    // one frame and resets HeldWords if focus moved.
    line.clear();
    line.tell(&toast);
    let silent_again = line.draw(settled()).expect("drawn");
    assert_eq!(
        (silent_again.voice, silent_again.is_reannouncing),
        (Voice::Held, true)
    );
    let moved = Instant::now();
    let frame = Duration::from_millis(16);
    let soon = Moment {
        moved: Some(moved),
        now: moved + frame,
    };
    let waited = line.draw(soon).expect("drawn");
    assert_eq!(
        (waited.voice, waited.spoken, waited.is_reannouncing),
        (Voice::Held, Speak::Later(KEYBOARD_SETTLE - frame), false)
    );
    let settled_again = line.draw(settled()).expect("drawn");
    assert_eq!(
        (settled_again.voice, settled_again.spoken),
        (Voice::Told, Speak::Now)
    );
}
